//! The thread that owns the Tern session from the first step of setup to the
//! end of the chat: it draws what setup reports and asks, then starts the
//! agent and speaks ACP to it, while keys and Tern's events come in on the pty.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use super::clipboard::Clip;
use anyhow::Result;
use serde_json::Value;
use tern_sdk::{Event, Input, Key, Session, Surface, SurfaceOptions, Waker};

use super::client::{self, Call, Client, Incoming};
use super::commands::{self, Builtin};
use super::composer::Composer;
use super::files;
use super::git;
use super::model::{
    Approval, Choice, Entry, Image, ModelMenu, Prompt, Question, SessionEntry, SessionPicker, Setting, Transcript, Turn,
};
use super::prompts;
use super::settings::{Action, Dialog};
use super::view::{Completion, EDITOR, Info, Msg, STYLE, completions, view};
use super::{ChatSpec, Command, ConfirmAnswer, Mounts, Update};
use crate::log::Line;
use crate::network::{Answered, Asked, Outcome};
use crate::sbx::Sbx;

/// Said in the transcript when host actions start being approved without asking.
const AUTO_ON: &str = "Host actions are approved without asking until you turn it off with the icon beside the mode, \
                       under the input";
/// The same, when commands open in a Tern pane.
const AUTO_ON_PANE: &str = "Host actions are approved without asking, commands in a Tern pane, until you turn it off \
                            with the icon beside the mode, under the input";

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
    images: super::images::Loader,
    /// A message forced past the running turn: sent once its stop is confirmed.
    forced: Option<Prompt>,
    can_resume: bool,
    can_fork: bool,
    /// The session to go back to if resuming (or forking) another fails.
    previous: Option<String>,
    /// What `--from` asked for: a session of this agent to resume, and a
    /// prompt that carries one over from its transcript, sent with the
    /// first new session (also when resuming fails).
    start_resume: Option<(String, Option<String>)>,
    start_prompt: Option<String>,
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
    /// Tells sandd a turn ended, for the limits to be asked for again.
    usage_poke: Option<Box<dyn Fn() + Send>>,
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
    let title = format!("{} · {}", info.product, info.sandbox);
    let sf = session.open(SurfaceOptions::inline().title(title).role("sand.session").chat(true))?;
    session.stylesheet(sf, "sand", Some(STYLE))?;
    Ok(sf)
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
            can_load: false,
            can_image: false,
            can_embed: false,
            workspace: None,
            files_listed: None,
            above_listed: None,
            sandbox_files: None,
            mounts: Vec::new(),
            pasted_count: 0,
            images: Default::default(),
            forced: None,
            can_resume: false,
            can_fork: false,
            previous: None,
            start_resume: None,
            start_prompt: None,
            others: None,
            discovered: Vec::new(),
            reply: None,
            commands,
            waker,
            stop_probes: Arc::new(AtomicBool::new(false)),
            tern_checkout: Arc::new(AtomicBool::new(false)),
            usage_poke: None,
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
        self.stop_probes.store(true, Ordering::Relaxed);
        if let Some(agent) = self.agent.take() {
            let Agent { client, mut child, .. } = agent;
            // The agent ends once its input closes.
            drop(client);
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
            changed |= self.upload_thumbnails(session);
            changed |= self.images.poll(
                &mut self.t.entries,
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
            if self.quit {
                break;
            }
            let timeout = poll.or_else(|| next_countdown.map(|at| Duration::from_secs(at - now)));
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
            Command::Log(line) if self.t.turn == Turn::Setup => self.t.setup.log(line, now),
            // Once the chat runs, only what needs attention is shown.
            Command::Log(Line::Warn(text)) => self.t.entries.push(Entry::Notice(text)),
            Command::Log(Line::Error(text)) => self.t.error(text, None),
            Command::Log(_) => {}
            Command::Ask { question, options, reply } => {
                self.t.question = Some(Question { text: question, options });
                self.reply = Some(reply);
            }
            Command::Update(update) => self.update(update),
            Command::Chat(spec) => self.start(*spec, now),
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
            Command::Discovered(sessions) => {
                self.discovered = sessions;
                self.merge_discovered();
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
            // The host's figures are the ones with percentages: they replace the agent's.
            Update::Limits(limits) => self.t.limits = (!limits.windows.is_empty()).then_some(limits),
            Update::Activity(activity) => {
                self.t.activity = Some(activity);
                self.t.activity_updated_at = Some(crate::state::now());
            }
            Update::Mcp(mcp) => self.info.mcp = mcp,
            Update::Git(git) => self.info.git = git,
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
        // Host access as the person left it in this sandbox's last session,
        // which sand reads from its record once set up, after this surface opened.
        self.t.auto_approve = crate::network::auto_approve();
        self.t.auto_in_pane = crate::network::auto_in_pane();
        let ChatSpec {
            sbx,
            launch,
            log,
            paths,
            cwd,
            profile,
            sandbox,
            mcp,
            servers,
            workspace,
            mounts,
            usage_poke,
            activity_ask,
            first_prompt,
            resume,
            others,
        } = spec;
        self.start_prompt = first_prompt;
        self.start_resume = resume;
        self.others = others;
        self.workspace = workspace.clone();
        self.mounts = mounts();
        let mod_tools = profile.shipped_mod().is_some();
        self.sandbox_files = Some((sbx.clone(), sandbox.clone(), cwd.clone(), mounts));
        self.list_files();
        self.probe(sbx.clone(), profile, sandbox, mcp, workspace);
        self.usage_poke = usage_poke;
        self.activity_ask = activity_ask;
        // The usage panel, opened while setting up, gets what it waits for.
        if self.t.usage
            && let Some(ask) = &self.activity_ask
        {
            ask();
        }
        let spawned = (|| -> Result<Child> {
            if let Some(parent) = log.parent() {
                fs::create_dir_all(parent)?;
            }
            sbx.spawn_piped(launch, File::create(&log)?)
        })();
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => {
                self.t.exited(format!("{} could not be started: {err:#}", self.info.product), None, now);
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        let stdout = child.stdout.take().expect("piped");
        client::read(BufReader::new(stdout), paths.clone(), tx, move || {
            if let Some(waker) = &waker {
                waker.wake();
            }
        });
        let mut client = Client::new(Box::new(child.stdin.take().expect("piped")), paths);
        client.servers = servers;
        client.mod_tools = mod_tools;
        self.attach(client, rx, Some(child), Some(log), cwd);
    }

    /// Talks to an agent from now on, starting with `initialize`.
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
        thread::spawn(move || {
            let send = |update: Update| {
                let sent = tx.send(Command::Update(update)).is_ok();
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
                if probed.elapsed() >= PROBE_EVERY {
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
            Incoming::Update(update) => self.t.apply(&update, now),
            Incoming::Permission { id, params } => {
                // A request for another session than ours cannot be answered by the person.
                if self.session.as_deref().is_some_and(|s| params["sessionId"].as_str().is_some_and(|p| p != s)) {
                    let sent = self.client().map(|c| c.permit(id, None));
                    self.check(sent);
                } else {
                    self.t.ask(id, &params, now);
                    let title = params["toolCall"]["title"].as_str().unwrap_or("a tool").to_string();
                    self.t.note(format!("{} asks to run {title}", self.info.product), "warning");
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

    pub(super) fn response(&mut self, call: Call, result: Result<Value, String>, now: Instant) {
        match (call, result) {
            (Call::Initialize, Ok(result)) => {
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
                let system_prompt = !caps["sessionCapabilities"]["systemPrompt"].is_null();
                if let Some(client) = self.client() {
                    client.system_prompt = system_prompt;
                }
                match self.start_resume.take().filter(|_| self.can_load || self.can_resume) {
                    Some((id, title)) => self.resume(SessionEntry { id, title, ..SessionEntry::default() }),
                    None => self.start_new_session(),
                }
            }
            (Call::NewSession, Ok(result)) => {
                self.session = result["sessionId"].as_str().map(str::to_string);
                self.ready(&result);
            }
            (Call::LoadSession | Call::ResumeSession, Ok(result)) => {
                self.start_prompt = None;
                let title = self.t.resuming.take().unwrap_or_default();
                self.t.entries.push(Entry::Resumed(title));
                self.ready(&result);
            }
            (Call::LoadSession | Call::ResumeSession, Err(err)) => {
                self.t.resuming = None;
                self.session = self.previous.take();
                self.t.error(format!("The session could not be resumed: {err}"), None);
                // Resuming was how the chat started (`--from`): it starts anew, from the transcript.
                if self.session.is_none() {
                    self.t.turn = Turn::Starting;
                    self.start_new_session();
                } else {
                    self.t.turn = Turn::Idle;
                }
            }
            (Call::ForkSession, Ok(result)) => {
                let original = self.previous.take().unwrap_or_default();
                self.session = result["sessionId"].as_str().map(str::to_string);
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
            (Call::ListSessions, result) => {
                let Some(picker) = self.t.picker.as_mut() else {
                    // The quiet lookup for the welcome card: the newest session but this one.
                    let current = self.session.clone();
                    self.t.last_session = result.ok().and_then(|r| {
                        r["sessions"]
                            .as_array()?
                            .iter()
                            .filter_map(SessionEntry::parse)
                            .find(|s| Some(&s.id) != current.as_ref())
                    });
                    return;
                };
                picker.loading = false;
                picker.listed_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .and_then(|d| i64::try_from(d.as_secs()).ok());
                match result {
                    Ok(result) => {
                        picker.sessions = result["sessions"]
                            .as_array()
                            .map(|all| all.iter().filter_map(SessionEntry::parse).collect())
                            .unwrap_or_default();
                        self.merge_discovered();
                    }
                    Err(err) => {
                        let product = &self.info.product;
                        picker.error = Some(format!("{product} does not list its sessions over ACP ({err})"));
                    }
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
                    self.t.queue.insert(0, prompt);
                }
                self.pause_queue();
            }
            (Call::SetMode, Ok(_)) => self.t.mode = self.asked_mode.take().or(self.t.mode.take()),
            (Call::SetModel, Ok(_)) => self.t.model = self.asked_model.take().or(self.t.model.take()),
            (Call::SetConfig, Ok(result)) => self.t.set_options(&result["configOptions"]),
            (Call::SetModel | Call::SetConfig, Err(err)) => {
                self.asked_model = None;
                self.composer.refuse(format!("The setting could not be changed: {err}"), "error");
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
                    self.t.queue.insert(0, earlier);
                }
                if let Some(session) = self.session.clone() {
                    if let Some(permission) = self.t.permission.take() {
                        let sent = self.client().map(|c| c.permit(permission.request, None));
                        self.check(sent);
                    }
                    let sent = self.client().map(|c| c.cancel(&session));
                    self.check(sent);
                }
            }
            // Nothing runs to stop: it waits at the head of the queue.
            Turn::Setup | Turn::Starting => self.t.queue.insert(0, prompt),
            Turn::Exited => {}
        }
    }

    /// Ctrl+Enter: the draft forced past the running turn.
    fn force_draft(&mut self) {
        if (self.composer.is_empty() && self.composer.images.is_empty()) || self.t.turn == Turn::Exited {
            return;
        }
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

    /// A session is ready (new or resumed): takes its modes, models and
    /// settings, and sends a prompt that waited for it.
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
        self.t.turn = Turn::Idle;
        // A new session's welcome offers to continue the one before.
        if self.t.entries.is_empty() && self.t.last_session.is_none() {
            let cwd = self.cwd();
            let sent = self.client().map(|c| c.list_sessions(&cwd));
            self.check(sent);
        }
        self.flush_queue();
    }

    /// Sends the next follow-up, when the agent is free and the queue runs.
    fn flush_queue(&mut self) {
        if self.t.turn != Turn::Idle || self.t.queue_paused || self.t.queue.is_empty() {
            return;
        }
        let prompt = self.t.queue.remove(0);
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
        match command {
            Builtin::Sessions | Builtin::Resume(None) => {
                let current = self.session.clone();
                self.t.picker = Some(SessionPicker { loading: true, current, ..SessionPicker::default() });
                let cwd = self.cwd();
                let sent = self.client().map(|c| c.list_sessions(&cwd));
                self.check(sent);
                self.discover();
            }
            Builtin::Resume(Some(id)) => self.resume(SessionEntry { id, ..SessionEntry::default() }),
            Builtin::New => {
                self.t.reset_conversation();
                self.session = None;
                self.t.turn = Turn::Starting;
                let cwd = self.cwd();
                let sent = self.client().map(|c| c.new_session(&cwd));
                self.check(sent);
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

    /// Leaves this session for `session`, which the agent loads (replaying
    /// its conversation) or resumes.
    fn resume(&mut self, session: SessionEntry) {
        // Another harness's session: this agent continues it from its transcript.
        if session.harness.is_some() {
            return self.carry(&session);
        }
        self.t.picker = None;
        if !self.can_load && !self.can_resume {
            let product = &self.info.product;
            self.composer.refuse(format!("{product} cannot resume sessions over ACP"), "error");
            return;
        }
        self.previous = self.session.replace(session.id.clone());
        self.t.reset_conversation();
        self.t.resuming = Some(session.label());
        self.t.turn = Turn::Starting;
        let (cwd, load) = (session.cwd.unwrap_or_else(|| self.cwd()), self.can_load);
        let sent = self.client().map(|c| c.open_session(&session.id, &cwd, load));
        self.check(sent);
    }

    /// Starts a new session, sending the prompt `--from` left for it first.
    fn start_new_session(&mut self) {
        if let Some(text) = self.start_prompt.take() {
            self.t.queue.insert(0, Prompt { text, ..Prompt::default() });
        }
        let cwd = self.cwd();
        let sent = self.client().map(|c| c.new_session(&cwd));
        self.check(sent);
    }

    /// Looks for the other harnesses' sessions, off the surface's thread.
    fn discover(&self) {
        let Some(others) = self.others.clone() else { return };
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            if tx.send(Command::Discovered(others.finder.sessions())).is_ok()
                && let Some(waker) = &waker
            {
                waker.wake();
            }
        });
    }

    /// Adds what the transcripts say to the picker, once the agent has listed
    /// its own sessions: the model each last used, and the sessions of the
    /// other harnesses in this workspace.
    fn merge_discovered(&mut self) {
        let harness = self.info.harness.clone();
        let mut places = vec![self.cwd()];
        places.extend(self.workspace.as_ref().map(|w| crate::paths::container_path(&w.to_string_lossy())));
        places.retain(|p| !p.is_empty());
        let Some(picker) = self.t.picker.as_mut().filter(|p| !p.loading) else { return };
        for entry in picker.sessions.iter_mut().filter(|s| s.harness.is_none() && s.model.is_none()) {
            entry.model = self
                .discovered
                .iter()
                .find(|d| d.kind.harness() == harness && d.id == entry.id)
                .and_then(|d| d.model.clone());
        }
        for found in &self.discovered {
            let kind = found.kind.harness();
            let listed = picker.sessions.iter().any(|s| s.id == found.id && s.harness.as_deref() == Some(kind));
            if kind == harness || listed || !places.iter().any(|p| found.in_workspace(p)) {
                continue;
            }
            picker.sessions.push(SessionEntry {
                id: found.id.clone(),
                title: found.title.clone(),
                cwd: found.cwd.clone(),
                updated: Some(crate::transcript::iso(found.updated)),
                model: found.model.clone(),
                harness: Some(kind.to_string()),
            });
        }
        picker.sort_newest_first();
    }

    /// The transcript behind another harness's session in the picker.
    fn found(&self, session: &SessionEntry) -> Option<crate::transcript::Session> {
        let harness = session.harness.as_deref()?;
        self.discovered.iter().find(|d| d.kind.harness() == harness && d.id == session.id).cloned()
    }

    /// Continues another harness's session in this agent: a new session that
    /// starts by reading its transcript, as `--from` does.
    fn carry(&mut self, session: &SessionEntry) {
        let staged = match (self.found(session), &self.others) {
            (Some(found), Some(others)) => crate::transcript::stage(&found, &others.runtime, &others.sandbox_home)
                .map(|prompt| (found.label(), prompt))
                .map_err(|err| format!("{err:#}")),
            _ => Err("sand no longer finds that session's transcript".to_string()),
        };
        match staged {
            Ok((label, prompt)) => {
                self.t.picker = None;
                self.t.reset_conversation();
                self.t.entries.push(Entry::Notice(format!("Continuing {label} here, from its transcript")));
                self.session = None;
                self.t.turn = Turn::Starting;
                self.start_prompt = Some(prompt);
                self.start_new_session();
            }
            Err(err) => {
                if let Some(picker) = self.t.picker.as_mut() {
                    picker.error = Some(err);
                }
            }
        }
    }

    /// Continues another harness's session in that harness: the chat ends and
    /// sand starts again with it, in its sandbox, resuming the session.
    fn switch(&mut self, session: &SessionEntry) {
        let Some(found) = self.found(session) else {
            if let Some(picker) = self.t.picker.as_mut() {
                picker.error = Some("sand no longer finds that session's transcript".to_string());
            }
            return;
        };
        super::request_switch(super::Switch {
            harness: found.kind.harness().to_string(),
            sandbox: found.sandbox.clone(),
            session: found.id.clone(),
            workspace: self.workspace.clone(),
        });
        self.t.picker = None;
        self.quit();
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
                self.t.queue.push(prompt);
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
        self.t.notes.clear();
        self.t.prompt(&prompt, Instant::now());
        let sent = self.client().map(|c| c.prompt(&session, &prompt));
        self.check(sent);
    }

    fn submit(&mut self) {
        if (self.composer.is_empty() && self.composer.images.is_empty()) || self.t.turn == Turn::Exited {
            return;
        }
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
        thread::spawn(move || {
            let _ = tx.send(Command::Pasted(super::clipboard::read()));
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
        } else if key.is("enter") {
            if let Some(session) = picker.chosen().cloned() {
                self.resume(session);
            }
        } else if key.is("tab") {
            if let Some(session) = picker.chosen().filter(|s| s.harness.is_some()).cloned() {
                self.switch(&session);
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
            self.t.model_menu = None;
            return;
        }
        if self.t.model_menu.is_some() {
            return;
        }
        let (choices, current) = self.t.choices(Setting::Model);
        let active = choices.iter().position(|c| Some(c.id.as_str()) == current).unwrap_or(0);
        self.t.model_menu = Some(ModelMenu { query: String::new(), active });
    }

    /// The keys while the model menu is open: typing searches, the arrows
    /// move the highlight, Enter picks it and Escape closes.
    fn model_menu_key(&mut self, key: &Key) {
        let matches = self.t.model_matches();
        let count = matches.len();
        if key.is("enter") || key.is("tab") {
            let active = self.t.model_menu.as_ref().map_or(0, |menu| menu.active);
            let picked = matches.get(active.min(count.saturating_sub(1))).map(|m| m.id.clone());
            self.t.model_menu = None;
            if let Some(value) = picked {
                self.pick(Setting::Model, &value);
            }
            return;
        }
        let Some(menu) = self.t.model_menu.as_mut() else { return };
        if key.is("escape") || key.is("ctrl+c") {
            self.t.model_menu = None;
        } else if key.is("up") && count > 0 {
            menu.active = (menu.active + count - 1) % count;
        } else if key.is("down") && count > 0 {
            menu.active = (menu.active + 1) % count;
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
        if let Some(permission) = self.t.permission.take() {
            let sent = self.client().map(|c| c.permit(permission.request, None));
            self.check(sent);
        }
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
        if !matches!(msg, Msg::ModelMenu(_) | Msg::Pick(Setting::Effort, _) | Msg::Edit { .. }) {
            self.t.model_menu = None;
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
            Msg::Answer(approval) => self.answer(approval),
            Msg::AnswerOption(index) => {
                if let Some((id, option)) = self.t.answer_option(index) {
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
            Msg::Complete(index) => self.accept(index, true),
            Msg::Session(item) => {
                if let Some((_, session)) = self.picked(&item) {
                    self.resume(session);
                }
            }
            Msg::HoverSession(item) => {
                if let Some((row, _)) = self.picked(&item)
                    && let Some(picker) = self.t.picker.as_mut()
                {
                    picker.selected = row;
                }
            }
            Msg::ResumeChosen => {
                if let Some(session) = self.t.picker.as_ref().and_then(SessionPicker::chosen).cloned() {
                    self.resume(session);
                }
            }
            Msg::SwitchChosen => {
                if let Some(session) = self.t.picker.as_ref().and_then(SessionPicker::chosen).cloned() {
                    self.switch(&session);
                }
            }
            Msg::ClosePicker => self.t.picker = None,
            Msg::Edit { from, to, text, cursor, len } => self.composer.edit(from, to, &text, cursor, len),
            Msg::Undo => self.composer.undo(),
            Msg::Unqueue(index) => {
                if index < self.t.queue.len() {
                    self.t.queue.remove(index);
                }
                self.t.queue_paused &= !self.t.queue.is_empty();
            }
            Msg::ForceQueued(index) => {
                if index < self.t.queue.len() {
                    let prompt = self.t.queue.remove(index);
                    self.force(prompt);
                }
            }
            Msg::QueueContinue => {
                self.t.queue_paused = false;
                self.flush_queue();
            }
            Msg::QueueDiscard => {
                self.t.queue.clear();
                self.t.queue_paused = false;
            }
            Msg::DismissNotes => self.t.notes.clear(),
            Msg::DismissAlert => self.composer.dismiss_alert(),
            Msg::DismissFailure if self.t.turn == Turn::Exited => self.quit(),
            Msg::DismissFailure => self.t.failure = None,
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
                if self.t.auto_approve.then_some(self.t.auto_in_pane) == access {
                    return;
                }
                // Kept in the sandbox's record, for its next sessions too.
                match access {
                    Some(in_pane) => crate::network::approve_all(in_pane),
                    None => crate::network::set_auto_approve(false),
                }
                self.t.auto_approve = access.is_some();
                self.t.auto_in_pane = access.unwrap_or(self.t.auto_in_pane);
                let said = match access {
                    Some(true) => AUTO_ON_PANE,
                    Some(false) => AUTO_ON,
                    None => "Host actions ask first again",
                };
                self.t.entries.push(Entry::Notice(said.to_string()));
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
            // By id, so a `remove` that comes twice takes out only its own image.
            Msg::RemoveImage(id) => self.composer.images.retain(|i| i.id != id),
            Msg::PreviewImage(image) => self.t.preview = Some(image),
            Msg::ClosePreview => self.t.preview = None,
            Msg::ShowChanges => self.show_changes(),
            Msg::CloseChanges => self.t.changes = None,
            Msg::AccessMenu(open) => self.t.access = open,
            Msg::EffortMenu(open) => self.t.effort_menu = open,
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
                self.t.model_menu = None;
                match crate::paths::Dirs::discover().and_then(|dirs| Dialog::open(dirs.config_file)) {
                    Ok(dialog) => self.t.settings = Some(dialog),
                    Err(err) => self.composer.refuse(format!("Could not open settings: {err}"), "error"),
                }
            }
            Msg::Settings(_) => {}
            Msg::CloseUsage => self.t.usage = false,
            Msg::Suggest(prompt) => {
                self.composer.set(&prompt);
                self.submit();
            }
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
                        self.msg(Msg::AnswerOption(index))
                    }
                };
            }
            if key.is("escape") {
                return self.answer(Approval::Denied);
            }
        }
        if key.is("escape") {
            if working {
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
        let Some(session) = self.session.clone() else { return };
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
            _ => return,
        };
        self.check(sent);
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
    let text = fs::read_to_string(path?).ok()?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(LOG_TAIL)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::model::{Permission, PermissionOption};

    fn idle() -> Driver {
        let (tx, _) = std::sync::mpsc::channel();
        let mut driver = Driver::new(Info::default(), tx, None);
        driver.t.turn = Turn::Idle;
        driver
    }

    fn ctrl(name: &str) -> Key {
        Key { ctrl: true, ..Key::named(name) }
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
        assert_eq!(d.t.model_matches().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["haiku"]);
        assert!(d.composer.is_empty());
        d.key(&Key::named("backspace"));
        d.key(&Key::named("backspace"));
        assert_eq!(d.t.model_matches().len(), 3);
        // Words match anywhere, in any order.
        for ch in ["5", " ", "s", "o"] {
            d.key(&Key { text: Some(ch.into()), ..Key::named(if ch == " " { "space" } else { ch }) });
        }
        assert_eq!(d.t.model_matches().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["sonnet"]);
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
        d.msg(Msg::Unqueue(0));
        d.msg(Msg::Send(d.composer.draft.clone()));
        assert_eq!(d.t.queue.last().map(|p| p.text.as_str()), Some("one\ntwo\nthree\nfour"));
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
        d.msg(Msg::QueueContinue);
        assert!(d.t.queue.is_empty() && d.t.turn == Turn::Working);

        // At most eight wait; the ninth stays in the composer.
        for i in 0..8 {
            type_and_send(&mut d, &format!("q{i}"));
        }
        type_and_send(&mut d, "one too many");
        assert_eq!((d.t.queue.len(), d.composer.draft.as_str()), (QUEUE, "one too many"));
        d.msg(Msg::Unqueue(0));
        assert_eq!(d.t.queue[0].text, "q1");
        d.msg(Msg::QueueDiscard);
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
        crate::network::set_auto_approve(false);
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
        let activity = crate::activity::Activity { today: 7, days: vec![] };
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
        d.msg(Msg::ForceQueued(1));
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
            cwd: Some("/w".into()),
            title: Some("fix the login".into()),
            model: Some("astra".into()),
            updated: 1_797_851_710,
            path: file,
            sandbox: Some("codex-w".into()),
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
        d.response(Call::ListSessions, Ok(listed), Instant::now());
        let mut mine = codex_session(dir);
        mine.kind = crate::transcript::Kind::Claude;
        mine.id = "C1".into();
        mine.model = Some("claude-opus-5-5".into());
        let mut elsewhere = codex_session(dir);
        elsewhere.id = "other-dir".into();
        elsewhere.cwd = Some("/elsewhere".into());
        d.command(Command::Discovered(vec![codex_session(dir), mine, elsewhere]));
        d
    }

    #[test]
    fn the_picker_lists_other_harnesses_sessions_with_their_models() {
        let dir = tempfile::tempdir().unwrap();
        let d = with_others(dir.path());
        let picker = d.t.picker.as_ref().unwrap();
        let rows: Vec<(&str, Option<&str>, Option<&str>)> =
            picker.sessions.iter().map(|s| (s.id.as_str(), s.harness.as_deref(), s.model.as_deref())).collect();
        assert_eq!(rows, [("0199-codex", Some("codex"), Some("astra")), ("C1", None, Some("claude-opus-5-5"))]);
    }

    #[test]
    fn another_harnesss_session_continues_here_from_its_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.key(&Key::named("enter"));
        assert!(d.t.picker.is_none());
        assert_eq!((d.session.as_deref(), d.t.turn), (None, Turn::Starting));
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(t)) if t.contains("Codex session 0199-cod")));
        let prompt = &d.t.queue[0].text;
        assert!(prompt.contains("/home/agent/.sand/transcripts/codex-0199-codex.md"), "{prompt}");
        assert!(
            fs::read_to_string(dir.path().join("runtime/transcripts/codex-0199-codex.md"))
                .unwrap()
                .contains("fix the login")
        );
    }

    #[test]
    fn tab_switches_to_the_sessions_own_harness() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = with_others(dir.path());
        d.key(&Key::named("tab"));
        assert!(d.quit && d.t.picker.is_none());
        let switch = super::super::switch_requested().unwrap();
        assert_eq!(
            switch,
            super::super::Switch {
                harness: "codex".into(),
                sandbox: Some("codex-w".into()),
                session: "0199-codex".into(),
                workspace: Some(PathBuf::from("/w")),
            }
        );
        // This harness's own session has nothing to switch to.
        let mut d = with_others(dir.path());
        d.key(&Key::named("down"));
        d.key(&Key::named("tab"));
        assert!(!d.quit && super::super::switch_requested().is_none());
    }

    #[test]
    fn from_resumes_its_own_harnesss_session_or_falls_back_to_the_transcript() {
        let caps = |load: bool| serde_json::json!({"agentCapabilities": {"loadSession": load}});
        let start = || {
            let mut d = idle();
            d.t.turn = Turn::Starting;
            d.start_resume = Some(("S7".into(), Some("Fix the login".into())));
            d.start_prompt = Some("read the transcript".into());
            d
        };
        let mut d = start();
        d.response(Call::Initialize, Ok(caps(true)), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.resuming.as_deref()), (Some("S7"), Some("Fix the login")));
        assert!(d.t.queue.is_empty(), "resuming sends no prompt");
        // It could not be resumed: a new session, from the transcript.
        d.response(Call::LoadSession, Err("gone".into()), Instant::now());
        assert_eq!((d.session.as_deref(), d.t.turn), (None, Turn::Starting));
        assert_eq!(d.t.queue[0].text, "read the transcript");

        let mut d = start();
        d.response(Call::Initialize, Ok(caps(false)), Instant::now());
        assert!(d.t.resuming.is_none() && d.t.queue[0].text == "read the transcript", "an agent that cannot load");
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
            request: serde_json::json!(1),
            tool: "rm".into(),
            options: vec![option("a"), option("b")],
            selected: 0,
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
