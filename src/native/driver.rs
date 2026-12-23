//! The thread that owns the Tern session from the first step of setup to the
//! end of the chat: it draws what setup reports and asks, then starts the
//! agent and speaks ACP to it, while keys and Tern's events come in on the pty.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

mod switching;
use super::clipboard::Clip;
use anyhow::Result;
use serde_json::Value;
pub use switching::{Candidate, Reopened};
use tern_sdk::{Event, Input, Key, Session, Surface, SurfaceOptions, Waker};

use super::client::{self, Call, Client, Incoming};
use super::commands::{self, Builtin};
use super::composer::Composer;
use super::files;
use super::git;
use super::model::{
    Approval, Choice, Entry, Image, ModelMenu, Prompt, Question, Reading, SessionEntry, SessionPicker, Setting,
    Transcript, Turn,
};
use super::models::{Model, Preferences, Row, Tab};
use super::prompts;
use super::servers;
use super::settings::{Action, Dialog};
use super::view::{Completion, EDITOR, Info, Msg, QueueAction, STYLE, completions, view};
use super::{ChatSpec, Command, ConfirmAnswer, Mounts, Update};
use crate::log::Line;
use crate::network::{Answered, Asked, Outcome};
use crate::sbx::Sbx;
use crate::transcript::{self, Session as History, Settings};

/// Said in the transcript when host actions start being approved without asking.
const AUTO_ON: &str = "Host actions are approved without asking until you turn it off with the icon beside the mode, \
                       under the input";
/// The same, when commands open in a Tern pane.
const AUTO_ON_PANE: &str = "Host actions are approved without asking, commands in a Tern pane, until you turn it off \
                            with the icon beside the mode, under the input";
/// Said when they are asked about again.
const AUTO_OFF: &str = "Host actions ask first again";

/// Follow-ups that can wait for the agent at once.
const QUEUE: usize = 8;

/// Images one message takes.
const MAX_IMAGES: usize = 4;

/// How long a first Ctrl+C (or Ctrl+D) waits for the second that quits.
const EXIT_WINDOW: Duration = Duration::from_secs(2);

/// Ctrl+C, and ⌘C when the terminal hands it over rather than copying.
fn is_interrupt(key: &Key) -> bool {
    key.is("ctrl+c") || key.is("meta+c")
}

/// How long the agent may take to exit once its input is closed.
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// Lines of the agent's log shown when it exits on its own.
const LOG_TAIL: usize = 12;

/// How often the git branch, and the API and MCP servers, are looked at again.
const BRANCH_EVERY: Duration = Duration::from_secs(5);
const PROBE_EVERY: Duration = Duration::from_secs(30);

/// How old the workspace's file list may get while an `@` mention is typed.
const FILES_EVERY: Duration = Duration::from_secs(10);

/// The agent, once setup is done.
struct Agent {
    client: Client,
    rx: Receiver<Incoming>,
    child: Option<Child>,
    log: Option<PathBuf>,
    cwd: String,
    open: bool,
}

pub struct Driver {
    pub t: Transcript,
    pub composer: Composer,
    pub info: Info,
    agent: Option<Agent>,
    session: Option<String>,
    asked_mode: Option<String>,
    asked_model: Option<String>,
    /// The model and effort the session being opened last ran with, until the
    /// agent has them again; `restoring` once it is open and they are set.
    restore: Option<Settings>,
    restoring: bool,
    /// The session's model and effort last written down, and its key.
    remembered: Option<(String, Settings)>,
    /// A session of another harness is being opened there, behind this one.
    reopening: bool,
    /// The chat left the harness sand was started with.
    moved: bool,
    /// What the agent said it can do with sessions and prompts (`initialize`).
    can_load: bool,
    can_image: bool,
    /// The agent takes files' contents in a prompt, not only links to them.
    can_embed: bool,
    /// The primary workspace on the host, where `@` mentions point, and when
    /// its files were last listed.
    workspace: Option<PathBuf>,
    files_listed: Option<Instant>,
    /// The directory above it last listed for an `@../` mention, and when.
    above_listed: Option<(String, Instant)>,
    /// Where those are listed: the sandbox, its workspace there and its mounts.
    sandbox_files: Option<(Sbx, String, String, Mounts)>,
    /// The host directories the sandbox mounts: an `@` mention leaving the
    /// workspace names something only in one of them.
    mounts: Vec<PathBuf>,
    /// Images pasted so far, for their ids.
    pasted_count: u64,
    /// An asynchronous clipboard read belongs to the draft that requested it.
    clipboard_target: Arc<()>,
    images: super::images::Loader,
    /// A message forced past the running turn: sent once its stop is confirmed.
    forced: Option<Prompt>,
    can_resume: bool,
    can_fork: bool,
    /// The session to go back to if resuming (or forking) another fails.
    previous: Option<String>,
    /// Provider history behind the current conversation, including an
    /// uncommitted switch (no response from the new provider yet).
    source: Option<History>,
    exact: bool,
    provider_title: Option<String>,
    /// Once the user sends something, a previous source alone is stale.
    sent_here: bool,
    can_configure: bool,
    /// Where the other harnesses' sessions are found, and those found.
    others: Option<super::Others>,
    discovered: Vec<crate::transcript::Session>,
    /// Where the answer to the question on screen goes.
    reply: Option<Sender<Option<usize>>>,
    /// Commands, for the probes started with the chat.
    commands: Sender<Command>,
    waker: Option<Waker>,
    stop_probes: Arc<AtomicBool>,
    /// Tern reads and shows the workspace's checkout itself: the probes stop
    /// reading it, as Tern's `checkout` event asks.
    tern_checkout: Arc<AtomicBool>,
    /// Bound to the current agent, released on switch or exit.
    pub(super) services: Option<crate::session::Services>,
    other_sandbox: Option<String>,
    /// Reuse a model preview if the user picks one of its models.
    preview_agent: Option<(Box<Candidate>, super::model::ConfigOption)>,
    mount_mode: crate::mounts::Mode,
    usage_poke: Option<Box<dyn Fn() + Send>>,
    /// How to read what fills the context (`ChatSpec::context`).
    context_launch: Option<Vec<OsString>>,
    /// The `sbx exec` of a login shell beside the chat.
    shell_launch: Vec<OsString>,
    /// The model it was last read for, and whether to read it again once the
    /// read under way is done.
    context_model: Option<String>,
    context_again: bool,
    /// Asks sandd for the agents' activity, for the usage panel.
    activity_ask: Option<Box<dyn Fn() + Send>>,
    /// Where the answers to the person's questions go, oldest first.
    confirm_replies: Vec<Sender<ConfirmAnswer>>,
    /// Where answers to sbx's network approvals, and to blocked hosts, go.
    approvals: Option<Sender<Answered>>,
    /// What sand tells the agent with the next message (a host allowed since).
    agent_notes: Vec<String>,
    quit: bool,
    /// The person pressed Ctrl+C during setup.
    pub interrupted: bool,
    /// The chat ended because the person quit (exit code 0).
    by_person: bool,
    closed: bool,
}

/// Opens the surface, with sand's stylesheet for the composer.
pub fn open(session: &mut Session<Msg>, info: &Info) -> Result<Surface> {
    let sf = session.open(SurfaceOptions::inline().title(title(info)).role("sand.session").chat(true))?;
    session.stylesheet(sf, "sand", Some(STYLE))?;
    Ok(sf)
}

/// What the tab is called: the harness and its sandbox.
fn title(info: &Info) -> String {
    format!("{} · {}", info.product, info.sandbox)
}

/// Names the pane `title` (OSC 2). A surface's own title is fixed when it opens;
/// this one goes before it, and an empty one gives it back.
fn retitle(session: &mut Session<Msg>, title: &str) -> Result<()> {
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    Ok(session.write_raw(format!("\x1b]2;{title}\x1b\\").as_bytes())?)
}

impl Driver {
    pub fn new(info: Info, commands: Sender<Command>, waker: Option<Waker>) -> Self {
        let mut t = Transcript::default();
        // What this sandbox's last session left (`network::remember_auto_approve`).
        t.auto_approve = crate::network::auto_approve();
        t.auto_in_pane = crate::network::auto_in_pane();
        let mut composer = Composer::default();
        if let Some(path) = &info.prompts {
            composer.load_sent(prompts::load(path));
        }
        Self {
            t,
            composer,
            info,
            agent: None,
            session: None,
            asked_mode: None,
            asked_model: None,
            restore: None,
            restoring: false,
            remembered: None,
            reopening: false,
            moved: false,
            can_load: false,
            can_image: false,
            can_embed: false,
            workspace: None,
            files_listed: None,
            above_listed: None,
            sandbox_files: None,
            mounts: Vec::new(),
            pasted_count: 0,
            clipboard_target: Arc::new(()),
            images: Default::default(),
            forced: None,
            can_resume: false,
            can_fork: false,
            previous: None,
            source: None,
            exact: false,
            provider_title: None,
            sent_here: false,
            can_configure: false,
            others: None,
            discovered: Vec::new(),
            reply: None,
            commands,
            waker,
            stop_probes: Arc::new(AtomicBool::new(false)),
            tern_checkout: Arc::new(AtomicBool::new(false)),
            services: None,
            other_sandbox: None,
            preview_agent: None,
            mount_mode: crate::mounts::Mode::Rw,
            usage_poke: None,
            context_launch: None,
            shell_launch: Vec::new(),
            context_model: None,
            context_again: false,
            activity_ask: None,
            confirm_replies: Vec::new(),
            approvals: None,
            agent_notes: Vec::new(),
            quit: false,
            interrupted: false,
            by_person: false,
            closed: false,
        }
    }

    /// Runs the session in `sf` until the chat ends or setup closes it.
    /// Answers the exit code.
    pub fn run(&mut self, session: &mut Session<Msg>, sf: Surface, rx: &Receiver<Command>) -> Result<i32> {
        session.render(sf, view(&self.t, &self.composer, &self.info))?;
        session.focus(sf, Some(EDITOR))?;
        // Without a waker (a terminal that cannot be interrupted) the channels are polled.
        let poll = self.waker.is_none().then_some(Duration::from_millis(50));
        let result = self.event_loop(session, sf, rx, poll);
        if self.moved {
            let _ = retitle(session, "");
        }
        self.stop_probes.store(true, Ordering::Relaxed);
        if let Some(mut agent) = self.agent.take() {
            let mut child = agent.child.take();
            drop(agent);
            if let Some(child) = child.as_mut() {
                finish(child);
            }
        }
        result?;
        Ok(if self.by_person || self.closed { 0 } else { 1 })
    }

    fn event_loop(
        &mut self,
        session: &mut Session<Msg>,
        sf: Surface,
        rx: &Receiver<Command>,
        poll: Option<Duration>,
    ) -> Result<()> {
        let mut next_countdown = None;
        let mut titled = title(&self.info);
        while !self.quit {
            let mut changed = false;
            loop {
                match rx.try_recv() {
                    Ok(command) => {
                        self.command(command);
                        changed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    // Setup went away without closing: nothing more will come.
                    Err(TryRecvError::Disconnected) if self.agent.is_none() => {
                        self.closed = true;
                        return Ok(());
                    }
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            if self.closed {
                return Ok(());
            }
            changed |= self.drain_agent();
            // The harness can change, and with it `info`; a client that attaches, the features.
            self.info.tern_tray = session.caps().has_feature("tray");
            changed |= self.composer.poll_pastes(false).unwrap_or(true);
            changed |= self.upload_thumbnails(session);
            changed |= self.images.poll(
                &mut self.t,
                session,
                self.sandbox_files.as_ref().map(|(sbx, sandbox, ..)| (sbx, sandbox.as_str())),
                self.waker.as_ref(),
            );
            // Wake when a displayed countdown rolls over, even on an idle terminal.
            let now = crate::state::now();
            changed |= next_countdown.is_some_and(|at| at <= now);
            next_countdown = super::view::next_countdown_change(&self.t, now);
            if changed {
                session.render(sf, view(&self.t, &self.composer, &self.info))?;
            }
            // The chat moved to another harness: so does the tab's name.
            let now_titled = title(&self.info);
            if now_titled != titled {
                retitle(session, &now_titled)?;
                titled = now_titled;
            }
            if self.quit {
                break;
            }
            let timeout = poll.or_else(|| next_countdown.map(|at| Duration::from_secs(at - now)));
            let timeout = if self.composer.editing_pastes() {
                Some(timeout.unwrap_or(super::paste::POLL).min(super::paste::POLL))
            } else {
                timeout
            };
            match session.next(timeout)? {
                None => continue,
                Some(Input::Key(key)) => {
                    // Ctrl+C twice stops setup, as one would on a terminal.
                    if is_interrupt(&key) && self.t.turn == Turn::Setup && self.t.question.is_none() {
                        if self.confirm_exit("Ctrl+C") {
                            self.interrupted = true;
                            return Ok(());
                        }
                    } else {
                        let focused = self.editor_focus();
                        self.key(&key);
                        if focused != self.editor_focus() {
                            session.focus(sf, self.editor_focus())?;
                        }
                    }
                }
                Some(Input::Msg(Msg::Focus, _)) => {
                    session.focus(sf, self.editor_focus())?;
                    continue;
                }
                Some(Input::Msg(msg, _)) => {
                    self.msg(msg);
                    session.focus(sf, self.editor_focus())?;
                }
                Some(Input::Event(event)) => {
                    if !self.event(&event, session.surface_id(sf)) {
                        continue;
                    }
                }
                Some(Input::Clipboard(_)) => continue,
            }
            self.refresh_files();
            session.render(sf, view(&self.t, &self.composer, &self.info))?;
        }
        Ok(())
    }

    /// Sends Tern the pasted images it has not got yet, for their thumbnails.
    fn upload_thumbnails(&mut self, session: &mut Session<Msg>) -> bool {
        if !session.caps().has_feature("blobs") {
            return false;
        }
        let mut sent = false;
        for image in self.composer.images.iter_mut().filter(|i| i.blob.is_none()) {
            if let Ok(id) = session.blob(image.data.to_vec(), Some(&image.mime)) {
                image.blob = Some(id);
                sent = true;
            }
        }
        sent
    }

    fn drain_agent(&mut self) -> bool {
        let mut changed = false;
        while let Some(agent) = self.agent.as_mut().filter(|a| a.open) {
            let message = match agent.rx.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => Incoming::Closed,
            };
            if message == Incoming::Closed {
                agent.open = false;
            }
            self.incoming(message);
            changed = true;
        }
        self.send_checks();
        changed
    }

    /// Asks the bridge which of the hosts tools' output named sbx really
    /// blocked. Without one nothing can be checked, nor allowed: each is shown.
    fn send_checks(&mut self) {
        if self.t.checks.is_empty() {
            return;
        }
        let hosts = std::mem::take(&mut self.t.checks);
        match &self.approvals {
            Some(answers) if answers.send(Answered::Check(hosts.clone())).is_ok() => {}
            _ => self.t.confirm_blocked(&hosts, &hosts),
        }
    }

    /// Tern's own events: the pane hidden or shown, the surface gone, an
    /// error in what sand sent. True when the view changed.
    fn event(&mut self, event: &Event, surface: &str) -> bool {
        match event {
            Event::Visible(visible) => {
                self.t.hidden = !visible.visible;
                true
            }
            // The pane was cleared, or the session scrolled out of its history.
            Event::Gone(gone) if gone.ids.iter().any(|id| id == surface) => {
                self.by_person = true;
                self.quit = true;
                false
            }
            Event::Error(error) => {
                self.t.entries.push(Entry::Notice(format!("Tern: {}", error.msg)));
                true
            }
            // Tern shows the pane's branch, changes and pull request in the
            // bar (or stopped): sand's branch chip stands down, and the probes
            // stop reading what Tern reads, while that is the workspace's.
            Event::Checkout(checkout) => {
                self.info.checkout_shown = checkout.shown;
                self.tern_checkout.store(checkout.shown && self.info.tern_chips, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    pub fn command(&mut self, command: Command) {
        self.apply_command(command);
        // A refusal goes once what it was about changed.
        self.composer.settle_alert();
    }

    fn apply_command(&mut self, command: Command) {
        let now = Instant::now();
        match command {
            Command::Scoped(scope, command) => {
                if scope.upgrade().is_some() {
                    self.apply_command(*command);
                }
            }
            Command::Log(line) if self.t.turn == Turn::Setup => self.t.setup.log(line, now),
            // Once the chat runs, only what needs attention is shown.
            Command::Log(Line::Warn(text)) => self.t.entries.push(Entry::Notice(text)),
            Command::Log(Line::Error(text)) => self.t.error(text, None),
            Command::Log(_) => {}
            Command::Inspector(snapshot) => {
                if let Some(panel) = &mut self.t.inspector {
                    panel.snapshot = Some(snapshot);
                }
            }
            Command::Ask { question, options, reply } => {
                self.t.question = Some(Question { text: question, options });
                self.reply = Some(reply);
            }
            Command::Update(update) => self.update(update),
            Command::Chat(spec) => self.start(*spec, now),
            Command::Models(result) => self.catalog(result),
            Command::Switched(result) => self.switched(result),
            Command::Reopened(result) => self.reopened(result),
            Command::Failed(message) => {
                let output = self.t.setup.fail(now);
                let detail = output
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && *text != message)
                    .map(str::to_owned);
                self.t.exited(message, detail, now);
            }
            Command::Close => self.closed = true,
            Command::Quit => self.quit(),
            Command::AllSessions(rows) => {
                if let Some(picker) = self.t.picker.as_mut().filter(|p| p.all) {
                    picker.sessions = rows;
                    picker.loading = false;
                    picker.listed_at = Some(crate::state::now() as i64);
                }
            }
            Command::SplitSession(result) => {
                if let Err(message) = result {
                    self.composer.refuse(message, "error");
                }
            }
            Command::Discovered(_, _, _) if self.t.picker.as_ref().is_some_and(|p| p.all) => {}
            Command::Discovered(rows, sessions, eligible) => {
                self.discovered = sessions;
                if let Some(mut picker) = self.t.picker.take() {
                    picker.sessions = rows;
                    picker.loading = false;
                    self.merge_discovered(&mut picker);
                    for row in &mut picker.sessions {
                        row.reopen = row.reopen.take().filter(|key| eligible.contains(key));
                    }
                    self.t.picker = Some(picker);
                }
            }
            Command::ResumeId(id, sessions) => {
                self.discovered = sessions;
                self.resume_id(id);
            }
            Command::Recent(current, rows, sessions) => {
                if current == self.session && self.t.entries.is_empty() && self.t.picker.is_none() {
                    self.discovered = sessions;
                    let mut picker = SessionPicker { sessions: rows, current, ..Default::default() };
                    self.merge_discovered(&mut picker);
                    self.t.last_session =
                        picker.sessions.into_iter().find(|row| Some(&row.id) != picker.current.as_ref());
                }
            }
            Command::Confirm { ask, reply } => {
                let first = ask.question.lines().next().unwrap_or_default().to_string();
                self.t.note(first, "warning");
                self.t.confirms.push(ask);
                self.confirm_replies.push(reply);
            }
            Command::Approvals(answers) => self.approvals = Some(answers),
            Command::Told(asked, outcome) => self.told(asked, outcome),
            Command::Pasted(image) => self.pasted(image),
            Command::Files(files) => self.t.files = files,
            Command::Above(dir, listed, mounts) => {
                self.t.above = Some((dir, listed));
                self.mounts = mounts;
            }
            #[cfg(test)]
            Command::Agent(client, rx) => self.attach(client, rx, None, None, "/w".to_string()),
        }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Api(api) => self.info.api = Some(api),
            // sandd's figures are the ones with percentages: they replace the agent's.
            Update::Limits(limits) => self.t.limits = (!limits.windows.is_empty()).then_some(limits),
            Update::Accounts(accounts) => self.t.accounts = accounts,
            Update::Activity(activity) => {
                self.t.activity = Some(activity);
                self.t.activity_updated_at = Some(crate::state::now());
            }
            Update::Mcp(mcp) => self.info.mcp = mcp,
            Update::Git(mut git) => {
                if let (Some(new), Some(old)) = (&mut git, &mut self.info.git)
                    && old.branch == new.branch
                    && old.head == new.head
                    && old.upstream == new.upstream
                {
                    new.pull = std::mem::take(&mut old.pull);
                }
                self.info.git = git;
            }
            Update::Pull(request, result) => {
                if let Some(git) = &mut self.info.git
                    && matches!(&git.pull, super::pull::State::Reading(id) if Arc::ptr_eq(id, &request))
                {
                    git.pull = match result {
                        Ok(pull) => super::pull::State::Ready(pull),
                        Err(message) => {
                            self.composer.refuse(message, "warning");
                            super::pull::State::Idle
                        }
                    };
                }
            }
            // Not of a session left since.
            Update::Context(session, breakdown) if self.session.as_ref() == Some(&session) => {
                self.t.breakdown_read = if breakdown.is_some() { Reading::Idle } else { Reading::Failed };
                self.t.breakdown = breakdown.or_else(|| self.t.breakdown.take());
                if std::mem::take(&mut self.context_again) {
                    self.read_context();
                }
            }
            Update::Context(..) => {}
            // Only while the sheet that asked is open.
            Update::Diffs(diffs) => {
                if let Some(changes) = self.t.changes.as_mut() {
                    *changes = Some(diffs);
                }
            }
            Update::Mounts(mounts) => self.info.mounts = mounts,
            Update::Image(image) => self.info.image = image,
            Update::TernReview(link) => self.info.tern_review = link,
            Update::Pending(pending) => {
                let new: Vec<String> = pending
                    .iter()
                    .filter(|a| !self.t.network.iter().any(|n| n.id == a.id))
                    .map(|a| a.host.clone())
                    .collect();
                // The approvals are the sandbox's, shown in every session of it; only one whose
                // agent is at work can be the one blocked, and raises a notification.
                if self.t.turn == Turn::Working {
                    for host in new {
                        self.t.note(format!("The sandbox asks for network access to {host}"), "warning");
                    }
                }
                self.t.network = pending;
            }
        }
    }

    /// Setup is done: starts the agent and the probes that keep the status fresh.
    fn start(&mut self, spec: ChatSpec, now: Instant) {
        self.t.setup.finish(now);
        self.t.turn = Turn::Starting;
        match Agent::spawn(&spec, self.waker.clone()) {
            Ok(agent) => {
                self.activate(spec);
                self.agent = Some(agent);
                let sent = self.client().map(Client::initialize);
                self.check(sent);
            }
            Err(err) => self.t.exited(format!("{} could not be started: {err:#}", self.info.product), None, now),
        }
    }

    fn activate(&mut self, spec: ChatSpec) {
        let ChatSpec {
            sbx,
            cwd,
            profile,
            sandbox,
            mcp,
            workspace,
            mounts,
            activate,
            from,
            others,
            mode,
            context,
            shell,
            ..
        } = spec;
        self.exact = spec.exact;
        self.mount_mode = mode;
        self.context_launch = context;
        self.shell_launch = shell;
        if workspace.is_some() {
            self.t.other_harness = match profile.name.as_str() {
                "codex" => Some("claude".into()),
                "claude" => Some("codex".into()),
                _ => None,
            };
        }
        self.source = from;
        self.others = others;
        self.workspace = workspace.clone();
        self.mounts = mounts();
        self.sandbox_files = Some((sbx.clone(), sandbox.clone(), cwd.clone(), mounts));
        self.list_files();
        self.probe(sbx.clone(), profile, sandbox, mcp, workspace);
        let mut services = activate();
        self.usage_poke = services.usage_poke.take();
        self.activity_ask = services.activity_ask.take();
        self.services = Some(services);
        self.t.auto_approve = crate::network::auto_approve();
        self.t.auto_in_pane = crate::network::auto_in_pane();
        // The usage panel, opened while setting up, gets what it waits for.
        if self.t.usage
            && let Some(ask) = &self.activity_ask
        {
            ask();
        }
    }

    /// How host actions are approved without asking (`true`: commands in a pane), if they are.
    fn host_access(&self) -> Option<bool> {
        self.t.auto_approve.then_some(self.t.auto_in_pane)
    }

    /// Says in the transcript what holds for host actions now, unless it did `before`.
    fn tell_host_access(&mut self, before: Option<bool>) {
        let now = self.host_access();
        if now != before {
            let said = match now {
                Some(true) => AUTO_ON_PANE,
                Some(false) => AUTO_ON,
                None => AUTO_OFF,
            };
            self.t.entries.push(Entry::Notice(said.to_string()));
        }
    }

    #[cfg(test)]
    pub fn attach(
        &mut self,
        client: Client,
        rx: Receiver<Incoming>,
        child: Option<Child>,
        log: Option<PathBuf>,
        cwd: String,
    ) {
        self.t.setup.finish(Instant::now());
        self.t.turn = Turn::Starting;
        self.agent = Some(Agent { client, rx, child, log, cwd, open: true });
        let sent = self.client().map(Client::initialize);
        self.check(sent);
    }

    /// Looks at the branch, the API and the MCP servers again now and then.
    fn probe(
        &self,
        sbx: crate::sbx::Sbx,
        profile: crate::harness::Profile,
        sandbox: String,
        mcp: Vec<String>,
        workspace: Option<PathBuf>,
    ) {
        let (tx, waker, stop) = (self.commands.clone(), self.waker.clone(), Arc::clone(&self.stop_probes));
        let tern_checkout = Arc::clone(&self.tern_checkout);
        // Initial setup already started the checks. A newly activated
        // provider needs its first status immediately.
        let mut check_now = self.switching();
        thread::spawn(move || {
            let send = |update: Update| {
                let sent = !stop.load(Ordering::Relaxed) && tx.send(Command::Update(update)).is_ok();
                if let Some(waker) = &waker {
                    waker.wake();
                }
                sent
            };
            // Whether a click on the branch opens Tern's git block: asked
            // once, as it may install sand's plugin.
            if let Some(dir) = &workspace
                && !send(Update::TernReview(crate::panes::tern_reviews().then(|| crate::panes::review_link(dir))))
            {
                return;
            }
            let mut probed = Instant::now();
            loop {
                if let Some(dir) = workspace.as_ref().filter(|_| !tern_checkout.load(Ordering::Relaxed))
                    && !send(Update::Git(git::status(dir)))
                {
                    return;
                }
                if check_now || probed.elapsed() >= PROBE_EVERY {
                    check_now = false;
                    probed = Instant::now();
                    if !send(Update::Mcp(crate::mcp::status(&sbx, &mcp))) {
                        return;
                    }
                    if profile.api_check_url.is_some()
                        && !send(Update::Api(crate::runtime::check_api(&sbx, &sandbox, &profile)))
                    {
                        return;
                    }
                }
                let slept = Instant::now();
                while slept.elapsed() < BRANCH_EVERY {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
            }
        });
    }

    /// Opens the changes sheet, or reads them again in it: the diffs are read
    /// off the surface's thread, the sheet saying so meanwhile.
    fn show_changes(&mut self) {
        let Some(dir) = self.workspace.clone() else { return };
        self.t.changes = Some(None);
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            let changes = git::status(&dir).map(|g| g.changes).unwrap_or_default();
            if tx.send(Command::Update(Update::Diffs(git::diffs(&dir, &changes)))).is_ok()
                && let Some(waker) = &waker
            {
                waker.wake();
            }
        });
    }

    fn inspect(&mut self, show_log: bool) {
        use super::inspector::{Inspector, Snapshot};
        let Some((sbx, sandbox, cwd, _)) = &self.sandbox_files else {
            self.t.error("There is no active sandbox to inspect", None);
            return;
        };
        let previous = self.t.inspector.take().and_then(|panel| panel.snapshot);
        let panel = Inspector { request: Arc::new(()), cwd: cwd.clone(), snapshot: None };
        let scope = Arc::downgrade(&panel.request);
        self.t.inspector = Some(panel);
        let (sbx, name) = (sbx.clone(), sandbox.clone());
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        let log = self.agent.as_ref().and_then(|a| a.log.clone());
        thread::spawn(move || {
            let mut snapshot = if show_log { previous } else { None }.unwrap_or_else(|| Snapshot::read(&sbx, &name));
            if show_log {
                snapshot.log = Some(log_tail(log.as_deref()).unwrap_or_else(|| "No log output available".into()));
            }
            if tx.send(Command::Scoped(scope, Box::new(Command::Inspector(snapshot)))).is_ok()
                && let Some(waker) = waker
            {
                waker.wake();
            }
        });
    }

    fn preview_port(&mut self, binding: super::inspector::ports::Binding, split: bool) {
        // Ignore a click from a sheet that was closed or replaced.
        let visible = self
            .t
            .inspector
            .as_ref()
            .and_then(|panel| panel.snapshot.as_ref())
            .and_then(|snapshot| snapshot.ports.published.as_ref());
        if !visible.is_some_and(|ports| ports.contains(&binding)) {
            return;
        }
        let Some((sbx, sandbox, ..)) = &self.sandbox_files else { return };
        let (sbx, sandbox) = (sbx.clone(), sandbox.clone());
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        self.t.inspector = None;
        thread::spawn(move || {
            if let Err(error) = super::inspector::ports::preview(&sbx, &sandbox, &binding, split) {
                let _ = tx.send(Command::Log(Line::Error(format!("Preview of {sandbox} failed: {error}"))));
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        });
    }

    fn sandbox_shell(&mut self) {
        let (Some((sbx, sandbox, ..)), Some(pane), Some(tern)) =
            (&self.sandbox_files, crate::panes::own_pane(), crate::panes::host_tern())
        else {
            self.t.error("Open a sandbox session in a Tern pane first", None);
            return;
        };
        let (sbx, sandbox, launch) = (sbx.clone(), sandbox.clone(), self.shell_launch.clone());
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            if let Err(err) = crate::panes::sandbox_shell(&tern, &pane, &sbx, &launch) {
                let message = format!("Could not open a shell in {sandbox}: {err}");
                let _ = tx.send(Command::Log(Line::Error(message)));
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        });
    }

    /// Reads what fills the session's context, off the surface's thread.
    fn read_context(&mut self) {
        let (Some(launch), Some((sbx, ..))) = (&self.context_launch, &self.sandbox_files) else {
            self.t.breakdown_read = Reading::Unsupported;
            return;
        };
        if self.t.breakdown_read == Reading::Pending {
            self.context_again = true;
            return;
        }
        let Some(session) = self.session.clone() else { return };
        let model = self.settings().model;
        self.context_model = model.clone();
        self.context_again = false;
        self.t.breakdown_read = Reading::Pending;
        let (sbx, launch) = (sbx.clone(), launch.clone());
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            let breakdown = super::context::read(&sbx, launch, &session, model.as_deref().unwrap_or_default()).ok();
            if tx.send(Command::Update(Update::Context(session, breakdown))).is_ok()
                && let Some(waker) = &waker
            {
                waker.wake();
            }
        });
    }

    fn client(&mut self) -> Option<&mut Client> {
        self.agent.as_mut().map(|a| &mut a.client)
    }

    /// A failed write to the agent means it is gone.
    fn check(&mut self, sent: Option<io::Result<()>>) {
        if let Some(Err(err)) = sent
            && self.t.turn != Turn::Exited
        {
            let detail = log_tail(self.agent.as_ref().and_then(|a| a.log.as_deref()));
            self.t.exited(format!("Lost the connection to {}: {err}", self.info.product), detail, Instant::now());
        }
    }

    pub fn incoming(&mut self, message: Incoming) {
        let now = Instant::now();
        match message {
            Incoming::Update(id, update) => {
                self.route(id.as_deref(), &update, now);
                let ours = id.as_ref().is_none_or(|id| self.session.as_ref().is_none_or(|s| s == id));
                if ours
                    && update["sessionUpdate"] == "session_info_update"
                    && let Some(title) = update["title"].as_str().filter(|s| !s.trim().is_empty())
                {
                    self.provider_title = Some(title.to_owned());
                }
            }
            Incoming::Servers(id, reported) => {
                if id == self.session {
                    self.info.agent_mcp = servers::parse(&reported);
                    self.info.mcp_awaited = false;
                }
            }
            Incoming::Permission { id, params } => {
                // A request for a session neither ours nor a subagent's cannot be answered by the person.
                let asks = params["sessionId"].as_str();
                if !self.t.knows(asks, self.session.as_deref()) {
                    let sent = self.client().map(|c| c.permit(id, None));
                    self.check(sent);
                } else {
                    self.t.ask(id, &params, now);
                    let title = params["toolCall"]["title"].as_str().unwrap_or("a tool").to_string();
                    let agent = asks.and_then(|s| self.t.agent(s));
                    let who = agent.map_or_else(|| self.info.product.clone(), |a| a.name.clone());
                    self.t.note(format!("{who} asks to run {title}"), "warning");
                }
            }
            Incoming::Unsupported { id, method } => {
                let sent = self.client().map(|c| c.respond_unsupported(id, &method));
                self.check(sent);
            }
            Incoming::Response { id, result } => {
                if let Some(call) = self.client().and_then(|c| c.call(id)) {
                    self.response(call, result, now);
                }
            }
            Incoming::Closed => {
                if self.t.turn != Turn::Exited {
                    let detail = log_tail(self.agent.as_ref().and_then(|a| a.log.as_deref()));
                    self.t.exited(format!("{} exited", self.info.product), detail, now);
                    self.t.note(format!("{} exited", self.info.product), "error");
                }
            }
        }
    }

    /// Applies an update of `session`, this chat's or a subagent's.
    pub(super) fn route(&mut self, session: Option<&str>, update: &Value, now: Instant) {
        self.t.route(session, self.session.as_deref(), update, now);
        if session.is_none_or(|s| self.session.as_deref().is_none_or(|own| own == s))
            && let Some(name) = servers::startup_failure(update)
        {
            servers::fail(&mut self.info.agent_mcp, name);
        }
        if update["sessionUpdate"] == "subagent_update" {
            let ended = self.t.withdraw_ended();
            self.cancel_asks(ended);
        }
    }

    /// Answers permission `requests` nobody waits for any more as cancelled.
    fn cancel_asks(&mut self, requests: Vec<Value>) {
        for request in requests {
            let sent = self.client().map(|c| c.permit(request, None));
            self.check(sent);
        }
    }

    /// The conversation's own requests; its subagents' stand until those end.
    fn cancel_own_asks(&mut self) {
        let own = self.t.withdraw(|_, ask| ask.agent.is_none());
        self.cancel_asks(own);
    }

    fn capabilities(&mut self, result: &Value) {
        let caps = &result["agentCapabilities"];
        let about = &result["agentInfo"];
        if let Some(version) = about["version"].as_str() {
            let name = about["title"].as_str().or(about["name"].as_str()).unwrap_or(&self.info.product);
            self.info.agent = Some((name.to_string(), version.to_string()));
        }
        self.can_load = caps["loadSession"].as_bool().unwrap_or(false);
        self.can_image = caps["promptCapabilities"]["image"].as_bool().unwrap_or(false);
        self.can_embed = caps["promptCapabilities"]["embeddedContext"].as_bool().unwrap_or(false);
        self.can_resume = !caps["sessionCapabilities"]["resume"].is_null();
        self.can_fork = !caps["sessionCapabilities"]["fork"].is_null();
        self.can_configure = !caps["sessionCapabilities"]["options"].is_null();
        if let Some(client) = self.client() {
            client.learn(result);
            self.info.mcp_awaited = client.reports_servers;
        }
    }

    pub(super) fn response(&mut self, call: Call, result: Result<Value, String>, now: Instant) {
        match (call, result) {
            (Call::Options, _) => {}
            (Call::Initialize, Ok(result)) => {
                self.capabilities(&result);
                if let Some(found) = self.source.take() {
                    self.open_history(found);
                } else {
                    self.start_new_session();
                }
            }
            (Call::NewSession, Ok(result)) => {
                self.session = result["sessionId"].as_str().map(str::to_string);
                self.link_source();
                // A conversation carried over keeps what it ran with.
                if self.source.is_none() {
                    self.load_preferences();
                    self.restore = self.t.preferences.settings(&self.info.harness);
                }
                self.ready(&result);
            }
            (Call::LoadSession | Call::ResumeSession, Ok(result)) => {
                self.exact = false;
                self.resumed();
                self.ready(&result);
            }
            (Call::LoadSession | Call::ResumeSession, Err(err)) => {
                self.t.resuming = None;
                self.restore = None;
                self.session = self.previous.take();
                if self.exact {
                    return self.history_error(format!("The session could not be resumed: {err}"));
                }
                if let Some(found) = self.source.take() {
                    self.carry(found);
                    // Carried, the conversation goes on in a new session; either way the person hears why.
                    let how = if self.source.is_some() { "; it goes on from its transcript" } else { "" };
                    let product = &self.info.product;
                    self.t.entries.push(Entry::Notice(format!("{product} could not resume the session ({err}){how}")));
                } else {
                    self.t.error(format!("The session could not be resumed: {err}"), None);
                    self.t.turn = Turn::Idle;
                }
            }
            (Call::ForkSession, Ok(result)) => {
                self.source = None;
                self.provider_title = None;
                let original = self.previous.take().unwrap_or_default();
                self.session = result["sessionId"].as_str().map(str::to_string);
                // The copy goes on with what the original runs with.
                self.restore = Some(self.settings());
                self.t.entries.push(Entry::Notice(format!(
                    "Forked: this conversation goes on in a new session; /resume {original} returns to the original"
                )));
                self.ready(&result);
            }
            (Call::ForkSession, Err(err)) => {
                self.previous = None;
                self.t.error(format!("The session could not be forked: {err}"), None);
                self.t.turn = Turn::Idle;
            }
            (Call::ListSessions | Call::RecentSessions, result) => {
                let rows = result
                    .as_ref()
                    .ok()
                    .and_then(|r| r["sessions"].as_array())
                    .map(|all| all.iter().filter_map(SessionEntry::parse).collect::<Vec<_>>())
                    .unwrap_or_default();
                if call == Call::RecentSessions {
                    let current = self.session.clone();
                    if let Some(others) = self.others.clone() {
                        self.background(move || Command::Recent(current, rows, others.finder.sessions()));
                    } else {
                        self.t.last_session = rows.into_iter().find(|s| Some(&s.id) != current.as_ref());
                    }
                    return;
                }
                let Some(picker) = self.t.picker.as_mut().filter(|p| !p.all) else { return };
                picker.listed_at = Some(crate::state::now() as i64);
                // The transcripts still list sessions; the picker says why the agent's own are missing.
                if let Err(err) = result {
                    picker.error = Some(format!("{} does not list its sessions over ACP ({err})", self.info.product));
                }
                if self.others.is_some() {
                    // Show the combined list once, never a transient list of
                    // provider sessions with their implementation titles.
                    self.discover(rows);
                } else {
                    picker.sessions = rows;
                    picker.loading = false;
                }
            }
            (Call::Initialize | Call::NewSession, Err(err)) => {
                let product = &self.info.product;
                let detail = err.to_lowercase().contains("authentication required").then(|| {
                    format!(
                        "{product} is not signed in. Start the session again and sand offers to sign it in through sbx \
                         (it may recreate the sandbox to pick the sign-in up; history is kept)."
                    )
                });
                self.t.exited(format!("{product} could not start a session: {err}"), detail, now);
            }
            (Call::Prompt, Ok(result)) => {
                let stop = result["stopReason"].as_str();
                self.t.turn_ended(stop, &result["usage"], now);
                // The agent can change them during a turn (`/model` as a prompt).
                self.remember();
                // ACP can report a model failure as a successful response with a stop reason.
                let failure = match stop {
                    Some("max_tokens") => Some("Token limit reached"),
                    Some("max_turn_requests") => Some("Request limit reached"),
                    Some("refusal") => Some("The model refused the request"),
                    _ => None,
                };
                if let Some(message) = failure {
                    self.composer.refuse(message, "error");
                }
                if let Some(poke) = &self.usage_poke {
                    poke();
                }
                self.read_context();
                if self.t.next_model.is_some() {
                    if !matches!(stop, Some("end_turn") | None) {
                        self.pause_queue();
                    }
                    self.begin_switch();
                    return;
                }
                if let Some(prompt) = self.forced.take() {
                    // The stop was for this message: it goes now, and the queue runs on after it.
                    self.t.queue_paused = false;
                    self.prompt(prompt);
                    return;
                }
                let product = self.info.product.clone();
                match stop {
                    Some("end_turn") | None => {
                        self.t.note(format!("{product} finished"), "success");
                        self.flush_queue();
                    }
                    Some(reason) => {
                        if failure.is_none() {
                            self.t.note(format!("{product} stopped ({})", reason.replace('_', " ")), "warning");
                        }
                        self.pause_queue();
                    }
                }
            }
            (Call::Prompt, Err(err)) => {
                self.composer.refuse(err, "error");
                self.t.turn_ended(None, &Value::Null, now);
                // A forced message waits at the head of the paused queue.
                if let Some(prompt) = self.forced.take() {
                    self.t.queue_mut().insert(0, prompt);
                }
                self.pause_queue();
                if self.t.next_model.is_some() {
                    self.begin_switch();
                }
            }
            (Call::SetMode, Ok(_)) => self.t.mode = self.asked_mode.take().or(self.t.mode.take()),
            (Call::SetModel, Ok(_)) => {
                self.t.model = self.asked_model.take().or(self.t.model.take());
                self.setting_changed();
            }
            (Call::SetConfig, Ok(result)) => {
                self.t.set_options(&result["configOptions"]);
                self.setting_changed();
            }
            (Call::SetModel | Call::SetConfig, Err(err)) => {
                self.asked_model = None;
                self.composer.refuse(format!("The setting could not be changed: {err}"), "error");
                if self.restoring {
                    self.restore_settings();
                }
            }
            (Call::SetMode, Err(err)) => {
                self.asked_mode = None;
                self.composer.refuse(format!("The mode could not be changed: {err}"), "error");
            }
        }
    }

    /// Sends `prompt` now: at once when the agent is free, else by stopping
    /// the running turn and sending it as soon as the stop is confirmed.
    fn force(&mut self, prompt: Prompt) {
        if prompt.is_empty() {
            return;
        }
        match self.t.turn {
            Turn::Idle => self.prompt(prompt),
            Turn::Working => {
                // A second force while the first waits: the first goes back to the queue's head.
                if let Some(earlier) = self.forced.replace(prompt) {
                    self.t.queue_mut().insert(0, earlier);
                }
                if let Some(session) = self.session.clone() {
                    self.cancel_own_asks();
                    let sent = self.client().map(|c| c.cancel(&session));
                    self.check(sent);
                }
            }
            // Nothing runs to stop: it waits at the head of the queue.
            Turn::Setup | Turn::Starting => self.t.queue_mut().insert(0, prompt),
            Turn::Exited => {}
        }
    }

    /// Ctrl+Enter: the draft forced past the running turn.
    fn force_draft(&mut self) {
        if (self.composer.is_empty() && self.composer.images.is_empty()) || self.t.turn == Turn::Exited {
            return;
        }
        if !self.pastes_ready() {
            return;
        }
        self.t.view_agent(None);
        if !self.composer.images.is_empty() && !self.can_image && self.session.is_some() {
            let product = &self.info.product;
            self.composer.refuse(format!("{product} does not take images over ACP; remove them to send"), "error");
            return;
        }
        let draft = self.composer.take();
        let text = self.composer.expand(&draft);
        if commands::parse(&text).is_some() && self.composer.images.is_empty() {
            // Commands run as Enter runs them.
            self.composer.set(&draft);
            return self.submit();
        }
        self.keep_sent(&draft);
        let links = self.links(&text);
        let prompt = Prompt { text, images: std::mem::take(&mut self.composer.images), links, context: Vec::new() };
        self.force(prompt);
    }

    /// A stop or a failure holds the follow-ups until the person says.
    fn pause_queue(&mut self) {
        self.t.queue_paused = !self.t.queue.is_empty();
    }

    /// The stored session is all on screen: what follows is new.
    fn resumed(&mut self) {
        let title = self.t.resuming.take().unwrap_or_default();
        if self.source.as_ref().is_none_or(|s| s.earlier.is_empty()) {
            self.t.entries.push(Entry::Resumed(title));
        }
    }

    /// A session is open (new or resumed): takes its modes, models and
    /// settings, and first goes back to the model and effort it last ran with.
    fn ready(&mut self, result: &Value) {
        let modes = &result["modes"];
        if let Some(available) = modes["availableModes"].as_array() {
            self.t.modes = available.iter().filter_map(|m| Choice::parse(m, "id")).collect();
        }
        if let Some(mode) = modes["currentModeId"].as_str() {
            self.t.mode = Some(mode.to_string());
        }
        self.t.set_models(&result["models"]);
        self.t.set_options(&result["configOptions"]);
        let attached = self.client().map(|c| c.attached()).unwrap_or_default();
        servers::attach(&mut self.info.agent_mcp, attached);
        self.restore_settings();
    }

    /// Sets what is left of `restore`, one setting at a time (the efforts on
    /// offer depend on the model), then lets the session begin. An agent can
    /// open a session with the model and effort its settings file has.
    fn restore_settings(&mut self) {
        self.restoring = false;
        while let Some(wanted) = &mut self.restore {
            let (setting, value) = if let Some(model) = wanted.model.take() {
                (Setting::Model, model)
            } else if let Some(effort) = wanted.effort.take() {
                (Setting::Effort, effort)
            } else {
                self.restore = None;
                break;
            };
            let (choices, current) = self.t.choices(setting);
            match choice_for(&self.t, setting, &value) {
                Some(id) if current != Some(&id) => {
                    if self.set(setting, &id) {
                        self.restoring = true;
                        self.t.turn = Turn::Starting;
                        return;
                    }
                }
                None if setting == Setting::Model && !choices.is_empty() => {
                    let now = self.t.model_name().unwrap_or("the default model").to_string();
                    self.t
                        .entries
                        .push(Entry::Notice(format!("{value} is no longer offered; this session uses {now}")));
                }
                _ => {}
            }
        }
        self.begin();
    }

    /// A model or effort is set: the next one to restore, or one to remember.
    fn setting_changed(&mut self) {
        if self.restoring {
            return self.restore_settings();
        }
        self.remember();
        // Another model can have another window and compact elsewhere.
        if self.settings().model != self.context_model {
            self.read_context();
        }
    }

    /// The model and effort in use, as the agent's own values.
    fn settings(&self) -> Settings {
        let current = |setting| self.t.choices(setting).1.filter(|v| !v.is_empty()).map(str::to_string);
        Settings { model: current(Setting::Model), effort: current(Setting::Effort) }
    }

    /// Writes down the model and effort of this session, for when it is opened again.
    fn remember(&mut self) {
        // While one opens, what shows is not its own yet.
        if self.t.turn == Turn::Starting {
            return;
        }
        let (Some(session), Some(others)) = (&self.session, &self.others) else { return };
        let now = (format!("{}:{session}", self.info.harness), self.settings());
        if now.1 == Settings::default() || self.remembered.as_ref() == Some(&now) {
            return;
        }
        if let Err(e) = others.finder.remember(&self.info.sandbox, &now.0, &now.1) {
            self.t.note(format!("Could not remember the session's model: {e:#}"), "warning");
        }
        self.remembered = Some(now);
    }

    /// The session begins: sends a prompt that waited for it.
    fn begin(&mut self) {
        self.t.turn = Turn::Idle;
        self.read_context();
        // A new session's welcome offers to continue the one before.
        if self.t.entries.is_empty() && self.t.last_session.is_none() && self.source.is_none() {
            let cwd = self.cwd();
            let sent = self.client().map(|c| c.request(Call::RecentSessions, serde_json::json!({"cwd":cwd})));
            self.check(sent);
        }
        self.flush_queue();
    }

    /// Don't redirect a queued click after the previous turn finished and
    /// changed the order, or after a different edit was opened.
    fn queue_action(&mut self, revision: u64, action: QueueAction) {
        if revision != self.t.queue_revision
            || matches!(action, QueueAction::Save | QueueAction::Cancel) != self.t.queue_edit.is_some()
        {
            return;
        }
        match action {
            QueueAction::Edit(index) => self.edit_queued(index),
            QueueAction::Save => self.finish_queue_edit(true),
            QueueAction::Cancel => self.finish_queue_edit(false),
            QueueAction::Move(index, step) => {
                let len = self.t.queue.len();
                if index < len
                    && let Some(to) = index.checked_add_signed(step).filter(|to| *to < len)
                {
                    self.t.queue_mut().swap(index, to);
                }
            }
            QueueAction::Remove(index) => {
                if index < self.t.queue.len() {
                    self.t.queue_mut().remove(index);
                }
                self.t.queue_paused &= !self.t.queue.is_empty();
            }
            QueueAction::Force(index) => {
                if index < self.t.queue.len() {
                    let prompt = self.t.queue_mut().remove(index);
                    self.force(prompt);
                }
            }
            QueueAction::Continue => {
                self.t.queue_paused = false;
                self.flush_queue();
            }
            QueueAction::Discard => {
                self.t.queue_mut().clear();
                self.t.queue_paused = false;
            }
        }
    }

    /// Park the entire composer while editing. Keep the original in the queue
    /// until Save so that Escape never has to reconstruct it.
    fn edit_queued(&mut self, index: usize) {
        let Some(prompt) = self.t.queue.get(index) else { return };
        let draft = std::mem::take(&mut self.composer);
        self.clipboard_target = Arc::new(());
        self.t.queue_revision += 1;
        self.t.queue_edit = Some((self.t.queue.len() - index, Box::new(draft)));
        self.composer.set(&prompt.text);
        self.composer.images.clone_from(&prompt.images);
    }

    fn finish_queue_edit(&mut self, save: bool) {
        let Some((from_end, _)) = self.t.queue_edit else { return };
        if save {
            if !self.pastes_ready() {
                return;
            }
            let text = self.composer.expand(&self.composer.draft);
            if text.trim().is_empty() && self.composer.images.is_empty() {
                self.composer.refuse("Enter a message or cancel to keep the original", "warning");
                return;
            }
            if self.composer.images.is_empty() && commands::parse(&text).is_some() {
                self.composer.refuse("sand's commands cannot wait in the queue. Cancel to run one", "warning");
                return;
            }
            if !self.composer.images.is_empty() && !self.can_image && self.session.is_some() {
                self.composer.refuse("Remove the images before saving with this agent", "warning");
                return;
            }
            let links = self.links(&text);
            let index = self.t.queue.len() - from_end;
            let prompt = &mut self.t.queue[index];
            prompt.text = text;
            prompt.links = links;
            prompt.images = std::mem::take(&mut self.composer.images);
        }
        if let Some((_, draft)) = self.t.queue_edit.take() {
            self.clipboard_target = Arc::new(());
            self.t.queue_revision += 1;
            self.composer = *draft;
        }
        self.flush_queue();
    }

    /// Takes the last saves of the pastes open in a split. False holds the
    /// message: a save could not be read, or edits there may not be saved yet.
    fn pastes_ready(&mut self) -> bool {
        self.composer.poll_pastes(true).is_ok() && !self.composer.warn_open_pastes()
    }

    /// Sends the next follow-up, when the agent is free and the queue runs.
    fn flush_queue(&mut self) {
        if self.t.turn != Turn::Idle || self.t.queue_paused || self.t.queue.is_empty() || self.t.queue_edit.is_some() {
            return;
        }
        let prompt = self.t.queue_mut().remove(0);
        self.prompt(prompt);
    }

    fn cwd(&self) -> String {
        self.agent.as_ref().map(|a| a.cwd.clone()).unwrap_or_default()
    }

    /// How an answer given in the pane, or a mount the agent asked for,
    /// turned out: the person hears, and the agent with the next message.
    fn told(&mut self, asked: Asked, outcome: Outcome) {
        let note = match &asked {
            Asked::Blocked { asked, blocked } => {
                self.t.confirm_blocked(asked, blocked);
                return;
            }
            Asked::Host(host) => {
                self.t.blocked.retain(|b| b.host != *host);
                (outcome.allowed && !host.is_empty()).then(|| {
                    format!(
                        "[sand] The user allowed {host} for this sandbox. \
                         Requests to it that were blocked earlier failed; retry them if they are still needed."
                    )
                })
            }
            Asked::Mount(_) if outcome.allowed => Some(format!(
                "[sand] With the user's approval sand {}; it is available in the sandbox now.",
                outcome.message
            )),
            Asked::Mount(path) => Some(format!("[sand] The directory {path} was not mounted: {}.", outcome.message)),
        };
        self.agent_notes.extend(note);
        if !outcome.ok {
            self.t.error(outcome.message, None);
            return;
        }
        self.t.note(outcome.message.clone(), if outcome.allowed { "success" } else { "muted" });
        self.t.entries.push(Entry::Notice(outcome.message));
    }

    /// Runs one of sand's commands.
    fn builtin(&mut self, command: Builtin) {
        let changes_session = matches!(command, Builtin::Sessions | Builtin::Resume(_) | Builtin::New | Builtin::Fork);
        if changes_session && self.refuse_while_switching() {
            return;
        }
        match command {
            Builtin::AllSessions => {
                let (Some(others), Some(dirs)) = (self.others.clone(), self.info.dirs.clone()) else {
                    self.composer.refuse("No sandbox history available here", "error");
                    return;
                };
                self.t.picker = Some(SessionPicker { all: true, loading: true, ..SessionPicker::default() });
                let open = self.open_key();
                self.background(move || {
                    let sessions = others.finder.sessions();
                    let eligible =
                        eligible_splits(&sessions, &dirs, open.as_deref(), Sbx::prepared(false).list().ok().as_deref());
                    let rows = sessions
                        .into_iter()
                        .filter(|s| eligible.contains(&s.key()))
                        .map(|s| {
                            let mut row = saved_entry(&s);
                            row.id = s.key();
                            row.harness = Some(s.last_used().kind.harness().to_owned());
                            row
                        })
                        .collect();
                    Command::AllSessions(rows)
                });
            }
            Builtin::Sessions | Builtin::Resume(None) => {
                let current = self.session.clone();
                self.t.picker = Some(SessionPicker { loading: true, current, ..SessionPicker::default() });
                let cwd = self.cwd();
                let sent = self.client().map(|c| c.list_sessions(&cwd));
                self.check(sent);
            }
            Builtin::Resume(Some(id)) => match self.others.clone() {
                // Reading every transcript takes a while: off the surface's thread.
                Some(others) => self.background(move || Command::ResumeId(id, others.finder.sessions())),
                None => self.resume_id(id),
            },
            Builtin::New => {
                self.t.reset_conversation();
                self.t.last_session = None;
                self.session = None;
                self.source = None;
                self.restore = None;
                if let Some(c) = self.client() {
                    c.history = None;
                }
                self.t.turn = Turn::Starting;
                self.start_new_session();
            }
            Builtin::Fork => self.fork(),
            Builtin::Mount(None) => {
                self.composer.refuse("Say which directory: /mount <dir>, or <dir>:ro for read-only", "error");
            }
            Builtin::Mount(Some(dir)) => match &self.approvals {
                Some(answers) if answers.send(Answered::Mount(dir.clone())).is_ok() => {
                    self.t.entries.push(Entry::Notice(format!("Mounting {dir}…")));
                }
                _ => self
                    .composer
                    .refuse(format!("sand cannot mount from here; run `sand mount {dir}` on this computer"), "error"),
            },
            Builtin::Settings => self.apply_msg(Msg::Settings(Action::Open)),
            Builtin::Help => {
                let agent = self.t.commands.iter().map(|c| format!("/{}", c.name)).collect::<Vec<_>>().join(" ");
                let sand: Vec<String> =
                    commands::builtins().map(|c| format!("/{} — {}", c.name, c.description)).collect();
                let mut text = sand.join("\n");
                if !agent.is_empty() {
                    text.push_str(&format!("\n{}: {agent}", self.info.product));
                }
                self.t.entries.push(Entry::Notice(text));
            }
        }
    }

    /// Whether another provider's agent is about to take over the chat.
    fn switching(&self) -> bool {
        self.t.next_model.is_some() || self.reopening
    }

    /// While a switch is under way nothing may change the session: it takes
    /// the conversation as it was when it began. Says so when one is.
    fn refuse_while_switching(&mut self) -> bool {
        if !self.switching() {
            return false;
        }
        self.composer.refuse("Wait for the switch to finish first", "error");
        true
    }

    /// `/resume <id>`: a conversation the transcripts know, else the agent's own session.
    fn resume_id(&mut self, id: String) {
        if self.refuse_while_switching() {
            return;
        }
        if let Ok(found) = transcript::pick(&self.discovered, &id, None) {
            self.open_history(found.clone());
        } else {
            self.resume(SessionEntry { id, ..SessionEntry::default() });
        }
    }

    /// Opens a session picked in the session picker where it was last used:
    /// here, or in its own harness, which brings back its model.
    fn split_session(&mut self, session: &SessionEntry) {
        let Some(key) = session.reopen.clone() else { return };
        self.t.picker = None;
        self.background(move || Command::SplitSession(open_split(&key)));
    }

    fn reopen(&mut self, session: SessionEntry) {
        if self.t.picker.as_ref().is_some_and(|p| p.all) {
            return self.split_session(&session);
        }
        if session.harness.is_some() { self.reopen_there(&session) } else { self.resume(session) }
    }

    /// Leaves this session for `session`, which the agent loads (replaying
    /// its conversation) or resumes; another harness's goes on here from its
    /// transcript.
    fn resume(&mut self, session: SessionEntry) {
        if self.refuse_while_switching() {
            return;
        }
        if let Some(found) = self.found(&session) {
            return self.open_history(found);
        }
        self.source = None;
        if let Some(c) = self.client() {
            c.history = None;
        }
        self.open_local(session);
    }

    fn open_local(&mut self, session: SessionEntry) {
        self.t.picker = None;
        if !self.can_load && !self.can_resume {
            let product = &self.info.product;
            self.composer.refuse(format!("{product} cannot resume sessions over ACP"), "error");
            return;
        }
        let (cwd, load) = (session.cwd.clone().unwrap_or_else(|| self.cwd()), self.can_load);
        self.opening(&session);
        let sent = self.client().map(|c| c.open_session(&session.id, &cwd, load));
        self.check(sent);
    }

    /// Shows that `session` is being opened, in place of the conversation.
    fn opening(&mut self, session: &SessionEntry) {
        self.sent_here = false;
        self.restoring = false;
        let opened =
            self.source.as_ref().filter(|s| s.id == session.id).map(|s| last_settings(self.others.as_ref(), s));
        self.restore = opened.or_else(|| {
            let key = format!("{}:{}", self.info.harness, session.id);
            self.others.as_ref()?.finder.settings(&self.info.sandbox, &key)
        });
        self.provider_title = session.title.clone();
        self.previous = self.session.replace(session.id.clone());
        self.t.reset_conversation();
        self.t.resuming = Some(session.label());
        self.t.turn = Turn::Starting;
    }

    fn start_new_session(&mut self) {
        self.provider_title = None;
        self.sent_here = false;
        let cwd = self.cwd();
        let model = self
            .t
            .option(Setting::Model)
            .filter(|_| self.can_configure && self.source.is_some())
            .map(|o| (o.id.clone(), o.current.clone()));
        let sent = self.client().map(|c| match model {
            Some((config, id)) => c.new_with_model(&cwd, &config, &id),
            None => c.new_session(&cwd),
        });
        self.check(sent);
    }

    /// The session open here, as a transcript's key names it.
    fn open_key(&self) -> Option<String> {
        Some(format!("{}:{}", self.info.harness, self.session.as_deref()?))
    }

    /// Looks for the other harnesses' sessions, off the surface's thread.
    fn discover(&self, rows: Vec<SessionEntry>) {
        let Some(others) = self.others.clone() else { return };
        let (dirs, open) = (self.info.dirs.clone(), self.open_key());
        self.background(move || {
            let sessions = others.finder.sessions();
            let eligible = dirs
                .map(|dirs| {
                    eligible_splits(&sessions, &dirs, open.as_deref(), Sbx::prepared(false).list().ok().as_deref())
                })
                .unwrap_or_default();
            Command::Discovered(rows, sessions, eligible)
        });
    }

    /// Adds what the transcripts say to the picker, once the agent has listed
    /// its own sessions: the model each last used, and the sessions of the
    /// other harnesses in this workspace.
    fn merge_discovered(&self, picker: &mut SessionPicker) {
        let harness = self.info.harness.clone();
        let mut places = vec![self.cwd()];
        places.extend(self.workspace.as_ref().map(|w| crate::paths::container_path(&w.to_string_lossy())));
        places.retain(|p| !p.is_empty());
        for found in &self.discovered {
            if !places.iter().any(|p| found.in_workspace(p)) {
                continue;
            }
            let kind = found.last_used().kind.harness();
            let root = found.root();
            // Two continuations of one session share its root: each is named by its own last part.
            let shared = self.discovered.iter().filter(|d| d.root().key() == root.key()).count() > 1;
            let id = if shared { &found.id } else { &root.id };
            let local = |id: &str| found.parts().any(|p| p.kind.harness() == harness && p.id == id);
            let mut title = found.title.clone();
            picker.sessions.retain(|row| {
                if row.harness.is_none() && local(&row.id) {
                    if row.id == root.id && row.title.is_some() {
                        title = row.title.clone();
                    }
                    return false;
                }
                row.id != *id
            });
            let continues_source = self
                .source
                .as_ref()
                .is_some_and(|s| if shared { s.key() == found.key() } else { s.root().key() == root.key() });
            if self.session.as_deref().is_some_and(local) || continues_source {
                picker.current = Some(id.clone());
                picker.sessions.retain(|s| Some(&s.id) != self.session.as_ref());
            }
            picker.sessions.push(SessionEntry {
                id: id.clone(),
                title,
                harness: (kind != harness).then(|| kind.to_owned()),
                ..saved_entry(found)
            });
        }
        picker.sort_newest_first();
    }

    fn found(&self, session: &SessionEntry) -> Option<History> {
        self.discovered.iter().find(|d| d.parts().any(|p| p.id == session.id)).cloned().map(|mut found| {
            if session.title.is_some() {
                found.title = session.title.clone();
            }
            found
        })
    }

    fn open_history(&mut self, found: History) {
        if !is_local(&found, &self.info) || !(self.can_load || self.can_resume) {
            if self.exact {
                return self.history_error("The agent cannot resume this conversation over ACP".into());
            }
            return self.carry(found);
        }
        let (history, items) = match stage_before(&found, self.others.as_ref(), self.can_load) {
            Ok(staged) => staged,
            Err(e) => return self.history_error(format!("{e:#}")),
        };
        if let Some(c) = self.client() {
            c.history = history;
        }
        let entry = entry_of(&found);
        self.source = Some(found);
        self.open_local(entry);
        self.t.replay(items);
    }

    /// The history could not be opened. From the picker, it says so and the
    /// chat stays as it was; with no session to stay in (a `--from` start, or
    /// a resume that failed), the chat goes on in a new one, without it.
    fn history_error(&mut self, message: String) {
        if self.exact {
            self.t.exited(message, None, Instant::now());
            return;
        }
        if let Some(p) = &mut self.t.picker {
            p.error = Some(message);
            return;
        }
        self.t.error(message, None);
        if self.session.is_some() || self.agent.is_none() {
            self.t.turn = Turn::Idle;
            return;
        }
        self.source = None;
        self.restore = None;
        if let Some(c) = self.client() {
            c.history = None;
        }
        self.t.turn = Turn::Starting;
        self.start_new_session();
    }

    fn carry(&mut self, found: History) {
        let Some(others) = &self.others else {
            return self.history_error("sand cannot carry that conversation into this chat".to_string());
        };
        if self.agent.as_ref().is_some_and(|a| !a.client.system_prompt) {
            return self.history_error(format!(
                "{} cannot receive background context. Update its ACP adapter.",
                self.info.product
            ));
        }
        let (note, items) = match transcript::stage_items(&found, &others.runtime, &others.sandbox_home) {
            Ok(pair) => pair,
            Err(e) => return self.history_error(format!("{e:#}")),
        };
        if let Some(c) = self.client() {
            c.history = Some(note);
        }
        // From this harness (another sandbox, or the host), it keeps its model.
        let used = found.last_used();
        self.restore = (used.kind.harness() == self.info.harness).then(|| last_settings(self.others.as_ref(), used));
        self.source = Some(found);
        self.t.picker = None;
        self.t.reset_conversation();
        self.t.replay(items);
        self.session = None;
        self.t.turn = Turn::Starting;
        self.start_new_session();
    }

    fn link_source(&mut self) {
        if let (Some(parent), Some(id), Some(others)) = (&self.source, &self.session, &self.others)
            && let Err(e) = others.finder.link(&self.info.sandbox, &format!("{}:{id}", self.info.harness), parent)
        {
            self.t.error(format!("Could not save conversation: {e:#}"), None);
        }
    }

    /// Opens another harness's session in that harness, behind this chat,
    /// which stays as it is until that one is ready to take its place.
    fn reopen_there(&mut self, session: &SessionEntry) {
        if self.refuse_while_switching() {
            return;
        }
        if self.t.turn != Turn::Idle {
            self.composer.refuse("Wait for the turn to finish first", "error");
            return;
        }
        let Some(found) = self.found(session) else {
            if let Some(picker) = self.t.picker.as_mut() {
                picker.error = Some("sand no longer finds that session's transcript".to_string());
            }
            return;
        };
        self.t.picker = None;
        self.t.resuming = Some(session.label());
        self.t.turn = Turn::Starting;
        self.reopening = true;
        self.begin_reopen(found);
    }

    /// Where the chat goes on, once it left the harness sand was started with.
    pub fn moved_to(&self) -> Option<super::Place> {
        let here = || Some(format!("{}:{}", self.info.harness, self.session.as_deref()?));
        // Until something is said here, the conversation is still the one it came from.
        let session = if self.sent_here { here() } else { self.source.as_ref().map(History::key) };
        self.moved.then(|| super::Place {
            harness: self.info.harness.clone(),
            sandbox: self.info.sandbox.clone(),
            session,
            workspace: self.workspace.clone(),
        })
    }

    /// Goes on in a copy of this session, its conversation kept on screen.
    fn fork(&mut self) {
        let product = &self.info.product;
        if !self.can_fork {
            self.composer.refuse(format!("{product} cannot fork sessions over ACP"), "error");
            return;
        }
        let Some(session) = self.session.clone() else {
            self.composer.refuse("There is no session to fork yet", "error");
            return;
        };
        self.previous = Some(session.clone());
        self.t.turn = Turn::Starting;
        let cwd = self.cwd();
        let sent = self.client().map(|c| c.fork_session(&session, &cwd));
        self.check(sent);
    }

    /// Sends `prompt` now, or queues it while the agent works or starts.
    /// False when it can go nowhere (the queue is full).
    fn send(&mut self, prompt: Prompt) -> bool {
        if prompt.is_empty() {
            return true;
        }
        match self.t.turn {
            Turn::Idle if self.t.queue.is_empty() || self.t.queue_paused => {
                self.prompt(prompt);
                true
            }
            Turn::Idle | Turn::Setup | Turn::Starting | Turn::Working if self.t.queue.len() < QUEUE => {
                self.t.queue_mut().push(prompt);
                self.flush_queue();
                true
            }
            _ => false,
        }
    }

    fn prompt(&mut self, mut prompt: Prompt) {
        let Some(session) = self.session.clone() else { return };
        prompt.context = std::mem::take(&mut self.agent_notes);
        // The files as they are now, for a prompt that waited in the queue.
        if let Some(root) = self.workspace.as_deref().filter(|_| self.can_embed) {
            for link in &mut prompt.links {
                link.text = files::contents(root, &self.mounts, link);
            }
        }
        self.remember();
        self.t.notes.clear();
        self.sent_here = true;
        self.t.prompt(&prompt, Instant::now());
        let sent = self.client().map(|c| c.prompt(&session, &prompt));
        self.check(sent);
    }

    fn submit(&mut self) {
        if self.t.queue_edit.is_some() {
            return self.finish_queue_edit(true);
        }
        if (self.composer.is_empty() && self.composer.images.is_empty()) || self.t.turn == Turn::Exited {
            return;
        }
        if !self.pastes_ready() {
            return;
        }
        // It goes to the conversation, not to the subagent on screen.
        self.t.view_agent(None);
        if !self.composer.images.is_empty() && !self.can_image && self.session.is_some() {
            let product = &self.info.product;
            self.composer.refuse(format!("{product} does not take images over ACP; remove them to send"), "error");
            return;
        }
        // Pastes' placeholders go as what was pasted; a draft kept keeps them.
        let draft = self.composer.take();
        let text = self.composer.expand(&draft);
        match commands::parse(&text).filter(|_| self.composer.images.is_empty()) {
            Some(command) if self.t.turn == Turn::Idle || command == Builtin::Settings => {
                self.keep_sent(&draft);
                self.builtin(command);
            }
            // sand's commands wait for the session; the agent's go as a prompt.
            Some(_) => self.composer.set(&draft),
            None => {
                let links = self.links(&text);
                let prompt = Prompt {
                    text: text.clone(),
                    images: std::mem::take(&mut self.composer.images),
                    links,
                    context: Vec::new(),
                };
                if self.send(prompt.clone()) {
                    self.keep_sent(&draft);
                } else {
                    self.composer.set(&draft);
                    self.composer.images = prompt.images;
                    self.composer.refuse(
                        format!("{QUEUE} follow-ups are waiting already; this one stays in the composer"),
                        "warning",
                    );
                }
            }
        }
    }

    /// Keeps a draft sent for ↑, here and in the sandbox's file of them.
    fn keep_sent(&mut self, draft: &str) {
        self.clipboard_target = Arc::new(());
        let sent = self.composer.sent_of(draft);
        if self.composer.record(sent.clone())
            && let Some(path) = &self.info.prompts
            && let Err(err) = prompts::append(path, &sent)
        {
            crate::log::warn(format!("could not keep the message for ↑ in {}: {err}", path.display()));
        }
    }

    /// Reads the clipboard, off this thread, for an image or else text: a
    /// paste with no text is how Tern hands over a pasted image, and Ctrl+V
    /// comes as a key.
    fn paste_clipboard(&mut self) {
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        let target = Arc::downgrade(&self.clipboard_target);
        thread::spawn(move || {
            let result = Command::Pasted(super::clipboard::read());
            let _ = tx.send(Command::Scoped(target, Box::new(result)));
            if let Some(waker) = &waker {
                waker.wake();
            }
        });
    }

    fn pasted(&mut self, clip: std::result::Result<Clip, String>) {
        match clip {
            Ok(Clip::Text(text)) => self.composer.paste(&text),
            Ok(Clip::Image(..)) if self.composer.images.len() >= MAX_IMAGES => {
                self.composer.refuse(format!("{MAX_IMAGES} images is as many as one message takes"), "warning");
            }
            Ok(Clip::Image(data, mime)) => {
                let dims = super::clipboard::png_size(&data);
                self.pasted_count += 1;
                // The lowest number no image in the composer has.
                let name = (1..)
                    .map(|n| format!("Image {n}"))
                    .find(|name| self.composer.images.iter().all(|i| &i.name != name))
                    .unwrap_or_default();
                self.composer.images.push(Image {
                    id: self.pasted_count,
                    data: std::sync::Arc::new(data),
                    mime: mime.to_string(),
                    name,
                    dims,
                    blob: None,
                });
            }
            Err(why) => self.composer.refuse(format!("Nothing pasted: {why}"), "warning"),
        }
    }

    /// The files `text` mentions.
    fn links(&self, text: &str) -> Vec<files::Link> {
        self.workspace.as_deref().map(|root| files::links(text, root, &self.mounts)).unwrap_or_default()
    }

    /// Lists the workspace's files, off this thread.
    fn list_files(&mut self) {
        let Some(dir) = self.workspace.clone() else { return };
        self.files_listed = Some(Instant::now());
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            let _ = tx.send(Command::Files(files::list(&dir)));
            if let Some(waker) = &waker {
                waker.wake();
            }
        });
    }

    /// Lists them again while an `@` mention is typed, once the list is old;
    /// for one reaching above the workspace, the directory it names.
    fn refresh_files(&mut self) {
        let Some((_, query)) = self.composer.mention() else { return };
        match files::above(&query) {
            Some(dir) => self.list_above(dir.to_string()),
            None if self.files_listed.is_none_or(|listed| listed.elapsed() >= FILES_EVERY) => self.list_files(),
            None => {}
        }
    }

    /// Lists what the sandbox has in `dir` above the workspace, off this
    /// thread, unless it was just listed.
    fn list_above(&mut self, dir: String) {
        let Some((sbx, sandbox, cwd, mounts)) = self.sandbox_files.clone() else { return };
        if self.above_listed.as_ref().is_some_and(|(d, at)| *d == dir && at.elapsed() < FILES_EVERY) {
            return;
        }
        self.above_listed = Some((dir.clone(), Instant::now()));
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            // Mounts change mid-session (`/mount`, `sand mount`): read them each time.
            let mounts = mounts();
            let listed = files::list_above(&sbx, &sandbox, &cwd, &mounts, &dir);
            let _ = tx.send(Command::Above(dir, listed, mounts));
            if let Some(waker) = &waker {
                waker.wake();
            }
        });
    }

    fn completions(&self) -> Vec<Completion> {
        completions(&self.t, &self.composer)
    }

    /// Takes the completion `index`. A command that takes nothing runs, the
    /// rest wait for what follows its name; a file takes the mention's place,
    /// and a directory stays open for what is in it.
    fn accept(&mut self, index: usize, run: bool) {
        match self.completions().into_iter().nth(index) {
            Some(Completion::Command(command)) if run && command.hint.is_none() => {
                self.composer.set(&format!("/{}", command.name));
                self.submit();
            }
            Some(Completion::Command(command)) => self.composer.set(&format!("/{} ", command.name)),
            Some(Completion::File(path, start)) => {
                let space = if path.ends_with('/') { "" } else { " " };
                self.composer.replace_to_caret(start, &format!("{}{space}", files::mention(&path)));
            }
            None => {}
        }
    }

    /// The session picker's keys: its search, the highlight, Enter and Esc.
    fn picker_key(&mut self, key: &Key) {
        let Some(picker) = self.t.picker.as_mut() else { return };
        if key.is("escape") || key.is("ctrl+c") {
            self.t.picker = None;
        } else if key.is("up") || key.is("ctrl+p") {
            picker.step(-1);
        } else if key.is("down") || key.is("ctrl+n") {
            picker.step(1);
        } else if key.is("ctrl+enter") {
            if let Some(session) = picker.chosen().cloned() {
                self.split_session(&session);
            }
        } else if key.is("enter") {
            if let Some(session) = picker.chosen().cloned() {
                self.reopen(session);
            }
        } else if key.is("tab") && !picker.all {
            if let Some(session) = picker.chosen().filter(|s| s.harness.is_some()).cloned() {
                self.resume(session);
            }
        } else if key.is("backspace") {
            picker.query.pop();
            picker.selected = 0;
        } else if key.is("ctrl+u") || key.is("ctrl+backspace") || key.is("alt+backspace") {
            picker.query.clear();
            picker.selected = 0;
        } else if let Some(text) = key.typed().or(key.is("space").then_some(" ")) {
            picker.query.push_str(text);
            picker.selected = 0;
        }
    }

    /// The session the picker's item `item` names: its id, or a node id ending in it.
    fn picked(&self, item: &str) -> Option<(usize, SessionEntry)> {
        let picker = self.t.picker.as_ref()?;
        picker.matches().iter().enumerate().find_map(|(row, (i, _))| {
            let session = &picker.sessions[*i];
            let id = session.id.as_str();
            (item == id || item.strip_suffix(id).is_some_and(|rest| rest.ends_with('.')))
                .then(|| (row, session.clone()))
        })
    }

    /// The model picker's menu opened, highlighting the current model, or closed.
    fn open_model_menu(&mut self, open: bool) {
        if !open {
            if self.t.next_model.is_none() {
                self.preview_agent = None;
            }
            self.t.model_menu = None;
            return;
        }
        if self.t.model_menu.is_some() {
            return;
        }
        if self.t.other_models.is_empty() && self.t.other_harness.is_some() {
            self.preview_models(false);
        }
        self.load_preferences();
        self.show_model_tab(self.t.first_model_tab(&self.info.harness));
    }

    /// Shows `tab` in the model picker, highlighting the current model there.
    fn show_model_tab(&mut self, tab: Tab) {
        self.t.model_menu = Some(ModelMenu { query: String::new(), active: 0, tab });
        let (_, current) = self.t.choices(Setting::Model);
        let rows = self.t.model_matches(&self.info.harness);
        let active = rows.iter().position(|r| !r.other && Some(r.choice.id.as_str()) == current).unwrap_or(0);
        if let Some(menu) = &mut self.t.model_menu {
            menu.active = active;
        }
    }

    /// The tab `by` places after the one shown, wrapping around.
    fn step_model_tab(&mut self, by: isize) {
        let Some(menu) = &self.t.model_menu else { return };
        let providers = self.t.model_providers(&self.info.harness);
        let mut tabs: Vec<_> =
            std::iter::once(Tab::Favourites).chain(providers.into_iter().map(Tab::Provider)).collect();
        let at = tabs.iter().position(|tab| *tab == menu.tab).unwrap_or(0) as isize;
        let next = (at + by).rem_euclid(tabs.len() as isize) as usize;
        self.show_model_tab(tabs.swap_remove(next));
    }

    /// Other sessions may have changed them since.
    fn load_preferences(&mut self) {
        let Some(dirs) = &self.info.dirs else { return };
        match Preferences::load(dirs) {
            Ok(preferences) => self.t.preferences = preferences,
            Err(e) => self.composer.refuse(format!("Could not read your model preferences: {e:#}"), "error"),
        }
    }

    /// Changes the preferences and saves them; false when that failed.
    fn prefer(&mut self, change: impl FnOnce(&mut Preferences)) -> bool {
        let Some(dirs) = &self.info.dirs else {
            change(&mut self.t.preferences);
            return true;
        };
        match Preferences::update(dirs, change) {
            Ok(preferences) => {
                self.t.preferences = preferences;
                true
            }
            Err(e) => {
                self.composer.refuse(format!("Could not save your model preferences: {e:#}"), "error");
                false
            }
        }
    }

    fn toggle_favourite(&mut self, model: Model) {
        let on = !self.t.preferences.is_favourite(&model.harness, &model.id);
        self.prefer(|p| p.set_favourite(model, on));
    }

    /// Makes the model and effort in use the default for new sessions, and
    /// their harness the one a plain `sand` starts; or clears the default.
    fn set_default_model(&mut self, on: bool) {
        let default = if on { self.t.as_default(&self.info.harness) } else { None };
        if on && default.is_none() {
            return;
        }
        if !self.prefer(|p| p.default = default) || !on {
            return;
        }
        if let Some(dirs) = &self.info.dirs
            && let Err(e) = super::settings::set_default_harness(&dirs.config_file, &self.info.harness)
        {
            let product = &self.info.product;
            let error = format!("The default model is saved, but not {product} as the default harness: {e:#}");
            self.composer.refuse(error, "error");
        }
    }

    /// The keys while the model menu is open: typing searches, the arrows
    /// move the highlight, Enter picks it and Escape closes.
    fn model_menu_key(&mut self, key: &Key) {
        let matches = self.t.model_matches(&self.info.harness);
        let count = matches.len();
        let active = self.t.model_menu.as_ref().map_or(0, |menu| menu.active).min(count.saturating_sub(1));
        if key.is("enter") || key.is("tab") {
            if let Some(row) = matches.get(active) {
                if row.other {
                    self.pick_other(&row.choice.id);
                } else {
                    self.open_model_menu(false);
                    self.pick(Setting::Model, &row.choice.id);
                }
            }
            return;
        }
        if key.is("left") || key.is("right") {
            return self.step_model_tab(if key.is("left") { -1 } else { 1 });
        }
        if key.is("ctrl+f") {
            if let Some(model) = matches.get(active).and_then(Row::model) {
                self.toggle_favourite(model);
            }
            return;
        }
        if key.is("ctrl+s") || key.is("cmd+s") {
            return self.set_default_model(true);
        }
        let Some(menu) = self.t.model_menu.as_mut() else { return };
        if key.is("escape") || key.is("ctrl+c") {
            self.open_model_menu(false);
        } else if key.is("up") && count > 0 {
            menu.active = (active + count - 1) % count;
        } else if key.is("down") && count > 0 {
            menu.active = (active + 1) % count;
        } else if key.is("backspace") {
            menu.query.pop();
            menu.active = 0;
        } else if key.is("ctrl+u") || key.is("ctrl+backspace") || key.is("alt+backspace") {
            menu.query.clear();
            menu.active = 0;
        } else if let Some(text) = key.typed().or(key.is("space").then_some(" ")) {
            menu.query.push_str(text);
            menu.active = 0;
        }
    }

    fn answer(&mut self, approval: Approval) {
        if let Some((id, option)) = self.t.answer(approval) {
            let sent = self.client().map(|c| c.permit(id, option.as_deref()));
            self.check(sent);
        }
    }

    /// Answers setup's question (`None`: abort).
    fn choose(&mut self, choice: Option<usize>) {
        let Some(question) = self.t.question.take() else { return };
        let choice = choice.filter(|i| *i < question.options.len());
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(choice);
        }
        let answer = choice.map_or_else(|| "Aborted".to_string(), |i| question.options[i].clone());
        self.t.setup.log(Line::Info(format!("{} {answer}", question.text)), Instant::now());
    }

    /// Stops the turn; a permission still waiting is answered as cancelled.
    fn cancel(&mut self) {
        let Some(session) = self.session.clone() else { return };
        self.cancel_own_asks();
        let sent = self.client().map(|c| c.cancel(&session));
        self.check(sent);
        self.pause_queue();
    }

    /// Whether an exit key was pressed twice in a row: the first press
    /// only says to press it again, and lasts `EXIT_WINDOW`.
    fn confirm_exit(&mut self, key: &str) -> bool {
        let now = Instant::now();
        match &self.t.exit_armed {
            Some((armed, pressed)) if pressed == key && now.duration_since(*armed) < EXIT_WINDOW => true,
            _ => {
                self.t.exit_armed = Some((now, key.to_string()));
                false
            }
        }
    }

    fn quit(&mut self) {
        self.by_person = self.t.turn != Turn::Exited;
        self.quit = true;
    }

    pub fn msg(&mut self, msg: Msg) {
        self.apply_msg(msg);
        // A refusal goes once what it was about changed.
        self.composer.settle_alert();
    }

    fn editor_focus(&self) -> Option<&'static str> {
        (self.t.model_menu.is_none() && self.t.settings.is_none()).then_some(EDITOR)
    }

    fn apply_msg(&mut self, msg: Msg) {
        if let Some(dialog) = &mut self.t.settings {
            if let Msg::Settings(action) = msg
                && dialog.apply(action)
            {
                self.t.settings = None;
            }
            return;
        }
        if self.t.queue_edit.is_some() && matches!(msg, Msg::Send(_)) {
            return;
        }
        // Tern runs the panel's `outside` only for presses outside the
        // composer: any other control the person uses, a chip of the bar
        // included, closes it here, so what that control opens shows. The
        // panel's own choices, and typing, leave it open.
        if self.t.access
            && !matches!(
                msg,
                Msg::AccessMenu(_) | Msg::HostAccess(_) | Msg::Pick(Setting::Mode, _) | Msg::Edit { .. } | Msg::Focus
            )
        {
            self.t.access = false;
        }
        if !matches!(
            msg,
            Msg::ModelMenu(_)
                | Msg::ModelTab(_)
                | Msg::Favourite(_)
                | Msg::DefaultModel(_)
                | Msg::OtherModel(_)
                | Msg::Pick(Setting::Effort, _)
                | Msg::Edit { .. }
        ) {
            self.open_model_menu(false);
        }
        // So does the sandbox's panel; its own buttons close it too.
        if self.t.sandbox_open && !matches!(msg, Msg::SandboxMenu(_) | Msg::Edit { .. } | Msg::Focus) {
            self.t.sandbox_open = false;
        }
        // So does the efforts' panel; a pick in it closes it too.
        if self.t.effort_menu && !matches!(msg, Msg::EffortMenu(_) | Msg::Edit { .. } | Msg::Focus) {
            self.t.effort_menu = false;
        }
        match msg {
            // Tern's own send runs what the composer would: a command, or a prompt.
            Msg::Send(text) => {
                self.composer.set(&text);
                self.submit();
            }
            Msg::Submit => self.submit(),
            Msg::Stop => self.cancel(),
            Msg::ViewAgent(name) => self.t.view_agent(name.as_deref()),
            Msg::StopAgent(id) => {
                let sent = self.client().map(|c| c.cancel(&id));
                self.check(sent);
            }
            // A notification or another click may have advanced the queue.
            Msg::Answer { serial, approval } => {
                if self.t.permission.as_ref().is_some_and(|p| p.serial == serial) {
                    self.answer(approval);
                }
            }
            Msg::AnswerTool { serial, index } => {
                if self.t.permission.as_ref().is_some_and(|p| p.serial == serial)
                    && let Some((id, option)) = self.t.answer_option(index)
                {
                    let sent = self.client().map(|c| c.permit(id, option.as_deref()));
                    self.check(sent);
                }
            }
            Msg::Toggle(key, collapsed) => {
                self.t.folds.insert(key, collapsed);
            }
            Msg::Choose(choice) => self.choose(Some(choice)),
            Msg::Pick(setting, value) => self.pick(setting, &value),
            Msg::ModelMenu(open) => self.open_model_menu(open),
            Msg::OtherModel(id) => self.pick_other(&id),
            Msg::Complete(index) => self.accept(index, true),
            Msg::Session(item) => {
                if let Some((_, session)) = self.picked(&item) {
                    self.reopen(session);
                }
            }
            Msg::HoverSession(item) => {
                if let Some((row, _)) = self.picked(&item)
                    && let Some(picker) = self.t.picker.as_mut()
                {
                    picker.selected = row;
                }
            }
            Msg::SplitChosen => {
                if let Some(session) = self.t.picker.as_ref().and_then(SessionPicker::chosen).cloned() {
                    self.split_session(&session);
                }
            }
            Msg::ResumeChosen => {
                if let Some(session) = self.t.picker.as_ref().and_then(SessionPicker::chosen).cloned() {
                    self.reopen(session);
                }
            }
            Msg::SwitchChosen => {
                if let Some(session) =
                    self.t.picker.as_ref().filter(|p| !p.all).and_then(SessionPicker::chosen).cloned()
                {
                    self.resume(session);
                }
            }
            Msg::ClosePicker => self.t.picker = None,
            Msg::Edit { from, to, text, cursor, len } => self.composer.edit(from, to, &text, cursor, len),
            Msg::Undo => self.composer.undo(),
            Msg::Queue(revision, action) => self.queue_action(revision, action),
            Msg::DismissNotes => self.t.notes.clear(),
            Msg::DismissAlert => self.composer.dismiss_alert(),
            Msg::DismissFailure if self.t.turn == Turn::Exited => self.quit(),
            Msg::DismissFailure => self.t.failure = None,
            Msg::PreviewPort(binding, split) => self.preview_port(binding, split),
            Msg::Inspect => self.inspect(false),
            Msg::ReadAgentLog => self.inspect(true),
            Msg::CloseInspector => self.t.inspector = None,
            Msg::SandboxShell => {
                self.t.inspector = None;
                self.sandbox_shell();
            }
            Msg::OfferImage => crate::update::offer_again(),
            Msg::SeenNotices(seen) => {
                for key in seen {
                    if !self.t.seen_notices.contains(&key) {
                        self.t.seen_notices.push(key);
                    }
                }
            }
            Msg::Network(id, option) => {
                if let Some(answers) = &self.approvals {
                    let _ = answers.send(Answered::Approval(id.clone(), option));
                }
                // Gone at once; the bridge says so too once sbx took the answer.
                self.t.network.retain(|a| a.id != id);
            }
            Msg::AllowHost(host) => match &self.approvals {
                Some(answers) if answers.send(Answered::Allow(host.clone())).is_ok() => {
                    if let Some(blocked) = self.t.blocked.iter_mut().find(|b| b.host == host) {
                        blocked.sent = true;
                    }
                }
                _ => self.composer.refuse(
                    format!(
                        "sand cannot change the network policy from here; allow {host} with `sbx policy allow network`"
                    ),
                    "error",
                ),
            },
            Msg::DismissHost(host) => self.t.blocked.retain(|b| b.host != host),
            Msg::HostAccess(access) => {
                let before = self.host_access();
                if before == access {
                    return;
                }
                // Kept in the sandbox's record, for its next sessions too.
                match access {
                    Some(in_pane) => crate::network::approve_all(in_pane),
                    None => crate::network::set_auto_approve(false),
                }
                self.t.auto_approve = access.is_some();
                self.t.auto_in_pane = access.unwrap_or(self.t.auto_in_pane);
                self.tell_host_access(before);
            }
            Msg::Confirm(index, all @ (ConfirmAnswer::AllowAll | ConfirmAnswer::AllowAllInPane)) => {
                if index < self.t.confirms.len() {
                    // This one, and the host actions still waiting: from now on none is asked about.
                    let in_pane = all == ConfirmAnswer::AllowAllInPane;
                    crate::network::approve_all(in_pane);
                    self.t.auto_approve = true;
                    self.t.auto_in_pane = in_pane;
                    self.t.entries.push(Entry::Notice(if in_pane { AUTO_ON_PANE } else { AUTO_ON }.to_string()));
                    // A pane to read takes "in pane" as allowed.
                    let reply = if in_pane { ConfirmAnswer::AllowInPane } else { ConfirmAnswer::Allow };
                    let answered: Vec<usize> = (0..self.t.confirms.len())
                        .filter(|&i| i == index || self.t.confirms[i].all.is_some())
                        .collect();
                    for i in answered.into_iter().rev() {
                        self.t.confirms.remove(i);
                        let _ = self.confirm_replies.remove(i).send(reply);
                    }
                }
            }
            Msg::Confirm(index, allow) => {
                if index < self.t.confirms.len() {
                    self.t.confirms.remove(index);
                    let _ = self.confirm_replies.remove(index).send(allow);
                }
            }
            Msg::ContinueLast => {
                if let Some(session) = self.t.last_session.take() {
                    self.resume(session);
                }
            }
            Msg::EditPaste(id) => self.composer.edit_paste(id),
            // By id, so a `remove` that comes twice takes out only its own image.
            Msg::RemoveImage(id) => self.composer.images.retain(|i| i.id != id),
            Msg::PreviewImage(image) => self.t.preview = Some(image),
            Msg::ClosePreview => self.t.preview = None,
            Msg::ReadPull => {
                let (Some(dir), Some(git)) = (self.workspace.clone(), &mut self.info.git) else { return };
                if matches!(git.pull, super::pull::State::Reading(_)) {
                    return;
                }
                let request = Arc::new(());
                git.pull = super::pull::State::Reading(request.clone());
                self.background(move || Command::Update(Update::Pull(request, super::pull::read(&dir))));
            }
            Msg::ShowChanges => self.show_changes(),
            Msg::CloseChanges => self.t.changes = None,
            Msg::AccessMenu(open) => self.t.access = open,
            Msg::SandboxMenu(open) => self.t.sandbox_open = open,
            Msg::EffortMenu(open) => self.t.effort_menu = open,
            Msg::ModelTab(tab) => self.show_model_tab(tab),
            Msg::Favourite(model) => self.toggle_favourite(model),
            Msg::DefaultModel(on) => self.set_default_model(on),
            Msg::ShowUsage => {
                self.t.usage = true;
                // Opening the panel and clicking Refresh both request fresh data.
                if let Some(poke) = &self.usage_poke {
                    poke();
                }
                if let Some(ask) = &self.activity_ask {
                    ask();
                }
            }
            Msg::Settings(Action::Open) => {
                self.open_model_menu(false);
                match crate::paths::Dirs::discover().and_then(|dirs| Dialog::open(dirs.config_file)) {
                    Ok(dialog) => self.t.settings = Some(dialog),
                    Err(err) => self.composer.refuse(format!("Could not open settings: {err}"), "error"),
                }
            }
            Msg::Settings(_) => {}
            Msg::CloseUsage => self.t.usage = false,
            Msg::ShowContext => {
                self.t.context_open = true;
                self.read_context();
            }
            Msg::CloseContext => self.t.context_open = false,
            Msg::Sessions => self.builtin(Builtin::Sessions),
            Msg::Focus => {}
        }
    }

    pub fn key(&mut self, key: &Key) {
        self.apply_key(key);
        // A refusal goes once what it was about changed.
        self.composer.settle_alert();
    }

    fn apply_key(&mut self, key: &Key) {
        // Any other key takes back a first press of the exit keys.
        if !is_interrupt(key) && !key.is("ctrl+d") {
            self.t.exit_armed = None;
        }
        if self.t.settings.is_some() {
            if key.is("escape") {
                self.t.settings = None;
            } else if key.is("ctrl+s") || key.is("cmd+s") {
                self.apply_msg(Msg::Settings(Action::Save));
            }
            return;
        }
        // The preview is modal: it takes the keys but those that quit.
        if self.t.preview.is_some() && !is_interrupt(key) && !key.is("ctrl+d") {
            if key.is("escape") || key.is("enter") {
                self.t.preview = None;
            }
            return;
        }
        if self.t.inspector.is_some() && !is_interrupt(key) && !key.is("ctrl+d") {
            if key.is("escape") {
                self.t.inspector = None;
            }
            return;
        }
        // So is the changes sheet.
        if self.t.changes.is_some() && !is_interrupt(key) && !key.is("ctrl+d") {
            if key.is("escape") {
                self.t.changes = None;
            }
            return;
        }
        // The permissions' panel takes only Esc: the keys still type.
        if self.t.access && key.is("escape") {
            self.t.access = false;
            return;
        }
        // So does the sandbox's panel.
        if self.t.sandbox_open && key.is("escape") {
            self.t.sandbox_open = false;
            return;
        }
        // So does the efforts' panel.
        if self.t.effort_menu && key.is("escape") {
            self.t.effort_menu = false;
            return;
        }
        // So is the usage panel.
        if self.t.usage && !is_interrupt(key) && !key.is("ctrl+d") {
            if key.is("escape") {
                self.t.usage = false;
            }
            return;
        }
        // And the context's window.
        if self.t.context_open && !is_interrupt(key) && !key.is("ctrl+d") {
            if key.is("escape") {
                self.t.context_open = false;
            }
            return;
        }
        if self.t.picker.is_some() {
            return self.picker_key(key);
        }
        if self.t.model_menu.is_some() {
            return self.model_menu_key(key);
        }
        let completions = self.completions();
        if !completions.is_empty() {
            let count = completions.len();
            if key.is("escape") {
                self.composer.dismissed = true;
                return;
            } else if key.is("up") {
                self.composer.pick = (self.composer.pick + count - 1) % count;
                return;
            } else if key.is("down") {
                self.composer.pick = (self.composer.pick + 1) % count;
                return;
            } else if key.is("tab") || key.is("enter") {
                return self.accept(self.composer.pick.min(count - 1), key.is("enter"));
            }
        }
        if self.t.queue_edit.is_some() {
            if key.is("escape") {
                return self.finish_queue_edit(false);
            }
            if key.is("enter") || key.is("ctrl+enter") || key.is("meta+enter") {
                return self.finish_queue_edit(true);
            }
        }
        if let Some(question) = &self.t.question {
            let count = question.options.len();
            if key.is("escape") {
                return self.choose(None);
            }
            if key.is("enter") && self.composer.is_empty() {
                return self.choose(Some(0));
            }
            if let Some(n) = key.typed().and_then(|t| t.parse::<usize>().ok()).filter(|n| (1..=count).contains(n)) {
                return self.choose(Some(n - 1));
            }
        }
        let working = self.t.turn == Turn::Working;
        if self.t.turn == Turn::Exited {
            if ["enter", "escape", "ctrl+c", "ctrl+d"].iter().any(|k| key.is(k)) {
                self.quit();
            }
            return;
        }
        if let Some(permission) = self.t.permission.as_mut().filter(|_| self.composer.is_empty()) {
            let count = permission.options.len();
            if count > 0 && (key.is("up") || key.is("down")) {
                let step = if key.is("up") { count - 1 } else { 1 };
                permission.selected = (permission.selected + step) % count;
                return;
            }
            if key.is("enter") {
                return match count {
                    0 => self.answer(Approval::Once),
                    _ => {
                        let index = permission.selected.min(count - 1);
                        let serial = permission.serial;
                        self.msg(Msg::AnswerTool { serial, index })
                    }
                };
            }
            if key.is("escape") {
                return self.answer(Approval::Denied);
            }
        }
        if key.is("escape") {
            if self.t.viewing.is_some() {
                self.t.view_agent(None);
            } else if working {
                self.cancel();
            }
        } else if is_interrupt(key) {
            // As Claude Code: a turn stops, a draft goes, and only then a
            // second press in a row quits.
            if working {
                self.cancel();
            } else if !self.composer.is_empty() {
                self.composer.take();
            } else if self.confirm_exit("Ctrl+C") {
                self.quit();
            }
        } else if key.is("ctrl+d") {
            if self.composer.is_empty() && !working && self.t.turn != Turn::Setup && self.confirm_exit("Ctrl+D") {
                self.quit();
            }
        } else if key.is("shift+tab") {
            self.next_mode();
        } else if key.is("ctrl+enter") || key.is("meta+enter") {
            self.force_draft();
        } else if key.is("enter") {
            self.submit();
        } else if (key.name == "paste" && key.text.as_deref().is_none_or(str::is_empty)) || key.is("ctrl+v") {
            self.paste_clipboard();
        } else {
            self.composer.key(key);
        }
    }

    /// Switches `setting` to `value`, one of the agent's choices.
    fn pick(&mut self, setting: Setting, value: &str) {
        if self.session.is_none() || self.t.turn == Turn::Starting {
            return;
        }
        if setting == Setting::Model {
            self.preview_agent = None;
            self.t.next_model = None;
        }
        self.set(setting, value);
    }

    /// Asks the agent for `value`; false when it already has it.
    fn set(&mut self, setting: Setting, value: &str) -> bool {
        let Some(session) = self.session.clone() else { return false };
        let sent = match self.t.option(setting) {
            Some(option) if option.current != value => {
                let id = option.id.clone();
                self.client().map(|c| c.set_config(&session, &id, value))
            }
            None if setting == Setting::Model && self.t.model.as_deref() != Some(value) => {
                self.asked_model = Some(value.to_string());
                self.client().map(|c| c.set_model(&session, value))
            }
            None if setting == Setting::Mode && self.t.mode.as_deref() != Some(value) => {
                self.asked_mode = Some(value.to_string());
                self.client().map(|c| c.set_mode(&session, value))
            }
            _ => return false,
        };
        self.check(sent);
        true
    }

    /// Shift+Tab: the next mode, as the mode chip would pick it.
    fn next_mode(&mut self) {
        if self.t.choices(Setting::Mode).0.len() < 2 {
            return;
        }
        if let Some(mode) = self.t.next_mode() {
            self.pick(Setting::Mode, &mode);
        }
    }
}

/// What a session last ran with: written down, or else as its transcript says.
fn last_settings(others: Option<&super::Others>, session: &History) -> Settings {
    let stored = || others?.finder.settings(session.sandbox.as_deref()?, &session.key());
    stored().unwrap_or_else(|| session.settings())
}

/// The agent's own value for `value` of `setting`, if it still offers it.
fn choice_for(t: &Transcript, setting: Setting, value: &str) -> Option<String> {
    let choices = t.choices(setting).0;
    let choice = match setting {
        Setting::Model => super::model::model_choice(choices, value),
        _ => choices.iter().find(|c| c.id == value),
    };
    choice.map(|c| c.id.clone())
}

/// Whether the agent of `info` holds `found` itself, and so can resume it.
fn is_local(found: &History, info: &Info) -> bool {
    found.kind.harness() == info.harness && found.sandbox.as_deref() == Some(&info.sandbox) && found.origin.is_none()
}

/// What the agent opening `found` does not replay, staged for it to read: the
/// older providers' parts, or all of it when it can only resume.
fn stage_before(
    found: &History,
    others: Option<&super::Others>,
    can_load: bool,
) -> Result<(Option<String>, Vec<transcript::Item>)> {
    let before = if can_load { found.prefix() } else { Some(found.clone()) };
    let (Some(others), Some(before)) = (others, before) else { return Ok((None, Vec::new())) };
    let (note, items) = transcript::stage_items(&before, &others.runtime, &others.sandbox_home)?;
    Ok((Some(note), items))
}

/// Both pickers only offer a split when `sand open` can use the original
/// workspace, and never for the session `open` here: two agents would write to
/// it. Read one host record per sandbox, off the rendering thread.
fn eligible_splits(
    sessions: &[History],
    dirs: &crate::paths::Dirs,
    open: Option<&str>,
    live: Option<&[String]>,
) -> std::collections::HashSet<String> {
    let mut records = std::collections::HashMap::new();
    sessions
        .iter()
        .filter_map(|s| {
            let name = s.sandbox.as_ref()?;
            if open == Some(s.key().as_str()) || live.is_some_and(|names| !names.contains(name)) {
                return None;
            }
            let record = records.entry(name).or_insert_with(|| crate::state::load(dirs, name).ok().flatten());
            crate::session::reopen_args(s, record.as_ref()?).ok()?;
            Some(s.key())
        })
        .collect()
}

fn saved_entry(found: &History) -> SessionEntry {
    let used = found.last_used();
    SessionEntry {
        title: found.title.clone(),
        cwd: found.cwd.clone(),
        updated: Some(transcript::iso(used.updated)),
        model: used.model.clone(),
        branch: used.branch.clone(),
        sandbox: found.sandbox.clone(),
        reopen: found.sandbox.as_ref().map(|_| found.key()),
        ..Default::default()
    }
}

/// Pass a single argument through Tern's argv interface. Never launch a
/// shell command assembled from untrusted transcript content.
fn open_split(key: &str) -> Result<(), String> {
    let pane = crate::panes::own_pane().ok_or("Opening a session beside this one requires Tern")?;
    let tern = crate::panes::host_tern().ok_or("Tern is unavailable")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_str().ok_or("Sand's path is not UTF-8")?;
    tern(&["split", &pane, "right", "--", exe, "open", key]).map(|_| ())
}

fn entry_of(found: &History) -> SessionEntry {
    SessionEntry { id: found.id.clone(), title: found.title.clone(), cwd: found.cwd.clone(), ..SessionEntry::default() }
}

/// Waits a moment for the agent to exit, then stops it.
fn finish(child: &mut Child) {
    let deadline = Instant::now() + EXIT_GRACE;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The last lines of the agent's log, for an agent that exited.
fn log_tail(path: Option<&Path>) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path?).ok()?;
    // Even a single log line can be huge. Limit both the read and the surface update.
    const MAX: u64 = 16 * 1024;
    let offset = file.metadata().ok()?.len().saturating_sub(MAX);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(LOG_TAIL)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}

#[cfg(test)]
mod tests {
    use super::super::servers::ServerState;
    use super::*;
    use crate::native::model::{Permission, PermissionOption};

    /// Whether host actions are approved is the process's, not a driver's: a test that
    /// turns it on, or checks what a switch says of it, holds this meanwhile.
    pub(super) struct HostAccess(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl HostAccess {
        pub(super) fn alone() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            Self(LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
        }
    }

    /// Off again for the next test, also when this one fails.
    impl Drop for HostAccess {
        fn drop(&mut self) {
            crate::network::set_auto_approve(false);
        }
    }

    fn idle() -> Driver {
        let (tx, _) = std::sync::mpsc::channel();
        let mut driver = Driver::new(Info::default(), tx, None);
        driver.t.turn = Turn::Idle;
        driver
    }

    fn ctrl(name: &str) -> Key {
        Key { ctrl: true, ..Key::named(name) }
    }

    /// The models the picker lists, by id.
    fn listed(d: &Driver) -> Vec<String> {
        d.t.model_matches(&d.info.harness).into_iter().map(|r| r.choice.id).collect()
    }

    #[test]
    fn permission_notifications_are_one_shot_and_never_grant_persistent_access() {
        let mut d = idle();
        let mut params = serde_json::json!({"toolCall": {"toolCallId": "t"},
        "options": [
            {"optionId":"always","kind":"allow_always"},
            {"optionId":"reject","kind":"reject_once"},
            {"optionId":"once","kind":"allow_once"}
        ]});
        let ask = |d: &mut Driver, params: &Value| {
            d.t.ask(serde_json::json!(1), params, Instant::now());
            d.t.permission.as_ref().unwrap().serial
        };
        let serial = ask(&mut d, &params);
        assert_eq!(d.t.permission.as_ref().unwrap().notification_choices(), Some((2, 1)));
        d.msg(Msg::AnswerTool { serial, index: 2 });
        assert_eq!(d.t.tool("t").unwrap().approval, Some(Approval::Once));
        let next = ask(&mut d, &params);
        d.msg(Msg::AnswerTool { serial, index: 2 });
        d.msg(Msg::Answer { serial, approval: Approval::Denied });
        d.msg(Msg::AnswerTool { serial: next, index: usize::MAX });
        assert_eq!(d.t.permission.as_ref().unwrap().serial, next);
        d.msg(Msg::AnswerTool { serial: next, index: 1 });
        assert_eq!(d.t.tool("t").unwrap().approval, Some(Approval::Denied));
        params["options"].as_array_mut().unwrap().pop();
        ask(&mut d, &params);
        assert_eq!(d.t.permission.as_ref().unwrap().notification_choices(), None);
    }

    #[test]
    fn favourites_and_the_default_model_carry_over_to_new_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::paths::Dirs {
            data: dir.path().into(),
            home: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        fs::create_dir_all(dirs.locks_dir()).unwrap();
        fs::write(&dirs.config_file, "default_harness = \"codex\"\n").unwrap();
        let (mut d, _) = with_history(dir.path());
        d.info.dirs = Some(dirs.clone());
        d.t.set_options(&configured("opus", "high")["configOptions"]);
        d.msg(Msg::ModelMenu(true));
        d.key(&ctrl("f"));
        d.key(&ctrl("s"));
        assert!(d.t.model_menu.is_some() && d.composer.alert().is_none(), "the picker stays open");
        // A plain `sand` starts the default model's harness.
        assert_eq!(fs::read_to_string(&dirs.config_file).unwrap(), "default_harness = \"claude\"\n");
        d.key(&Key::named("left"));
        assert_eq!(d.t.model_menu.as_ref().unwrap().tab, Tab::Favourites);
        assert_eq!(listed(&d), ["opus"]);

        // Another run: the agent starts on its own default, then goes to the person's.
        let new = |d: &mut Driver| {
            let mut result = configured("sonnet", "medium");
            result["sessionId"] = "N".into();
            d.response(Call::NewSession, Ok(result), Instant::now());
        };
        let (mut d, sent) = with_history(dir.path());
        d.info.dirs = Some(dirs);
        new(&mut d);
        d.response(Call::SetConfig, Ok(configured("opus", "medium")), Instant::now());
        d.response(Call::SetConfig, Ok(configured("opus", "high")), Instant::now());
        assert_eq!((in_use(&d), d.t.turn), ((Some("opus"), Some("high")), Turn::Idle));
        assert_eq!(sent.methods().iter().filter(|m| *m == "session/set_config_option").count(), 2);
        d.msg(Msg::ModelMenu(true));
        assert_eq!(d.t.model_menu.as_ref().unwrap().tab, Tab::Favourites, "it opens on the favourites");
        // Cleared, the agent's own default stands.
        d.msg(Msg::DefaultModel(false));
        d.msg(Msg::ModelMenu(false));
        new(&mut d);
        assert_eq!((in_use(&d), d.t.turn), ((Some("sonnet"), Some("medium")), Turn::Idle));
    }

    #[test]
    fn the_model_menu_searches_from_the_keys_and_leaves_the_draft_alone() {
        let mut d = idle();
        d.t.set_options(&serde_json::json!([
            {"id": "model", "category": "model", "currentValue": "opus",
             "options": [{"value": "sonnet", "name": "Sonnet 5.5"}, {"value": "opus", "name": "Opus 5.5"},
                         {"value": "haiku", "name": "Haiku 5.5"}]}]));
        // Opening highlights the current model.
        d.msg(Msg::ModelMenu(true));
        assert_eq!(d.t.model_menu.as_ref().map(|m| m.active), Some(1));
        for ch in ["H", "a"] {
            d.key(&Key { text: Some(ch.into()), ..Key::named(ch.to_lowercase()) });
        }
        assert_eq!(d.t.model_menu.as_ref().map(|m| m.query.as_str()), Some("Ha"));
        assert_eq!(listed(&d), ["haiku"]);
        assert!(d.composer.is_empty());
        d.key(&Key::named("backspace"));
        d.key(&Key::named("backspace"));
        assert_eq!(listed(&d).len(), 3);
        // Words match anywhere, in any order.
        for ch in ["5", " ", "s", "o"] {
            d.key(&Key { text: Some(ch.into()), ..Key::named(if ch == " " { "space" } else { ch }) });
        }
        assert_eq!(listed(&d), ["sonnet"]);
        d.key(&Key::named("escape"));
        assert!(d.t.model_menu.is_none());
        // Enter picks and closes; the keys are the composer's again.
        d.msg(Msg::ModelMenu(true));
        d.key(&Key::named("enter"));
        assert!(d.t.model_menu.is_none());
        d.key(&Key { text: Some("x".into()), ..Key::named("x") });
        assert!(d.t.model_menu.is_none());
    }

    #[test]
    fn mentions_complete_from_the_workspace_and_go_as_links() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "").unwrap();
        let mut d = idle();
        d.workspace = Some(dir.path().to_path_buf());
        d.files_listed = Some(Instant::now());
        d.t.files = files::list(dir.path());
        for ch in ["f", "i", "x", " ", "@", "s"] {
            d.key(&Key { text: Some(ch.into()), ..Key::named(ch) });
        }
        assert!(matches!(&d.completions()[..], [Completion::File(dir, 4), _] if dir == "src/"));
        d.key(&Key::named("enter"));
        assert_eq!(d.composer.draft, "fix @src/", "a directory stays open");
        d.key(&Key::named("tab"));
        assert_eq!(d.composer.draft, "fix @src/main.rs ");
        assert!(d.completions().is_empty());
        let links = d.links(&d.composer.draft);
        assert_eq!((links[0].range.clone(), links[0].path.as_str()), (4..16, "src/main.rs"));
        d.key(&Key { text: Some("@".into()), ..Key::named("@") });
        d.key(&Key::named("escape"));
        assert!(d.completions().is_empty(), "Esc puts them away");
    }

    #[test]
    fn mentions_reach_above_the_workspace_into_what_the_sandbox_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let (root, lib) = (dir.path().join("w"), dir.path().join("lib"));
        fs::create_dir_all(lib.join("src")).unwrap();
        fs::write(lib.join("a.rs"), "").unwrap();
        fs::create_dir_all(&root).unwrap();
        let mut d = idle();
        d.workspace = Some(root.clone());
        d.files_listed = Some(Instant::now());
        for ch in ["@", ".", "."] {
            d.key(&Key { text: Some(ch.into()), ..Key::named(ch) });
        }
        assert_eq!(d.completions(), [Completion::File("../".into(), 0)]);
        d.key(&Key::named("tab"));
        assert_eq!(d.composer.draft, "@../");
        assert!(d.completions().is_empty(), "until the sandbox lists it");
        // What the sandbox lists, as `files::list_above` leaves it: the mounts alone.
        let above = |listed: &[&str]| listed.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        d.command(Command::Above("../".into(), above(&["../lib/", "../w/"]), vec![root.clone(), lib.clone()]));
        assert_eq!(d.completions()[0], Completion::File("../w/".into(), 0));
        d.key(&Key { text: Some("l".into()), ..Key::named("l") });
        d.key(&Key::named("tab"));
        assert_eq!(d.composer.draft, "@../lib/", "a directory above stays open too");
        assert!(d.completions().is_empty(), "until it is listed");
        d.command(Command::Above("../lib/".into(), above(&["../lib/a.rs", "../lib/src/"]), vec![root, lib]));
        d.key(&Key::named("tab"));
        assert_eq!(d.composer.draft, "@../lib/a.rs ");
        assert_eq!(d.links(&d.composer.draft)[0].path, "../lib/a.rs", "a mounted file goes as a link");
        d.mounts.pop();
        assert!(d.links(&d.composer.draft).is_empty(), "once unmounted, the sandbox has no such file");
    }

    #[test]
    fn ctrl_c_quits_only_when_pressed_twice_in_a_row() {
        let mut d = idle();
        d.key(&ctrl("c"));
        assert!(!d.quit, "the first press only arms");
        assert_eq!(d.t.exit_armed.as_ref().map(|(_, k)| k.as_str()), Some("Ctrl+C"));
        d.key(&ctrl("c"));
        assert!(d.quit && d.by_person);

        // Another key in between takes the first press back.
        let mut d = idle();
        d.key(&ctrl("c"));
        d.key(&Key { text: Some("x".into()), ..Key::named("x") });
        d.composer.take();
        d.key(&ctrl("c"));
        assert!(!d.quit);

        // A first press past the window starts over.
        let mut d = idle();
        d.t.exit_armed = Some((Instant::now() - EXIT_WINDOW, "Ctrl+C".into()));
        d.key(&ctrl("c"));
        assert!(!d.quit);

        // Ctrl+C and Ctrl+D do not count for each other.
        let mut d = idle();
        d.key(&ctrl("c"));
        d.key(&ctrl("d"));
        assert!(!d.quit);
        d.key(&ctrl("d"));
        assert!(d.quit);
    }

    #[test]
    fn ctrl_c_clears_a_draft_before_it_arms() {
        let mut d = idle();
        d.composer.insert("half a thought");
        d.key(&ctrl("c"));
        assert!(d.composer.is_empty() && d.t.exit_armed.is_none() && !d.quit);
        d.key(&Key { meta: true, ..Key::named("c") });
        d.key(&Key { meta: true, ..Key::named("c") });
        assert!(d.quit, "⌘C counts as Ctrl+C when it reaches sand");
    }

    fn working() -> Driver {
        let mut d = idle();
        d.session = Some("S".into());
        d.t.turn = Turn::Idle;
        d
    }

    #[test]
    fn pull_requests_survive_git_probes_but_never_a_new_commit_or_checkout() {
        use super::super::pull::State;
        let mut d = working();
        let request = Arc::new(());
        let mut git = git::Git { branch: "main".into(), head: "old".into(), ..Default::default() };
        d.update(Update::Git(Some(git.clone())));
        d.info.git.as_mut().unwrap().pull = State::Reading(request.clone());
        d.update(Update::Git(Some(git.clone())));
        assert!(matches!(d.info.git.as_ref().unwrap().pull, State::Reading(_)));
        git.head = "new".into();
        d.update(Update::Git(Some(git.clone())));
        assert_eq!(d.info.git.as_ref().unwrap().pull, State::Idle);
        d.info.git.as_mut().unwrap().pull = State::Reading(Arc::new(()));
        d.update(Update::Pull(request, Err("stale")));
        assert!(matches!(d.info.git.as_ref().unwrap().pull, State::Reading(_)));
        git.branch = "other".into();
        d.update(Update::Git(Some(git)));
        assert_eq!(d.info.git.as_ref().unwrap().pull, State::Idle);
    }

    fn type_and_send(d: &mut Driver, text: &str) {
        d.composer.set(text);
        d.key(&Key::named("enter"));
    }

    fn end_turn(d: &mut Driver, stop: &str) {
        d.response(Call::Prompt, Ok(serde_json::json!({"stopReason": stop})), Instant::now());
    }

    #[test]
    fn a_long_paste_goes_whole_and_a_kept_draft_keeps_its_placeholder() {
        let mut d = working();
        let paste = Key { text: Some("one\ntwo\nthree\nfour".into()), ..Key::named("paste") };
        d.key(&Key { text: Some("x".into()), ..Key::named("x") });
        d.key(&paste);
        assert_eq!(d.composer.draft, "x[Pasted text #1 +3 lines]");
        d.key(&Key::named("enter"));
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "xone\ntwo\nthree\nfour"));

        // With the queue full, the draft stays, placeholder and all; it is queued whole later.
        for i in 0..QUEUE {
            type_and_send(&mut d, &format!("q{i}"));
        }
        d.key(&paste);
        d.key(&Key::named("enter"));
        assert_eq!(d.composer.draft, "[Pasted text #2 +3 lines]");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Remove(0)));
        d.msg(Msg::Send(d.composer.draft.clone()));
        assert_eq!(d.t.queue.last().map(|p| p.text.as_str()), Some("one\ntwo\nthree\nfour"));
    }

    #[test]
    fn saving_queued_pastes_expands_them_from_the_editing_composer() {
        for mouse in [false, true] {
            let mut d = working();
            type_and_send(&mut d, "start");
            type_and_send(&mut d, "queued");
            d.composer.paste("draft\nb\nc\nd");
            d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
            d.composer.paste("edited\nb\nc\nd");
            if mouse {
                d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Save));
            } else {
                d.key(&Key::named("enter"));
            }
            assert_eq!(d.t.queue[0].text, "queuededited\nb\nc\nd");
            assert_eq!(d.composer.expand(&d.composer.draft), "draft\nb\nc\nd");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_paste_still_open_in_a_split_holds_the_message_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tern");
        fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let sends: [fn(&mut Driver); 4] = [
            |d| d.key(&Key::named("enter")),
            |d| d.key(&Key { ctrl: true, ..Key::named("enter") }),
            |d| d.msg(Msg::Submit),
            |d| d.msg(Msg::Send(d.composer.draft.clone())),
        ];
        for send in sends {
            let mut d = working();
            d.composer.paste("one\ntwo\nthree\nfour");
            d.composer.edit_paste_with(1, bin.as_os_str());
            let draft = d.composer.draft.clone();
            send(&mut d);
            assert_eq!((d.t.turn, &d.composer.draft), (Turn::Idle, &draft));
            assert!(d.composer.alert().unwrap().text.contains("still open"));
            send(&mut d);
            assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "one\ntwo\nthree\nfour"));
        }
        // Saving an edited follow-up asks too.
        let mut d = working();
        type_and_send(&mut d, "start");
        type_and_send(&mut d, "queued");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        d.composer.paste("one\ntwo\nthree\nfour");
        d.composer.edit_paste_with(1, bin.as_os_str());
        d.key(&Key::named("enter"));
        assert!(d.t.queue_edit.is_some());
        d.key(&Key::named("enter"));
        assert_eq!(d.t.queue, [Prompt::text("queuedone\ntwo\nthree\nfour")]);
    }

    #[test]
    fn stale_queue_buttons_do_not_act_on_the_next_message() {
        let mut d = working();
        for message in ["start", "first", "second", "third"] {
            type_and_send(&mut d, message);
        }
        let revision = d.t.queue_revision;
        end_turn(&mut d, "end_turn");
        for action in [QueueAction::Edit(0), QueueAction::Move(0, 1), QueueAction::Force(0), QueueAction::Remove(0)] {
            d.msg(Msg::Queue(revision, action));
        }
        assert_eq!(d.t.queue, [Prompt::text("second"), Prompt::text("third")]);
        assert!(d.t.queue_edit.is_none() && d.forced.is_none());
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        let old_save = Msg::Queue(d.t.queue_revision, QueueAction::Save);
        d.key(&Key::named("escape"));
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(1)));
        d.msg(old_save);
        assert!(d.t.queue_edit.is_some());
        assert_eq!(d.composer.draft, "third");
    }

    #[test]
    fn a_delayed_clipboard_read_cannot_cross_between_draft_and_queue() {
        let delayed = |d: &Driver| {
            Command::Scoped(
                Arc::downgrade(&d.clipboard_target),
                Box::new(Command::Pasted(Ok(Clip::Image(vec![3], "image/png")))),
            )
        };
        let mut d = working();
        type_and_send(&mut d, "start");
        type_and_send(&mut d, "queued");
        let from_draft = delayed(&d);
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        d.command(from_draft);
        assert!(d.composer.images.is_empty());
        let from_edit = delayed(&d);
        d.key(&Key::named("escape"));
        d.command(from_edit);
        assert!(d.composer.images.is_empty());
        d.command(delayed(&d));
        assert_eq!(d.composer.images.len(), 1);
    }

    #[test]
    fn queue_edits_keep_the_draft_and_hold_delivery_until_save() {
        let mut d = working();
        d.can_image = true;
        type_and_send(&mut d, "start");
        type_and_send(&mut d, "later");
        d.command(Command::Pasted(Ok(Clip::Image(vec![1], "image/png"))));
        type_and_send(&mut d, "check");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Move(1, -1)));
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Move(0, -1)));
        assert_eq!(d.t.queue[0].text, "check");
        d.composer.paste("one\ntwo\nthree\nfour");
        d.command(Command::Pasted(Ok(Clip::Image(vec![2], "image/png"))));
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        assert_eq!(d.composer.images[0].id, 1);
        d.composer.insert(" again");
        end_turn(&mut d, "end_turn");
        assert_eq!(d.t.turn, Turn::Idle);
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Discard));
        d.msg(Msg::Send("accidental".into()));
        d.key(&Key::named("enter"));
        assert!(
            matches!(d.t.entries.last(), Some(Entry::User(text, images)) if text == "check again" && images[0].id == 1)
        );
        assert_eq!(d.t.queue, [Prompt::text("later")]);
        assert_eq!(d.composer.images[0].id, 2);
        assert_eq!(d.composer.expand(&d.composer.draft), "one\ntwo\nthree\nfour");
    }

    #[test]
    fn a_queued_message_cannot_become_one_of_sands_commands() {
        let mut d = working();
        type_and_send(&mut d, "start");
        type_and_send(&mut d, "queued");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        d.composer.set("/ne");
        assert!(d.completions().is_empty(), "sand's commands are not offered");
        for command in ["/new", "/clear", "/mount ~/x"] {
            d.composer.set(command);
            d.key(&Key::named("enter"));
            assert!(d.t.queue_edit.is_some() && d.composer.alert().is_some(), "{command}");
            assert_eq!(d.t.queue, [Prompt::text("queued")]);
        }
        // The agent's own commands go as prompts, queued or not.
        d.composer.set("/review");
        d.key(&Key::named("enter"));
        assert_eq!(d.t.queue, [Prompt::text("/review")]);
    }

    #[test]
    fn cancelling_a_queue_edit_keeps_the_message_and_the_pause() {
        let mut d = working();
        type_and_send(&mut d, "start");
        type_and_send(&mut d, "queued");
        d.composer.set("draft");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        d.composer.take();
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Save));
        assert!(d.composer.alert().is_some());
        end_turn(&mut d, "cancelled");
        d.key(&Key::named("escape"));
        assert_eq!(d.composer.draft, "draft");
        assert_eq!(d.t.queue, [Prompt::text("queued")]);
        assert!(d.t.queue_paused);
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Edit(0)));
        d.composer.insert(" edited");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Save));
        assert_eq!(d.t.queue, [Prompt::text("queued edited")]);
        assert!(d.t.queue_paused);
    }

    #[test]
    fn follow_ups_queue_while_the_agent_works_and_go_in_order() {
        let mut d = working();
        type_and_send(&mut d, "first");
        assert_eq!(d.t.turn, Turn::Working);
        type_and_send(&mut d, "second");
        type_and_send(&mut d, "third");
        assert_eq!(d.t.queue, [Prompt::text("second"), Prompt::text("third")]);
        assert!(d.composer.is_empty());
        end_turn(&mut d, "end_turn");
        assert_eq!((d.t.queue.as_slice(), d.t.turn), (&[Prompt::text("third")][..], Turn::Working));
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "second"));

        // A stop holds the rest until the person says.
        d.msg(Msg::Stop);
        end_turn(&mut d, "cancelled");
        assert!(d.t.queue_paused && d.t.turn == Turn::Idle && d.t.queue.len() == 1);
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Continue));
        assert!(d.t.queue.is_empty() && d.t.turn == Turn::Working);

        // At most eight wait; the ninth stays in the composer.
        for i in 0..8 {
            type_and_send(&mut d, &format!("q{i}"));
        }
        type_and_send(&mut d, "one too many");
        assert_eq!((d.t.queue.len(), d.composer.draft.as_str()), (QUEUE, "one too many"));
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Remove(0)));
        assert_eq!(d.t.queue[0].text, "q1");
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Discard));
        assert!(d.t.queue.is_empty());
    }

    #[test]
    fn a_hidden_pane_hears_what_happened_and_a_gone_surface_ends_it() {
        let mut d = working();
        d.info.product = "Claude Code".into();
        type_and_send(&mut d, "go");
        assert!(d.event(&Event::Visible(serde_json::from_value(serde_json::json!({"visible": false})).unwrap()), "s1"));
        end_turn(&mut d, "end_turn");
        assert_eq!(d.t.notes.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), ["Claude Code finished"]);
        d.event(&Event::Visible(serde_json::from_value(serde_json::json!({"visible": true})).unwrap()), "s1");
        type_and_send(&mut d, "next");
        assert!(d.t.notes.is_empty(), "the next message clears the notes");
        end_turn(&mut d, "end_turn");
        assert!(d.t.notes.is_empty(), "a shown pane needs no notes");

        let error = serde_json::from_value(serde_json::json!({"msg": "unknown id x"})).unwrap();
        d.event(&Event::Error(error), "s1");
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(text)) if text == "Tern: unknown id x"));
        let gone = serde_json::from_value(serde_json::json!({"ids": ["s1"]})).unwrap();
        d.event(&Event::Gone(gone), "s1");
        assert!(d.quit && d.by_person);
    }

    #[test]
    fn the_persons_questions_and_network_approvals_are_answered_in_the_pane() {
        let mut d = working();
        d.t.hidden = true;
        let (reply, answer) = std::sync::mpsc::channel();
        d.command(Command::Confirm {
            ask: "Sandbox 'x' asks to mount a directory:\n\n/src/lib\n\nMount it?".into(),
            reply,
        });
        assert_eq!(d.t.confirms.len(), 1);
        assert_eq!(d.t.notes[0].text, "Sandbox 'x' asks to mount a directory:");
        d.msg(Msg::Confirm(0, ConfirmAnswer::Allow));
        assert_eq!(answer.recv().unwrap(), ConfirmAnswer::Allow);
        assert!(d.t.confirms.is_empty());

        let (answers, answered) = std::sync::mpsc::channel();
        d.command(Command::Approvals(answers));
        let approval = crate::network::Approval {
            id: "a1".into(),
            host: "api.github.com".into(),
            options: vec![crate::network::Choice { id: "once".into(), label: "Allow once".into() }],
        };
        // This session's agent is at work: it may be the one blocked.
        d.t.turn = Turn::Working;
        d.command(Command::Update(Update::Pending(vec![approval.clone()])));
        d.command(Command::Update(Update::Pending(vec![approval])));
        let asked: Vec<&str> = d.t.notes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(asked.iter().filter(|n| n.contains("api.github.com")).count(), 1, "noted once");
        d.msg(Msg::Network("a1".into(), "once".into()));
        assert_eq!(answered.recv().unwrap(), Answered::Approval("a1".into(), "once".into()));
        assert!(d.t.network.is_empty());
    }

    #[test]
    fn an_idle_session_lists_the_sandboxs_approvals_without_a_notification() {
        let mut d = idle();
        d.t.hidden = true;
        let approval = crate::network::Approval { id: "a1".into(), host: "pypi.org".into(), options: vec![] };
        d.command(Command::Update(Update::Pending(vec![approval])));
        assert_eq!(d.t.network.len(), 1, "listed, to answer here if the person wants");
        assert!(d.t.notes.is_empty(), "another session's agent is the one blocked");
    }

    #[test]
    fn opening_the_bell_marks_its_notifications_seen_once() {
        let mut d = idle();
        d.msg(Msg::SeenNotices(vec!["image-ready".into()]));
        d.msg(Msg::SeenNotices(vec!["image-ready".into()]));
        assert_eq!(d.t.seen_notices, ["image-ready"]);
    }

    #[test]
    fn allow_all_approves_waiting_host_actions_and_the_toggle_flips_it() {
        let _alone = HostAccess::alone();
        let mut d = idle();
        assert!(!d.t.auto_approve, "off at first");
        // The permissions' menu is there from the start: it turns approving on, and off again.
        d.msg(Msg::HostAccess(Some(false)));
        assert!(d.t.auto_approve && !d.t.auto_in_pane && crate::network::auto_approve());
        d.msg(Msg::HostAccess(None));
        assert!(!d.t.auto_approve && !crate::network::auto_approve());
        let notices = d.t.entries.len();
        d.msg(Msg::HostAccess(None));
        assert_eq!(d.t.entries.len(), notices, "picking what it is says nothing");
        let mut replies = Vec::new();
        for ask in [
            "Sandbox 'x' asks to mount a directory:\n\n/src/lib\n\nMount it?",
            "Sandbox 'x' asks to run a command on this computer:\n\n$ docker ps\n\nRun it?",
            "Sandbox 'x' asks to read a Tern pane:\n\n\u{201c}logs\u{201d}\n\nLet it read the pane?",
        ] {
            let (reply, answer) = std::sync::mpsc::channel();
            d.command(Command::Confirm { ask: ask.into(), reply });
            replies.push(answer);
        }
        assert_eq!(d.t.confirms[0].all, None, "a mount has no Allow all");
        assert!(d.t.confirms[1].all.is_some() && d.t.confirms[2].all.is_some());
        d.msg(Msg::Confirm(1, ConfirmAnswer::AllowAll));
        assert_eq!(replies[1].try_recv().unwrap(), ConfirmAnswer::Allow);
        assert_eq!(replies[2].try_recv().unwrap(), ConfirmAnswer::Allow, "the waiting host action too");
        assert!(replies[0].try_recv().is_err(), "the mount still asks");
        assert_eq!(d.t.confirms.len(), 1);
        assert!(d.t.auto_approve);
        assert!(crate::network::auto_approve());
        d.msg(Msg::HostAccess(None));
        assert!(!d.t.auto_approve, "the menu turns it off");
        assert!(!crate::network::auto_approve());

        // Allow all in pane: commands, and the reads waiting, answered "in pane".
        let mut replies = Vec::new();
        for ask in [
            "Sandbox 'x' asks to run a command on this computer:\n\n$ docker logs\n\nRun it?",
            "Sandbox 'x' asks to read a Tern pane:\n\n\u{201c}logs\u{201d}\n\nLet it read the pane?",
        ] {
            let (reply, answer) = std::sync::mpsc::channel();
            d.command(Command::Confirm { ask: ask.into(), reply });
            replies.push(answer);
        }
        d.msg(Msg::Confirm(1, ConfirmAnswer::AllowAllInPane));
        assert_eq!(replies[0].try_recv().unwrap(), ConfirmAnswer::AllowInPane);
        assert_eq!(replies[1].try_recv().unwrap(), ConfirmAnswer::AllowInPane, "the waiting host action too");
        assert!(d.t.auto_approve && d.t.auto_in_pane);
        assert!(crate::network::auto_approve() && crate::network::auto_in_pane());
        d.msg(Msg::HostAccess(None));
        d.msg(Msg::HostAccess(Some(false)));
        assert!(crate::network::auto_approve() && !crate::network::auto_in_pane(), "in the background, as picked");
        d.msg(Msg::HostAccess(Some(true)));
        assert!(d.t.auto_in_pane && crate::network::auto_in_pane());
    }

    #[test]
    fn hosts_a_tool_saw_blocked_are_allowed_in_the_pane_and_the_agent_told() {
        let mut d = idle();
        d.session = Some("S".into());
        let (answers, answered) = std::sync::mpsc::channel();
        d.command(Command::Approvals(answers));
        let output = |id: &str, text: &str| {
            serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]})
        };
        let blocked = "HTTP 403\nBlocked by network policy: domain pypi.org\n  detail: no matching allow rule";
        d.t.apply(&output("t1", blocked), Instant::now());
        d.t.apply(&output("t1", blocked), Instant::now());
        d.t.apply(
            &output("t2", "Blocked by local rule for evil.test\nBlocked by local rule for named.test"),
            Instant::now(),
        );
        d.send_checks();
        let checks = ["pypi.org", "evil.test", "named.test"].map(String::from).to_vec();
        assert_eq!(answered.recv().unwrap(), Answered::Check(checks.clone()), "each host checked once");
        assert!(d.t.blocked.is_empty(), "nothing is offered before sbx says it blocked it");
        // named.test was only named in the output: sbx never blocked it.
        let done = Outcome { ok: true, allowed: false, message: "checked".into(), text: None };
        d.command(Command::Told(
            Asked::Blocked { asked: checks, blocked: vec!["pypi.org".into(), "evil.test".into()] },
            done,
        ));
        let hosts: Vec<(&str, bool)> = d.t.blocked.iter().map(|b| (b.host.as_str(), b.ruled)).collect();
        assert_eq!(hosts, [("pypi.org", false), ("evil.test", true)]);
        assert!(!d.t.entries.iter().any(|e| matches!(e, Entry::Notice(_))), "a check says nothing in the chat");
        d.t.resuming = Some("old".into());
        d.t.apply(&output("t0", "Blocked by network policy: domain old.test"), Instant::now());
        d.send_checks();
        assert!(answered.try_recv().is_err(), "a resumed session's replay checks nothing");
        d.t.resuming = None;

        d.msg(Msg::DismissHost("evil.test".into()));
        d.msg(Msg::AllowHost("pypi.org".into()));
        assert_eq!(answered.recv().unwrap(), Answered::Allow("pypi.org".into()));
        assert!(d.t.blocked[0].sent);
        let allowed =
            Outcome { ok: true, allowed: true, message: "pypi.org: allowed for this sandbox".into(), text: None };
        d.command(Command::Told(Asked::Host("pypi.org".into()), allowed));
        assert!(d.t.blocked.is_empty());
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(t)) if t.contains("allowed for this sandbox")));
        assert!(d.agent_notes[0].contains("allowed pypi.org"), "the agent hears with the next message");
        let failed = Outcome { ok: false, allowed: false, message: "evil.test: sbx refused: no".into(), text: None };
        d.command(Command::Told(Asked::Host("evil.test".into()), failed));
        assert_eq!(d.t.failure.as_ref().unwrap().message, "evil.test: sbx refused: no");
        d.msg(Msg::DismissFailure);
        assert!(d.t.failure.is_none());
        assert_eq!(d.agent_notes.len(), 1, "a host that stays blocked needs no word to the agent");

        let mounted =
            Outcome { ok: true, allowed: true, message: "mounted /h/notes (ro) at /h/notes".into(), text: None };
        d.command(Command::Told(Asked::Mount("~/notes".into()), mounted));
        let declined =
            Outcome { ok: true, allowed: false, message: "mounting /h/x: declined on the host".into(), text: None };
        d.command(Command::Told(Asked::Mount("~/x".into()), declined));
        assert!(d.agent_notes[1].contains("sand mounted /h/notes (ro)"));

        d.composer.set("/mount ~/notes:ro");
        d.key(&Key::named("enter"));
        assert_eq!(answered.recv().unwrap(), Answered::Mount("~/notes:ro".into()));
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(t)) if t == "Mounting ~/notes:ro…"));
        d.composer.set("/mount");
        d.key(&Key::named("enter"));
        assert!(d.composer.alert().is_some_and(|a| a.text.starts_with("Say which directory")), "said in the composer");
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(_))), "not in the chat");
        assert_eq!(d.agent_notes[2], "[sand] The directory ~/x was not mounted: mounting /h/x: declined on the host.");
    }

    #[test]
    fn a_pasted_image_goes_with_the_next_message() {
        let mut d = working();
        d.can_image = true;
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x02\x80\0\0\x01\xe0".to_vec();
        d.command(Command::Pasted(Ok(Clip::Image(png, "image/png"))));
        assert_eq!(d.composer.images.len(), 1);
        assert_eq!((d.composer.images[0].name.as_str(), d.composer.images[0].dims), ("Image 1", Some((640, 480))));
        d.command(Command::Pasted(Err("the clipboard is empty".into())));
        assert!(d.composer.alert().is_some_and(|a| a.text.contains("empty") && a.tone == "warning"));
        // Text on the clipboard pastes as text, beside the image.
        d.command(Command::Pasted(Ok(Clip::Text("hi\r\n".into()))));
        assert_eq!((d.composer.draft.as_str(), d.composer.images.len()), ("hi\n", 1));
        d.composer.set("");
        // An image alone sends.
        d.key(&Key::named("enter"));
        assert!(d.composer.images.is_empty());
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, images)) if text.is_empty() && images.len() == 1));

        // An agent that takes no images keeps them in the composer.
        let mut d = working();
        d.command(Command::Pasted(Ok(Clip::Image(b"\xff\xd8\xff\xe0".to_vec(), "image/jpeg"))));
        d.composer.insert("look");
        d.key(&Key::named("enter"));
        assert_eq!((d.composer.images.len(), d.composer.draft.as_str()), (1, "look"));
        let id = d.composer.images[0].id;
        d.msg(Msg::RemoveImage(id));
        assert!(d.composer.images.is_empty());

        // Removing one of two takes only that one, even sent twice, and a
        // new paste takes the lowest free number.
        let mut d = working();
        for _ in 0..2 {
            d.command(Command::Pasted(Ok(Clip::Image(b"png!".to_vec(), "image/png"))));
        }
        let first = d.composer.images[0].id;
        d.msg(Msg::RemoveImage(first));
        d.msg(Msg::RemoveImage(first));
        let names = |d: &Driver| d.composer.images.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&d), ["Image 2"]);
        d.command(Command::Pasted(Ok(Clip::Image(b"png!".to_vec(), "image/png"))));
        assert_eq!(names(&d), ["Image 2", "Image 1"]);
        assert_ne!(d.composer.images[1].id, first, "a new id, so Tern keeps nothing of the removed chip's");

        // A preview opens over the session, takes the keys, and Esc closes it.
        let mut d = working();
        d.command(Command::Pasted(Ok(Clip::Image(b"png!".to_vec(), "image/png"))));
        let preview = Msg::PreviewImage(super::super::images::Preview {
            name: d.composer.images[0].name.clone(),
            blob: "test".into(),
            dims: None,
        });
        d.msg(preview.clone());
        assert!(d.t.preview.is_some());
        d.composer.insert("look");
        d.key(&Key::named("enter"));
        assert_eq!((d.t.preview.is_none(), d.composer.draft.as_str()), (true, "look"), "Enter closes, not sends");
        d.msg(preview);
        d.key(&Key::named("escape"));
        assert!(d.t.preview.is_none());
    }

    #[test]
    fn the_permissions_panel_closes_on_esc_and_leaves_the_typing_alone() {
        let mut d = working();
        d.msg(Msg::AccessMenu(true));
        d.key(&Key { text: Some("x".into()), ..Key::named("x") });
        assert_eq!((d.t.access, d.composer.draft.as_str()), (true, "x"), "the keys still type");
        d.msg(Msg::HostAccess(Some(true)));
        assert!(d.t.access && d.t.auto_approve, "open while both are set");
        d.key(&Key::named("escape"));
        assert!(!d.t.access);
        d.msg(Msg::HostAccess(None));
    }

    #[test]
    fn the_efforts_panel_closes_on_a_pick_esc_or_another_control() {
        let mut d = working();
        d.msg(Msg::EffortMenu(true));
        d.msg(Msg::Pick(Setting::Effort, "high".into()));
        assert!(!d.t.effort_menu, "a pick closes it");
        d.msg(Msg::EffortMenu(true));
        d.key(&Key::named("escape"));
        assert!(!d.t.effort_menu);
        d.msg(Msg::EffortMenu(true));
        d.msg(Msg::AccessMenu(true));
        assert!(!d.t.effort_menu && d.t.access, "one panel at a time");
        d.msg(Msg::EffortMenu(true));
        assert!(d.t.effort_menu && !d.t.access);
    }

    #[test]
    fn the_sandbox_panel_closes_on_esc_its_buttons_or_another_control() {
        let mut d = working();
        d.msg(Msg::SandboxMenu(true));
        d.key(&Key { text: Some("x".into()), ..Key::named("x") });
        assert_eq!((d.t.sandbox_open, d.composer.draft.as_str()), (true, "x"), "the keys still type");
        d.key(&Key::named("escape"));
        assert!(!d.t.sandbox_open);
        for other in [Msg::Inspect, Msg::SandboxShell, Msg::AccessMenu(true), Msg::EffortMenu(true)] {
            d.msg(Msg::SandboxMenu(true));
            assert!(d.t.sandbox_open && !d.t.access && !d.t.effort_menu, "one panel at a time");
            d.msg(other);
            assert!(!d.t.sandbox_open);
        }
    }

    #[test]
    fn another_control_of_the_composer_closes_the_permissions_panel() {
        let mut d = working();
        d.msg(Msg::AccessMenu(true));
        d.msg(Msg::Pick(Setting::Mode, "default".into()));
        assert!(d.t.access, "its own choices keep it open");
        // A chip of the bar: Tern sends no `outside` for it, but what it opens shows.
        d.msg(Msg::ShowUsage);
        assert!(!d.t.access && d.t.usage);
        d.msg(Msg::CloseUsage);
        d.msg(Msg::AccessMenu(true));
        d.msg(Msg::ModelMenu(true));
        assert!(!d.t.access);
        // A menu of the bar opening says so with its toggle.
        d.msg(Msg::AccessMenu(true));
        d.msg(Msg::AccessMenu(false));
        assert!(!d.t.access);
    }

    #[test]
    fn opening_the_usage_panel_asks_for_the_activity_which_it_then_shows() {
        let mut d = working();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        d.activity_ask = Some(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let poked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&poked);
        d.usage_poke = Some(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        d.msg(Msg::ShowUsage);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert_eq!(d.t.activity_updated_at, None);
        let activity = crate::activity::Activity { today: 7, ..Default::default() };
        d.update(Update::Activity(activity.clone()));
        let updated = d.t.activity_updated_at.unwrap();
        d.msg(Msg::ShowUsage); // Refresh while the panel is open.
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(poked.load(Ordering::SeqCst), 2);
        assert!(d.t.usage);
        assert_eq!(d.t.activity_updated_at, Some(updated));
        assert_eq!(d.t.activity, Some(activity));
    }

    #[test]
    fn settings_keep_keys_and_send_events_out_of_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut d = idle();
        d.composer.set("unfinished");
        d.t.settings = Some(Dialog::open(path.clone()).unwrap());
        assert_eq!(d.editor_focus(), None);
        d.msg(Msg::Settings(Action::Nightly(true)));
        d.msg(Msg::Send("accidental".into()));
        d.key(&Key::named("enter"));
        d.key(&Key::named("escape"));
        assert_eq!(d.editor_focus(), Some(EDITOR));
        assert!(!path.exists());
        d.t.settings = Some(Dialog::open(path.clone()).unwrap());
        d.msg(Msg::Settings(Action::Nightly(true)));
        d.key(&ctrl("s"));
        assert!(d.t.settings.is_none());
        assert_eq!(fs::read_to_string(path).unwrap(), "nightly = true\n");
        assert_eq!(d.composer.draft, "unfinished");
    }

    #[test]
    fn the_context_window_takes_the_keys_until_esc_and_keeps_to_its_session() {
        use super::super::context::Breakdown;
        let mut d = working();
        d.composer.insert("x");
        d.msg(Msg::ShowContext);
        assert!(d.t.context_open);
        assert_eq!(d.t.breakdown_read, Reading::Unsupported, "nothing here to read it with");
        d.key(&Key::named("enter"));
        assert_eq!((d.t.context_open, d.composer.draft.as_str()), (true, "x"));
        d.key(&Key::named("escape"));
        assert_eq!((d.t.context_open, d.composer.draft.as_str()), (false, "x"));

        let read = Breakdown { window: 200_000, ..Breakdown::default() };
        d.t.breakdown_read = Reading::Pending;
        d.update(Update::Context("another".into(), Some(read.clone())));
        assert_eq!((&d.t.breakdown, d.t.breakdown_read), (&None, Reading::Pending));
        d.update(Update::Context("S".into(), Some(read.clone())));
        assert_eq!((&d.t.breakdown, d.t.breakdown_read), (&Some(read.clone()), Reading::Idle));
        // Asked again meanwhile, it is read once more after.
        d.t.breakdown_read = Reading::Pending;
        d.context_launch = Some(Vec::new());
        d.sandbox_files = Some((Sbx::with_bin("unused"), String::new(), String::new(), Arc::new(Vec::new)));
        d.read_context();
        assert!(d.context_again);
        d.update(Update::Context("S".into(), Some(read.clone())));
        assert_eq!((d.t.breakdown_read, d.context_again), (Reading::Pending, false));
        // A failed read keeps what was read before.
        d.update(Update::Context("S".into(), None));
        assert_eq!((&d.t.breakdown, d.t.breakdown_read), (&Some(read), Reading::Failed));
        d.t.reset_conversation();
        assert_eq!((&d.t.breakdown, d.t.breakdown_read), (&None, Reading::Idle));
    }

    #[test]
    fn inspector_refresh_and_closing_discard_late_results() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut d = Driver::new(Info::default(), tx, None);
        d.t.turn = Turn::Working;
        d.sandbox_files =
            Some((Sbx::with_bin("missing-sbx-for-test"), "box".into(), "/project".into(), Arc::new(Vec::new)));
        d.composer.insert("draft");
        d.msg(Msg::Inspect);
        let old = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        d.msg(Msg::Inspect);
        d.command(old);
        assert!(d.t.inspector.as_ref().unwrap().snapshot.is_none());
        d.command(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let panel = d.t.inspector.as_ref().unwrap();
        assert_eq!(panel.cwd, "/project");
        assert!(panel.snapshot.as_ref().unwrap().status.is_none());
        d.key(&Key::named("enter"));
        assert_eq!(d.composer.draft, "draft");
        d.key(&Key::named("escape"));
        assert!(d.t.inspector.is_none());
        d.msg(Msg::Inspect);
        d.t.reset_provider();
        d.command(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(d.t.inspector.is_none());
    }

    #[test]
    fn agent_log_caps_bytes_and_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        fs::write(&path, format!("{}\n{}", "a".repeat(90_000), "last line\n".repeat(LOG_TAIL))).unwrap();
        assert_eq!(log_tail(Some(&path)).unwrap(), ["last line"; LOG_TAIL].join("\n"));
        fs::write(&path, "x".repeat(90_000)).unwrap();
        assert_eq!(log_tail(Some(&path)).unwrap().len(), 16 * 1024);
    }

    #[test]
    fn the_usage_panel_takes_the_keys_until_esc() {
        let mut d = working();
        d.composer.insert("x");
        d.msg(Msg::ShowUsage);
        assert!(d.t.usage);
        d.key(&Key::named("enter"));
        assert_eq!((d.t.usage, d.composer.draft.as_str()), (true, "x"), "Enter neither closes nor sends");
        d.key(&Key::named("escape"));
        assert_eq!((d.t.usage, d.composer.draft.as_str()), (false, "x"));
        d.msg(Msg::ShowUsage);
        d.msg(Msg::CloseUsage);
        assert!(!d.t.usage);
    }

    #[test]
    fn tern_showing_the_checkout_stops_the_probes_reading_it_only_for_the_workspace() {
        let checkout =
            |shown: bool| Event::Checkout(serde_json::from_value(serde_json::json!({"shown": shown})).unwrap());
        let mut d = working();
        assert!(d.event(&checkout(true), "s1"));
        assert!(d.info.checkout_shown);
        assert!(!d.tern_checkout.load(Ordering::Relaxed), "started elsewhere: Tern's checkout is not the workspace's");
        d.info.tern_chips = true;
        d.event(&checkout(true), "s1");
        assert!(d.tern_checkout.load(Ordering::Relaxed));
        d.event(&checkout(false), "s1");
        assert!(!d.info.checkout_shown && !d.tern_checkout.load(Ordering::Relaxed));
    }

    #[test]
    fn the_changes_sheet_is_read_off_the_thread_and_esc_closes_it() {
        let mut d = working();
        // No workspace: nothing to open.
        d.msg(Msg::ShowChanges);
        assert!(d.t.changes.is_none());
        d.workspace = Some(std::env::temp_dir());
        d.msg(Msg::ShowChanges);
        assert_eq!(d.t.changes, Some(None), "reading");
        d.update(Update::Diffs(Vec::new()));
        assert_eq!(d.t.changes, Some(Some(Vec::new())));
        d.composer.insert("x");
        d.key(&Key::named("escape"));
        assert_eq!((d.t.changes.is_none(), d.composer.draft.as_str()), (true, "x"));
        // Diffs arriving after it closed open nothing.
        d.update(Update::Diffs(Vec::new()));
        assert!(d.t.changes.is_none());
    }
    #[test]
    fn force_send_stops_the_turn_and_goes_first() {
        let mut d = working();
        type_and_send(&mut d, "first");
        type_and_send(&mut d, "later");
        type_and_send(&mut d, "urgent");
        // The queued "urgent" is sent now: the turn stops, and it goes once the stop is confirmed.
        d.msg(Msg::Queue(d.t.queue_revision, QueueAction::Force(1)));
        assert_eq!(d.forced, Some(Prompt::text("urgent")));
        assert_eq!(d.t.queue, [Prompt::text("later")]);
        end_turn(&mut d, "cancelled");
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "urgent"));
        assert!(!d.t.queue_paused, "the queue runs on after it");
        end_turn(&mut d, "end_turn");
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "later"));

        // Ctrl+Enter forces the draft; while idle it simply sends.
        end_turn(&mut d, "end_turn");
        d.composer.set("now");
        d.key(&Key { ctrl: true, ..Key::named("enter") });
        assert!(matches!(d.t.entries.last(), Some(Entry::User(text, _)) if text == "now"));
        d.composer.set("now again");
        d.key(&Key { ctrl: true, ..Key::named("enter") });
        assert_eq!(d.forced, Some(Prompt::text("now again")));
        // A failed turn keeps a forced message at the head of the paused queue.
        d.response(Call::Prompt, Err("overloaded".into()), Instant::now());
        assert_eq!((d.t.queue.first(), d.t.queue_paused), (Some(&Prompt::text("now again")), true));
    }

    #[test]
    fn model_failures_appear_only_in_the_composer() {
        for (stop, message) in [
            (None, "Usage limit exceeded"),
            (Some("max_tokens"), "Token limit reached"),
            (Some("max_turn_requests"), "Request limit reached"),
            (Some("refusal"), "The model refused the request"),
        ] {
            let mut d = working();
            type_and_send(&mut d, "go");
            d.t.hidden = true;
            d.composer.set("next draft");
            match stop {
                Some(reason) => end_turn(&mut d, reason),
                None => d.response(Call::Prompt, Err(message.into()), Instant::now()),
            }
            let alert = d.composer.alert().unwrap();
            assert_eq!((alert.text.as_str(), alert.tone), (message, "error"));
            assert!(d.t.notes.is_empty());
            assert!(d.t.failure.is_none());
            assert!(matches!(d.t.entries.last(), Some(Entry::TurnEnd(usage)) if usage.stopped.is_none()));
            assert_eq!(d.t.turn, Turn::Idle);
            d.msg(Msg::DismissAlert);
            assert!(d.composer.alert().is_none());
            assert_eq!(d.composer.draft, "next draft");
        }
    }

    #[test]
    fn a_refusal_shows_in_the_composer_until_what_it_was_about_changes() {
        let mut d = working();
        d.can_image = true;
        for _ in 0..=MAX_IMAGES {
            d.command(Command::Pasted(Ok(Clip::Image(b"png!".to_vec(), "image/png"))));
        }
        let entries = d.t.entries.len();
        assert!(d.composer.alert().is_some_and(|a| a.text.contains("as many as one message takes")));
        // The same refusal again stays one; nothing goes into the chat.
        d.command(Command::Pasted(Ok(Clip::Image(b"png!".to_vec(), "image/png"))));
        assert_eq!(d.t.entries.len(), entries);
        // Taking out an image answers it.
        let id = d.composer.images[0].id;
        d.msg(Msg::RemoveImage(id));
        assert!(d.composer.alert().is_none());

        // Typing puts it away too, and so does its ✕.
        d.command(Command::Pasted(Err("the clipboard is empty".into())));
        d.msg(Msg::Edit { from: 0, to: 0, text: "x".into(), cursor: 1, len: 0 });
        assert!(d.composer.alert().is_none());
        d.command(Command::Pasted(Err("the clipboard is empty".into())));
        d.msg(Msg::DismissAlert);
        assert!(d.composer.alert().is_none());
    }

    /// A Codex session of the workspace, its rollout in `dir`.
    fn codex_session(dir: &Path) -> crate::transcript::Session {
        let file = dir.join("rollout.jsonl");
        let lines = [
            serde_json::json!({"type": "session_meta", "payload": {"id": "0199-codex", "cwd": "/w"}}),
            serde_json::json!({"type": "turn_context", "payload": {"model": "astra"}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": "fix the login"}}),
        ];
        fs::write(&file, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        crate::transcript::Session {
            kind: crate::transcript::Kind::Codex,
            id: "0199-codex".into(),
            branch: Some("fix/login".into()),
            cwd: Some("/w".into()),
            title: Some("fix the login".into()),
            model: Some("astra".into()),
            effort: Some("high".into()),
            updated: 1_797_851_710,
            path: file,
            sandbox: Some("codex-w".into()),
            earlier: Vec::new(),
            origin: None,
            answered: true,
        }
    }

    fn with_others(dir: &Path) -> Driver {
        let mut d = working();
        d.info.harness = "claude".into();
        d.info.product = "Claude Code".into();
        d.workspace = Some(PathBuf::from("/w"));
        d.others = Some(super::super::Others {
            finder: Default::default(),
            runtime: dir.join("runtime"),
            sandbox_home: "/home/agent".into(),
        });
        d.builtin(Builtin::Sessions);
        let listed = serde_json::json!({"sessions": [
            {"sessionId": "C1", "title": "Mine", "cwd": "/w", "updatedAt": "2026-12-01T00:00:00Z"}
        ]});
        let rows = listed["sessions"].as_array().unwrap().iter().filter_map(SessionEntry::parse).collect();
        d.response(Call::ListSessions, Ok(listed), Instant::now());
        assert!(d.t.picker.as_ref().unwrap().sessions.is_empty());
        let mut mine = codex_session(dir);
        mine.kind = crate::transcript::Kind::Claude;
        mine.id = "C1".into();
        mine.model = Some("claude-opus-5-5".into());
        let mut elsewhere = codex_session(dir);
        elsewhere.id = "other-dir".into();
        elsewhere.cwd = Some("/elsewhere".into());
        d.command(Command::Discovered(
            rows,
            vec![codex_session(dir), mine, elsewhere],
            ["codex:0199-codex".to_owned()].into(),
        ));
        d
    }

    #[test]
    fn the_picker_lists_other_harnesses_sessions_with_their_models() {
        let dir = tempfile::tempdir().unwrap();
        let d = with_others(dir.path());
        let picker = d.t.picker.as_ref().unwrap();
        let rows: Vec<(&str, Option<&str>, Option<&str>)> =
            picker.sessions.iter().map(|s| (s.id.as_str(), s.harness.as_deref(), s.model.as_deref())).collect();
        assert!(picker.sessions[0].reopen.is_some());
        assert!(picker.sessions[1].reopen.is_none());
        assert_eq!(rows, [("0199-codex", Some("codex"), Some("astra")), ("C1", None, Some("claude-opus-5-5"))]);
    }

    #[test]
    fn splits_exclude_missing_sandboxes_and_handoffs() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::paths::Dirs {
            data: dir.path().into(),
            home: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let saved: crate::state::SandboxState = serde_json::from_value(serde_json::json!({
            "name":"codex-w", "harness":"codex","agent":"codex","kind":"project",
            "mounts":{"primary":{"path":"/w","mode":"rw"},"extras":[]}
        }))
        .unwrap();
        let one = codex_session(dir.path());
        let mut handoff = one.clone();
        handoff.id = "legacy".into();
        handoff.origin = Some("terminal-handoff".into());
        let sessions = [one, handoff];
        assert!(eligible_splits(&sessions, &dirs, None, None).is_empty());
        crate::state::save(&dirs, &saved).unwrap();
        assert!(eligible_splits(&sessions, &dirs, None, Some(&[])).is_empty());
        assert_eq!(
            eligible_splits(&sessions, &dirs, Some("claude:0199-codex"), Some(&["codex-w".into()])),
            ["codex:0199-codex".to_owned()].into()
        );
        // The conversation on screen does not open a second time beside itself.
        let mut d = with_others(dir.path());
        (d.info.harness, d.session) = ("codex".into(), Some("0199-codex".into()));
        assert!(eligible_splits(&sessions, &dirs, d.open_key().as_deref(), None).is_empty());
    }

    #[test]
    fn all_project_history_is_searchable_and_never_switches_the_current_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        let mut row = saved_entry(&codex_session(dir.path()));
        row.id = row.reopen.clone().unwrap();
        row.harness = Some("codex".into());
        d.t.picker = Some(SessionPicker { all: true, query: "codex-w login astra 0199".into(), ..Default::default() });
        d.command(Command::AllSessions(vec![row]));
        d.key(&Key::named("tab"));
        let picker = d.t.picker.as_ref().unwrap();
        assert_eq!(picker.chosen().unwrap().reopen.as_deref(), Some("codex:0199-codex"));
        assert_eq!(d.session.as_deref(), Some("S"));
        d.command(Command::Discovered(vec![], vec![], Default::default()));
        assert!(d.t.picker.as_ref().unwrap().chosen().is_some());
        d.t.picker = Some(SessionPicker::default());
        d.command(Command::AllSessions(vec![SessionEntry::default()]));
        assert!(d.t.picker.as_ref().unwrap().sessions.is_empty());
    }

    #[test]
    fn a_provider_switch_keeps_one_current_row_and_only_a_reply_changes_its_model() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        let original = codex_session(dir.path());
        let mut child = original.clone();
        child.kind = crate::transcript::Kind::Claude;
        child.id = "new-claude".into();
        child.model = Some("opus".into());
        child.updated += 100;
        child.earlier = vec![original.clone()];
        d.session = Some(child.id.clone());
        d.source = Some(original.clone());

        // The adapter may list a new session before it has written any history.
        for (saved, answered) in [(false, false), (true, false), (true, true)] {
            child.answered = answered;
            d.discovered = vec![if saved { child.clone() } else { original.clone() }];
            let mut picker = SessionPicker {
                current: d.session.clone(),
                sessions: vec![SessionEntry {
                    id: child.id.clone(),
                    title: Some("Other title".into()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            d.merge_discovered(&mut picker);
            assert_eq!(picker.sessions.len(), 1);
            let row = &picker.sessions[0];
            assert_eq!(row.id, original.id);
            assert_eq!(row.title, original.title);
            assert_eq!(picker.current.as_ref(), Some(&row.id));
            let used = if answered { &child } else { &original };
            assert_eq!(row.model, used.model);
            assert_eq!(row.harness.as_deref(), (!answered).then_some("codex"));
            assert_eq!(row.updated, Some(transcript::iso(used.updated)));
        }
    }

    #[test]
    fn another_harnesss_session_continues_here_from_its_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.key(&Key::named("tab"));
        assert!(!d.quit && d.t.picker.is_none());
        assert_eq!((d.session.as_deref(), d.t.turn), (None, Turn::Starting));
        assert!(matches!(d.t.entries.as_slice(), [Entry::User(t,_)] if t == "fix the login"));
        assert!(d.t.queue.is_empty());
        assert!(
            fs::read_to_string(dir.path().join("runtime/transcripts/codex-0199-codex.md"))
                .unwrap()
                .contains("fix the login")
        );
    }

    #[test]
    fn enter_resumes_a_session_in_its_own_harness() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.key(&Key::named("enter"));
        assert!(!d.quit && d.t.picker.is_none(), "the chat stays open");
        assert!(d.reopening && d.t.turn == Turn::Starting);
        assert_eq!(d.t.resuming.as_deref(), Some("fix the login"));
        assert_eq!((d.info.harness.as_str(), d.session.as_deref()), ("claude", Some("S")), "until it is ready");
        // This harness's own session has nothing to switch, and resumes here.
        let mut d = with_others(dir.path());
        d.can_load = true;
        d.info.sandbox = "codex-w".into();
        d.key(&Key::named("down"));
        d.key(&Key::named("tab"));
        assert!(d.t.picker.is_some() && d.session.as_deref() == Some("S"));
        d.key(&Key::named("enter"));
        assert!(!d.reopening && d.t.turn == Turn::Starting);
        assert_eq!(d.session.as_deref(), Some("C1"));
    }

    #[test]
    fn from_resumes_its_own_harnesss_session_or_falls_back_to_the_transcript() {
        let caps = |load: bool| serde_json::json!({"agentCapabilities": {"loadSession": load}});
        let dir = tempfile::tempdir().unwrap();
        let start = || {
            let mut d = with_others(dir.path());
            d.info.harness = "codex".into();
            d.info.sandbox = "codex-w".into();
            d.session = None;
            d.t.turn = Turn::Starting;
            d.source = Some(codex_session(dir.path()));
            d
        };
        let mut d = start();
        d.response(Call::Initialize, Ok(caps(true)), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.resuming.as_deref()), (Some("0199-codex"), Some("fix the login")));
        assert!(d.t.queue.is_empty(), "resuming sends no prompt");
        // It could not be resumed: a new session, from the transcript.
        d.response(Call::LoadSession, Err("gone".into()), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.turn), (None, Turn::Starting));
        assert!(d.t.queue.is_empty() && matches!(d.t.entries.as_slice(), [Entry::User(..), Entry::Notice(..)]));
        assert!(matches!(&d.t.entries[1], Entry::Notice(n) if n.contains("gone") && n.contains("transcript")));

        let mut d = start();
        d.response(Call::Initialize, Ok(caps(false)), Instant::now());
        assert!(d.t.resuming.is_none() && d.t.queue.is_empty(), "an agent that cannot load");

        // Explicit reopening must never silently fork, even on an agent with no load support.
        for load in [true, false] {
            let mut d = start();
            d.exact = true;
            d.response(Call::Initialize, Ok(caps(load)), Instant::now());
            if load {
                assert_eq!(d.session.as_deref(), Some("0199-codex"));
                d.response(Call::LoadSession, Err("gone".into()), Instant::now());
            }
            assert_eq!(d.t.turn, Turn::Exited);
            assert!(d.session.is_none());
        }
        let mut d = start();
        d.exact = true;
        d.response(Call::Initialize, Ok(caps(true)), Instant::now());
        d.response(Call::LoadSession, Ok(serde_json::json!({})), Instant::now());
        assert_eq!(d.session.as_deref(), Some("0199-codex"));
        assert!(!d.exact);
    }

    /// What a test agent was sent.
    #[derive(Clone, Default)]
    struct Sent(Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for Sent {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Sent {
        fn methods(&self) -> Vec<String> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            text.lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok()?["method"].as_str().map(str::to_string))
                .collect()
        }
    }

    #[test]
    fn a_from_start_that_cannot_carry_the_history_still_starts_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.t.picker = None;
        d.info.harness = "codex".into();
        d.info.sandbox = "codex-w".into();
        d.session = None;
        d.source = Some(codex_session(dir.path()));
        let sent = Sent::default();
        let (_tx, rx) = std::sync::mpsc::channel();
        d.attach(Client::new(Box::new(sent.clone()), None), rx, None, None, "/w".into());
        // It can neither load sessions nor take background context.
        d.response(Call::Initialize, Ok(serde_json::json!({"agentCapabilities": {}})), Instant::now());
        assert!(d.t.failure.as_ref().is_some_and(|f| f.message.contains("background context")));
        assert_eq!((d.session.as_deref(), d.t.turn), (None, Turn::Starting));
        assert!(d.source.is_none() && d.client().unwrap().history.is_none(), "without the history");
        assert_eq!(sent.methods().last().map(String::as_str), Some("session/new"));
    }

    #[test]
    fn the_agents_mcp_servers_are_as_it_last_reported_them() {
        let mut d = idle();
        d.session = None;
        let (_tx, rx) = std::sync::mpsc::channel();
        let mut client = Client::new(Box::new(Sent::default()), None);
        client.servers = serde_json::json!([{"name": "sand-acp"}]);
        d.attach(client, rx, None, None, "/w".into());
        let init = serde_json::json!({"agentInfo": {"name": "@agentclientprotocol/claude-agent-acp", "version": "1"}});
        d.response(Call::Initialize, Ok(init), Instant::now());
        d.response(Call::NewSession, Ok(serde_json::json!({"sessionId": "S"})), Instant::now());
        let states = |d: &Driver| -> Vec<(String, ServerState)> {
            d.info.agent_mcp.iter().map(|s| (s.name.clone(), s.state)).collect()
        };
        assert!(d.info.mcp_awaited, "Claude Code tells with the first message");
        assert_eq!(states(&d), [("sand-acp".to_string(), ServerState::Unreported)]);
        let report = |status: &str| serde_json::json!([{"name": "gateway", "status": status}]);
        d.incoming(Incoming::Servers(Some("S".into()), report("pending")));
        assert!(!d.info.mcp_awaited);
        assert_eq!(states(&d), [("gateway".to_string(), ServerState::Connecting)]);
        d.incoming(Incoming::Servers(Some("another".into()), report("failed")));
        assert_eq!(states(&d), [("gateway".to_string(), ServerState::Connecting)], "not this session's");
        // Codex tells of a failure as a tool call of the session's own.
        let failure = serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "m", "title": "mcp__gateway__startup", "status": "failed"});
        d.incoming(Incoming::Update(Some("S".into()), failure));
        assert_eq!(states(&d), [("gateway".to_string(), ServerState::Failed)]);
    }

    /// An agent that opens every session on Sonnet at medium, as its settings
    /// file says; high effort comes with Opus only.
    fn configured(model: &str, effort: &str) -> Value {
        let efforts: &[&str] = if model == "opus" { &["medium", "high"] } else { &["medium"] };
        let efforts: Vec<Value> = efforts.iter().map(|e| serde_json::json!({"value": e, "name": e})).collect();
        serde_json::json!({"configOptions": [
            {"id": "model", "category": "model", "currentValue": model, "options": [
                {"value": "opus", "name": "Opus 5.6"}, {"value": "sonnet", "name": "Sonnet 5.6"}]},
            {"id": "effort", "category": "thought_level", "currentValue": effort, "options": efforts}]})
    }

    /// A chat in the sandbox `one`, whose history is in `dir`.
    fn with_history(dir: &Path) -> (Driver, Sent) {
        let config = crate::config::Config::default();
        let dirs = crate::paths::Dirs { data: dir.into(), home: dir.into(), config_file: dir.join("config.toml") };
        fs::create_dir_all(dirs.history_dir("one")).unwrap();
        let mut d = idle();
        d.info.harness = "claude".into();
        d.info.sandbox = "one".into();
        d.others = Some(super::super::Others {
            finder: transcript::Finder::new(&dirs, &config),
            runtime: dirs.runtime_dir("one"),
            sandbox_home: "/home/agent".into(),
        });
        let sent = Sent::default();
        let (_tx, rx) = std::sync::mpsc::channel();
        d.attach(Client::new(Box::new(sent.clone()), None), rx, None, None, "/w".into());
        d.can_load = true;
        d.session = Some("S".into());
        d.t.turn = Turn::Idle;
        (d, sent)
    }

    fn in_use(d: &Driver) -> (Option<&str>, Option<&str>) {
        (d.t.choices(Setting::Model).1, d.t.choices(Setting::Effort).1)
    }

    #[test]
    fn a_resumed_session_goes_back_to_its_model_and_effort_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let (mut d, _) = with_history(dir.path());
        d.t.set_options(&configured("sonnet", "medium")["configOptions"]);
        d.msg(Msg::Pick(Setting::Model, "opus".into()));
        d.response(Call::SetConfig, Ok(configured("opus", "medium")), Instant::now());
        d.msg(Msg::Pick(Setting::Effort, "high".into()));
        d.response(Call::SetConfig, Ok(configured("opus", "high")), Instant::now());

        // Another run of sand: the agent opens it with its own defaults.
        let (mut d, sent) = with_history(dir.path());
        d.resume(SessionEntry { id: "S".into(), ..SessionEntry::default() });
        d.send(Prompt::text("go on"));
        d.response(Call::LoadSession, Ok(configured("sonnet", "medium")), Instant::now());
        assert_eq!(d.t.turn, Turn::Starting, "the message waits");
        d.response(Call::SetConfig, Ok(configured("opus", "medium")), Instant::now());
        assert_eq!(d.t.turn, Turn::Starting, "the effort is offered with the model");
        d.response(Call::SetConfig, Ok(configured("opus", "high")), Instant::now());
        assert_eq!((in_use(&d), d.t.turn), ((Some("opus"), Some("high")), Turn::Working));
        assert_eq!(
            sent.methods(),
            ["initialize", "session/load", "session/set_config_option", "session/set_config_option", "session/prompt"]
        );

        // Nothing carries over to a new session.
        d.response(Call::Prompt, Ok(serde_json::json!({"stopReason": "end_turn"})), Instant::now());
        d.builtin(Builtin::New);
        let mut new = configured("sonnet", "medium");
        new["sessionId"] = "N".into();
        d.response(Call::NewSession, Ok(new), Instant::now());
        assert_eq!((in_use(&d), d.t.turn), ((Some("sonnet"), Some("medium")), Turn::Idle));
    }

    #[test]
    fn a_session_sand_has_no_settings_for_takes_them_from_its_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let open = |model: &str| {
            let (mut d, _) = with_history(dir.path());
            let mut found = codex_session(dir.path());
            found.kind = crate::transcript::Kind::Claude;
            found.sandbox = Some("one".into());
            found.model = Some(model.into());
            d.open_history(found);
            d.response(Call::LoadSession, Ok(configured("sonnet", "medium")), Instant::now());
            d
        };
        let mut d = open("claude-opus-5-6");
        assert!(d.restoring);
        // Refused, the session still begins.
        d.response(Call::SetConfig, Err("no".into()), Instant::now());
        assert!(d.t.turn == Turn::Idle && d.composer.alert().is_some());

        let d = open("claude-fable-5");
        assert_eq!((in_use(&d), d.t.turn), ((Some("sonnet"), Some("medium")), Turn::Idle));
        assert!(d.t.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.contains("no longer offered"))));
    }

    #[test]
    fn nothing_changes_the_session_while_a_model_switch_is_under_way() {
        let mut d = working();
        d.t.next_model = Some(Choice { id: "gpt".into(), name: "GPT".into(), description: None });
        d.builtin(Builtin::New);
        assert_eq!(d.session.as_deref(), Some("S"), "/new waits");
        assert!(d.composer.alert().is_some_and(|a| a.text.contains("switch")));
        d.resume(SessionEntry { id: "other".into(), ..SessionEntry::default() });
        assert!(d.session.as_deref() == Some("S") && d.t.resuming.is_none(), "a picked session waits");
        d.builtin(Builtin::Help);
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(_))), "other commands still run");
    }

    #[test]
    fn a_failed_session_list_says_why_beside_the_transcripts_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.builtin(Builtin::Sessions);
        d.response(Call::ListSessions, Err("method not found".into()), Instant::now());
        let picker = d.t.picker.as_ref().unwrap();
        assert!(picker.error.as_deref().is_some_and(|e| e.contains("method not found")));
    }

    #[test]
    fn fork_goes_on_in_a_copy_and_keeps_the_conversation() {
        let mut d = working();
        type_and_send(&mut d, "/fork");
        assert!(d.composer.alert().is_some_and(|a| a.text.contains("cannot fork")), "only an agent that can fork");
        assert_eq!(d.session.as_deref(), Some("S"));

        d.can_fork = true;
        d.t.entries.clear();
        d.t.entries.push(Entry::Notice("earlier".into()));
        type_and_send(&mut d, "/fork");
        assert_eq!((d.t.turn, d.previous.as_deref()), (Turn::Starting, Some("S")));
        d.response(Call::ForkSession, Ok(serde_json::json!({"sessionId": "F"})), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.turn), (Some("F"), Turn::Idle));
        assert!(matches!(&d.t.entries[0], Entry::Notice(t) if t == "earlier"), "the conversation stays");
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(t)) if t.contains("/resume S")));

        type_and_send(&mut d, "/fork");
        d.response(Call::ForkSession, Err("no".into()), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.turn, d.previous.as_deref()), (Some("F"), Turn::Idle, None));
    }

    #[test]
    fn up_brings_back_messages_sent_in_the_sandbox_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history").join(prompts::FILE);
        let with_file = || {
            let (tx, _) = std::sync::mpsc::channel();
            let info = Info { prompts: Some(path.clone()), ..Info::default() };
            let mut d = Driver::new(info, tx, None);
            d.session = Some("S".into());
            d.t.turn = Turn::Idle;
            d
        };
        let (up, down) = (Key::named("up"), Key::named("down"));
        let mut d = with_file();
        type_and_send(&mut d, "first");
        end_turn(&mut d, "end_turn");
        type_and_send(&mut d, "/fork");
        assert!(d.composer.is_empty());
        d.key(&up);
        assert_eq!(d.composer.draft, "/fork");
        assert!(d.completions().is_empty(), "a recalled command leaves ↑ walking back");
        d.key(&up);
        assert_eq!(d.composer.draft, "first");
        d.key(&down);
        d.key(&down);
        assert!(d.composer.is_empty(), "past the newest, the draft there was");

        // While the agent asks, ↑ in an empty composer picks among its options.
        let option = |id: &str| PermissionOption { id: id.into(), name: id.into(), kind: "allow_once".into() };
        d.t.permission = Some(Permission {
            serial: 1,
            request: serde_json::json!(1),
            tool: "rm".into(),
            options: vec![option("a"), option("b")],
            selected: 0,
            agent: None,
        });
        d.key(&up);
        assert_eq!((d.composer.draft.as_str(), d.t.permission.as_ref().map(|p| p.selected)), ("", Some(1)));
        d.t.permission = None;

        // A message that stays in the composer is not kept.
        d.t.turn = Turn::Working;
        d.t.queue = vec![Prompt::text("waiting"); QUEUE];
        type_and_send(&mut d, "bounced");
        assert_eq!(d.composer.draft, "bounced");

        // The next run, or a resumed session, has them all.
        let mut d = with_file();
        d.key(&up);
        assert_eq!(d.composer.draft, "/fork");
        d.key(&up);
        assert_eq!(d.composer.draft, "first");
    }
}
