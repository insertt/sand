//! Prepare a second ACP connection off the surface thread. Only a successful
//! setup response for the requested model commits a switch.
use super::super::model::ConfigOption;
use super::*;
use anyhow::{Context, bail, ensure};
use serde_json::json;

/// An update that came during setup, and the session it is of.
type Sent = (Option<String>, Value);

impl Agent {
    pub(super) fn spawn(spec: &ChatSpec, waker: Option<Waker>) -> Result<Self> {
        if let Some(dir) = spec.log.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut child = spec.sbx.spawn_piped(spec.launch.clone(), File::create(&spec.log)?)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().expect("piped");
        client::read(BufReader::new(stdout), spec.paths.clone(), tx, move || {
            if let Some(waker) = &waker {
                waker.wake();
            }
        });
        let mut client = Client::new(Box::new(child.stdin.take().expect("piped")), spec.paths.clone());
        client.servers = spec.servers.clone();
        client.mod_tools = spec.profile.shipped_mod().is_some();
        Ok(Self { client, rx, child: Some(child), log: Some(spec.log.clone()), cwd: spec.cwd.clone(), open: true })
    }

    /// The candidate is never allowed to run tools while it is being probed.
    fn wait(&mut self, expected: Call, updates: &mut Vec<Sent>) -> Result<Value> {
        self.answer(expected, updates)?.map_err(anyhow::Error::msg)
    }

    /// The agent's answer, which can be an error; `Err` when it gave none.
    fn answer(&mut self, expected: Call, updates: &mut Vec<Sent>) -> Result<Result<Value, String>> {
        let end = Instant::now() + Duration::from_secs(90);
        loop {
            let timeout = end.checked_duration_since(Instant::now()).context("adapter timed out")?;
            match self.rx.recv_timeout(timeout).context("waiting for adapter setup")? {
                Incoming::Response { id, result } if self.client.call(id) == Some(expected) => {
                    return Ok(result);
                }
                Incoming::Update(session, update) => updates.push((session, update)),
                // Reported again with every turn.
                Incoming::Servers(..) => {}
                Incoming::Closed => bail!("adapter exited during setup"),
                Incoming::Permission { id, .. } => self.client.permit(id, None)?,
                Incoming::Unsupported { id, method } => self.client.respond_unsupported(id, &method)?,
                Incoming::Response { .. } => {}
            }
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Dropping the client's stdin requests shutdown. Reap off the UI thread.
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || finish(&mut child));
        }
    }
}

pub struct Candidate {
    agent: Agent,
    spec: ChatSpec,
    info: Info,
    init: Value,
    session: Value,
    updates: Vec<Sent>,
}

/// A session opened in its own harness, to take the place of the chat.
pub struct Reopened {
    candidate: Box<Candidate>,
    found: History,
    /// What the agent itself does not replay.
    items: Vec<transcript::Item>,
    how: Opened,
}

enum Opened {
    /// Its agent has it, and goes on in it.
    Itself,
    /// A new session, which has its transcript: it is of another sandbox or
    /// the host, or its agent refused to open it, saying why.
    Carried { refused: Option<String> },
}

struct Target {
    harness: String,
    workspace: PathBuf,
    name: Option<String>,
    mode: crate::mounts::Mode,
    waker: Option<Waker>,
}

impl Target {
    fn connect(self, existing_only: bool) -> Result<(Box<Candidate>, ConfigOption)> {
        let mut candidate = self.start(existing_only)?;
        ensure!(
            !candidate.init["agentCapabilities"]["sessionCapabilities"]["options"].is_null(),
            "{} does not support session/options. Update its ACP adapter.",
            candidate.info.product
        );
        let options = candidate.options()?;
        Ok((candidate, options))
    }

    /// Sets the sandbox up and starts its agent, without a session yet.
    fn start(self, existing_only: bool) -> Result<Box<Candidate>> {
        // Never the sandboxes of whoever runs the tests.
        if cfg!(test) {
            bail!("no sandboxes in tests");
        }
        let (info, spec) =
            crate::session::prepare_native(&self.harness, &self.workspace, self.name, self.mode, existing_only)?;
        let mut agent = Agent::spawn(&spec, self.waker)?;
        agent.client.initialize()?;
        let init = agent.wait(Call::Initialize, &mut Vec::new())?;
        agent.client.learn(&init);
        Ok(Box::new(Candidate { agent, spec, info, init, session: Value::Null, updates: Vec::new() }))
    }
}

impl Candidate {
    fn options(&mut self) -> Result<ConfigOption> {
        self.agent.client.request(Call::Options, json!({"cwd":self.spec.cwd}))?;
        let result = self.agent.wait(Call::Options, &mut Vec::new())?;
        let mut t = Transcript::default();
        t.set_options(&result["configOptions"]);
        t.option(Setting::Model).filter(|o| !o.choices.is_empty()).cloned().context("the adapter offered no models")
    }

    fn open(mut self: Box<Self>, options: ConfigOption, model: &str, source: Option<History>) -> Result<Box<Self>> {
        ensure!(options.choices.iter().any(|c| c.id == model), "model {model} is no longer available");
        if let Some(history) = source {
            ensure!(self.agent.client.system_prompt, "the adapter cannot receive background context");
            let others = self.spec.others.as_ref().context("missing conversation history")?;
            self.agent.client.history = Some(transcript::stage(&history, &others.runtime, &others.sandbox_home)?);
            self.spec.from = Some(history);
        }
        self.agent.client.new_with_model(&self.spec.cwd, &options.id, model)?;
        self.session = self.agent.wait(Call::NewSession, &mut self.updates)?;
        let id = self.session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("the adapter returned no session ID")?;
        let mut t = Transcript::default();
        t.set_options(&self.session["configOptions"]);
        t.set_models(&self.session["models"]);
        ensure!(t.choices(Setting::Model).1 == Some(model), "the adapter did not select {model}");
        // The current agent must remain usable if we cannot persist the
        // new session's identity. No follow-up has been sent yet.
        if let (Some(parent), Some(others)) = (&self.spec.from, &self.spec.others) {
            others.finder.link(&self.spec.sandbox, &format!("{}:{id}", self.info.harness), parent)?;
        }
        Ok(self)
    }
}

impl Candidate {
    /// Opens `found` with its own agent, collecting what that replays. An
    /// error leaves the chat it was to replace as it is.
    fn reopen(mut self: Box<Self>, found: History) -> Result<Box<Reopened>> {
        let caps = &self.init["agentCapabilities"];
        let can_load = caps["loadSession"].as_bool().unwrap_or(false);
        let can_resume = !caps["sessionCapabilities"]["resume"].is_null();
        if !is_local(&found, &self.info) || !(can_load || can_resume) {
            return self.carry(found, None);
        }
        let (history, items) = stage_before(&found, self.spec.others.as_ref(), can_load)?;
        self.agent.client.history = history;
        let cwd = found.cwd.as_deref().unwrap_or(&self.spec.cwd);
        self.agent.client.open_session(&found.id, cwd, can_load)?;
        let call = if can_load { Call::LoadSession } else { Call::ResumeSession };
        match self.agent.answer(call, &mut self.updates)? {
            Ok(answer) => self.session = answer,
            Err(refused) => {
                self.updates.clear();
                return self.carry(found, Some(refused));
            }
        }
        self.restore(&found.id, last_settings(self.spec.others.as_ref(), &found))?;
        Ok(Box::new(Reopened { candidate: self, found, items, how: Opened::Itself }))
    }

    /// Goes on with `found` in a new session, from its transcript.
    fn carry(mut self: Box<Self>, found: History, refused: Option<String>) -> Result<Box<Reopened>> {
        let product = &self.info.product;
        ensure!(
            self.agent.client.system_prompt,
            "{}{product} cannot receive background context. Update its ACP adapter.",
            refused.as_ref().map(|e| format!("{e}. ")).unwrap_or_default()
        );
        let others = self.spec.others.as_ref().context("missing conversation history")?;
        let (note, items) = transcript::stage_items(&found, &others.runtime, &others.sandbox_home)?;
        self.agent.client.history = Some(note);
        self.agent.client.new_session(&self.spec.cwd)?;
        self.session = self.agent.wait(Call::NewSession, &mut self.updates)?;
        let id = self.session["sessionId"].as_str().filter(|id| !id.is_empty());
        let id = id.context("the adapter returned no session ID")?.to_string();
        let used = found.last_used();
        if used.kind.harness() == self.info.harness {
            self.restore(&id, last_settings(self.spec.others.as_ref(), used))?;
        }
        if let Some(others) = &self.spec.others {
            others.finder.link(&self.spec.sandbox, &format!("{}:{id}", self.info.harness), &found)?;
        }
        Ok(Box::new(Reopened { candidate: self, found, items, how: Opened::Carried { refused } }))
    }

    /// Sets the model and effort the conversation last ran with, as
    /// `Driver::restore_settings` does, so that it is ready once on screen:
    /// what the agent said of `session` then has them. What cannot be set is
    /// left for the driver, which tells the person.
    fn restore(&mut self, session: &str, wanted: Settings) -> Result<()> {
        let answer = &mut self.session;
        for (setting, value) in [(Setting::Model, wanted.model), (Setting::Effort, wanted.effort)] {
            // The efforts on offer depend on the model: each starts from what the last one left.
            let mut t = Transcript::default();
            t.set_models(&answer["models"]);
            t.set_options(&answer["configOptions"]);
            let Some(id) = value.and_then(|v| choice_for(&t, setting, &v)) else { continue };
            if t.choices(setting).1 == Some(&id) {
                continue;
            }
            if let Some(option) = t.option(setting) {
                self.agent.client.set_config(session, &option.id, &id)?;
                if let Ok(mut set) = self.agent.answer(Call::SetConfig, &mut self.updates)?
                    && set["configOptions"].is_array()
                {
                    answer["configOptions"] = set["configOptions"].take();
                }
            } else if setting == Setting::Model {
                self.agent.client.set_model(session, &id)?;
                if self.agent.answer(Call::SetModel, &mut self.updates)?.is_ok() {
                    answer["models"]["currentModelId"] = id.into();
                }
            }
        }
        Ok(())
    }
}

impl Driver {
    fn target(&self) -> Option<Target> {
        Some(Target {
            harness: self.t.other_harness.clone()?,
            workspace: self.workspace.clone()?,
            name: self.other_sandbox.clone(),
            mode: self.mount_mode,
            waker: self.waker.clone(),
        })
    }

    pub(super) fn background(&self, task: impl FnOnce() -> Command + Send + 'static) {
        let (tx, waker) = (self.commands.clone(), self.waker.clone());
        thread::spawn(move || {
            if tx.send(task()).is_ok()
                && let Some(waker) = waker
            {
                waker.wake();
            }
        });
    }

    pub(super) fn preview_models(&mut self, explicit: bool) {
        if self.t.loading_models {
            return;
        }
        let Some(target) = self.target() else { return };
        let product = crate::tern::product_name(&target.harness);
        // Opening the menu alone must not create another sandbox.
        let exists = crate::paths::Dirs::discover().is_ok_and(|dirs| {
            let name = target
                .name
                .clone()
                .or_else(|| crate::state::default_name(&dirs, &target.harness, &target.workspace).ok());
            name.is_some_and(|n| dirs.state_file(&n).is_file())
        });
        self.t.loading_models = explicit || exists;
        let action = if self.t.loading_models { "Loading" } else { "Load" };
        self.t.other_models =
            vec![Choice { id: String::new(), name: format!("{action} {product} models…"), description: None }];
        if self.t.loading_models {
            self.background(move || {
                let result = target.connect(!explicit);
                Command::Models(result.map_err(|e| format!("{e:#}")))
            });
        }
    }

    pub(super) fn catalog(&mut self, result: Result<(Box<Candidate>, ConfigOption), String>) {
        self.t.loading_models = false;
        match result {
            Ok((candidate, options)) => {
                self.t.other_models = options.choices.clone();
                if self.t.model_menu.is_some() {
                    self.preview_agent = Some((candidate, options));
                }
            }
            Err(e) => {
                if let Some(row) = self.t.other_models.first_mut() {
                    row.name = format!(
                        "Retry loading {} models",
                        crate::tern::product_name(self.t.other_harness.as_deref().unwrap_or_default())
                    );
                    row.description = Some(e.clone());
                }
                if self.t.model_menu.is_some() {
                    self.composer.refuse(e, "error");
                }
            }
        }
    }

    pub(super) fn pick_other(&mut self, id: &str) {
        if id.is_empty() {
            return self.preview_models(true);
        }
        if !matches!(self.t.turn, Turn::Working | Turn::Idle) {
            return;
        }
        // A favourite can be picked before the other agent has listed its models.
        let rows = self.t.model_matches(&self.info.harness);
        let listed = self.t.other_models.iter().find(|c| c.id == id).cloned();
        let Some(choice) = listed.or_else(|| rows.into_iter().find(|r| r.other && r.choice.id == id).map(|r| r.choice))
        else {
            return;
        };
        self.t.model_menu = None;
        self.t.next_model = Some(choice);
        if self.t.turn == Turn::Idle {
            self.begin_switch();
        }
    }

    pub(super) fn begin_switch(&mut self) {
        // A message forced past the turn waits at the queue's head, whether the switch starts or fails.
        if let Some(forced) = self.forced.take() {
            self.t.queue_mut().insert(0, forced);
        }
        let (Some(model), Some(target), Some(others)) = (self.t.next_model.clone(), self.target(), self.others.clone())
        else {
            return self.switched(Err("No workspace available for switching models".into()));
        };
        self.t.turn = Turn::Starting;
        let preview = self.preview_agent.take();
        let current = self.session.clone();
        let harness = self.info.harness.clone();
        let fallback = self.source.clone().filter(|_| !self.sent_here);
        let title = self.provider_title.clone();
        let has_turn = self.source.is_some() || self.t.entries.iter().any(|e| matches!(e, Entry::User(..)));
        self.background(move || {
            let result = (|| -> Result<_> {
                let (candidate, options) = match preview {
                    Some(preview) => preview,
                    None => target.connect(false)?,
                };
                let source = if has_turn {
                    let key = format!("{harness}:{}", current.as_deref().unwrap_or_default());
                    let mut found = others
                        .finder
                        .sessions()
                        .into_iter()
                        .find(|s| s.key() == key)
                        .or(fallback)
                        .context("the current transcript has not been saved yet. Try again shortly")?;
                    if found.earlier.is_empty() && found.key() == key && title.is_some() {
                        found.title = title;
                    }
                    Some(found)
                } else {
                    None
                };
                candidate.open(options, &model.id, source)
            })();
            Command::Switched(result.map_err(|e| format!("{e:#}")))
        });
    }

    /// Connects the harness `found` was last used with, and opens it there.
    pub(super) fn begin_reopen(&mut self, found: History) {
        let used = found.last_used();
        let (harness, name) = (used.kind.harness().to_string(), used.sandbox.clone());
        let hint = format!("no project directory to open it in. Run `sand {harness} --from {}`", used.key());
        let (workspace, mode, waker) = (self.workspace.clone(), self.mount_mode, self.waker.clone());
        self.background(move || {
            let result = (|| {
                // The sandbox can hold a directory above this workspace: it is opened as it is.
                let saved = match &name {
                    Some(name) => crate::state::load(&crate::paths::Dirs::discover()?, name)?,
                    None => None,
                };
                let primary = saved.and_then(|s| s.mounts.primary);
                let (workspace, mode) = match primary {
                    Some(mount) => (mount.path, mount.mode),
                    None => (workspace.context(hint)?, mode),
                };
                Target { harness, workspace, name, mode, waker }.start(false)?.reopen(found)
            })();
            Command::Reopened(result.map_err(|e| format!("{e:#}")))
        });
    }

    /// The session is open in its harness: it takes the place of this chat, all at once.
    pub(super) fn reopened(&mut self, result: Result<Box<Reopened>, String>) {
        let Reopened { candidate, found, items, how } = match result {
            Ok(reopened) => *reopened,
            Err(err) => {
                self.reopening = false;
                self.t.resuming = None;
                self.t.turn = Turn::Idle;
                self.pause_queue();
                self.composer.refuse(format!("Could not resume that session: {err}"), "error");
                return;
            }
        };
        let access = self.host_access();
        let (answer, updates) = self.adopt(*candidate);
        self.reopening = false;
        self.session = None;
        match &how {
            Opened::Itself => {
                let entry = entry_of(&found);
                self.source = Some(found);
                self.opening(&entry);
            }
            Opened::Carried { .. } => {
                let used = found.last_used();
                self.restore =
                    (used.kind.harness() == self.info.harness).then(|| last_settings(self.others.as_ref(), used));
                self.source = Some(found);
                self.t.reset_conversation();
                self.t.resuming = None;
                self.session = answer["sessionId"].as_str().map(String::from);
            }
        }
        self.t.replay(items);
        if let Opened::Carried { refused: Some(err) } = &how {
            let product = &self.info.product;
            self.t.entries.push(Entry::Notice(format!(
                "{product} could not resume the session ({err}); it goes on from its transcript"
            )));
        }
        for (session, update) in updates {
            self.route(session.as_deref(), &update, Instant::now());
        }
        if matches!(how, Opened::Itself) {
            self.resumed();
        }
        // Below the history, and above a queued message, which `ready` sends.
        self.tell_host_access(access);
        self.ready(&answer);
    }

    pub(super) fn switched(&mut self, result: Result<Box<Candidate>, String>) {
        let candidate = match result {
            Ok(candidate) => candidate,
            Err(err) => {
                self.t.next_model = None;
                self.t.turn = Turn::Idle;
                self.pause_queue();
                self.t.other_models.clear();
                self.composer.refuse(format!("Could not switch models: {err}"), "error");
                return;
            }
        };
        let access = self.host_access();
        let (session, updates) = self.adopt(*candidate);
        self.t.next_model = None;
        self.session = session["sessionId"].as_str().map(String::from);
        for (session, update) in updates {
            self.route(session.as_deref(), &update, Instant::now());
        }
        self.tell_host_access(access);
        self.ready(&session);
    }

    /// Replaces the agent and its sandbox with the candidate's, keeping what
    /// is the person's: the conversation on screen, the draft and the queue.
    fn adopt(&mut self, candidate: Candidate) -> (Value, Vec<Sent>) {
        let Candidate { agent, spec, mut info, init, session, updates } = candidate;
        self.moved = true;
        self.stop_probes.store(true, Ordering::Relaxed);
        self.stop_probes = Arc::new(AtomicBool::new(false));
        self.agent.take();
        self.confirm_replies.clear();
        self.t.confirms.clear();
        // The old sandbox's keep-alive stops off the surface's thread.
        if let Some(services) = self.services.take() {
            services.retire();
        }
        super::super::retire_services();
        self.approvals = None;
        self.agent_notes.clear();
        self.t.reset_provider();
        self.t.limits = None;
        // Which of them is in use changes with the agent.
        self.t.accounts.clear();
        self.t.last_session = None;
        self.t.forget_context();
        self.t.cost = None;
        self.t.commands.clear();
        self.t.plan.clear();
        self.t.other_models = self.t.choices(Setting::Model).0.to_vec();
        self.t.models.clear();
        self.t.options.clear();
        self.t.model = None;
        self.t.mode = None;
        self.t.modes.clear();
        self.asked_mode = None;
        self.asked_model = None;
        self.restore = None;
        self.restoring = false;
        self.remembered = None;
        // A worktree may have been opened in a parent repository's sandbox.
        // Only pin a sandbox name when its primary mount is this workspace.
        self.other_sandbox = (self.workspace == self.info.workspace_dir).then(|| self.info.sandbox.clone());
        info.tern_chips = self.info.tern_chips;
        info.checkout_shown = self.info.checkout_shown;
        info.git = self.info.git.take();
        self.provider_title = None;
        self.sent_here = false;
        self.discovered.clear();
        self.above_listed = None;
        self.t.above = None;
        self.info = info;
        self.activate(spec);
        self.agent = Some(agent);
        self.capabilities(&init);
        // File mentions queued before the switch must resolve against this
        // sandbox's mounts, just like drafts submitted after the switch.
        if let Some(root) = &self.workspace {
            for prompt in &mut self.t.queue {
                prompt.links = files::links(&prompt.text, root, &self.mounts);
            }
        }
        (session, updates)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::HostAccess;
    use super::*;
    use crate::{config::Config, harness::Profile, native::Others, paths::Dirs, session::Services};

    fn driver() -> Driver {
        let (tx, _) = std::sync::mpsc::channel();
        let info = Info { harness: "claude".into(), sandbox: "one".into(), ..Default::default() };
        let mut d = Driver::new(info, tx, None);
        d.session = Some("original".into());
        d.t.turn = Turn::Idle;
        d.t.other_harness = Some("codex".into());
        d.t.other_models = vec![Choice { id: "gpt".into(), name: "GPT".into(), description: None }];
        d.t.set_models(&json!({"availableModels":[{"modelId":"opus","name":"Opus"}],"currentModelId":"opus"}));
        d
    }

    #[test]
    fn selection_during_a_turn_waits_and_a_failed_switch_preserves_the_queue() {
        let mut d = driver();
        d.send(Prompt::text("Current message"));
        d.composer.set("Unsent draft");
        d.open_model_menu(true);
        d.model_menu_key(&Key::named("right"));
        d.model_menu_key(&Key::named("enter"));
        assert_eq!(d.t.turn, Turn::Working);
        assert_eq!(d.t.next_model.as_ref().unwrap().id, "gpt");
        assert_eq!(d.t.model_name(), Some("Opus"));
        d.send(Prompt::text("Follow-up"));
        // No target workspace is available, so the switch will fail when the response ends.
        d.response(Call::Prompt, Ok(json!({"stopReason":"end_turn"})), Instant::now());
        assert_eq!(d.session.as_deref(), Some("original"));
        assert!(d.t.next_model.is_none() && d.t.queue_paused);
        assert_eq!(d.t.queue, [Prompt::text("Follow-up")]);
        assert_eq!(d.composer.draft, "Unsent draft");
        assert!(d.composer.alert().unwrap().text.contains("Could not switch"));
    }

    fn candidate(dir: &Path, chosen: &str) -> Candidate {
        let config = Config::default();
        let dirs = Dirs { data: dir.into(), home: dir.into(), config_file: dir.join("config.toml") };
        let spec = ChatSpec {
            sbx: Sbx::with_bin("unused"),
            launch: vec![],
            context: None,
            shell: vec![],
            log: dir.join("log"),
            paths: None,
            cwd: "/w".into(),
            profile: Profile::resolve("codex", &config).unwrap(),
            sandbox: "two".into(),
            mcp: vec![],
            servers: json!([]),
            workspace: None,
            mode: crate::mounts::Mode::Rw,
            mounts: Arc::new(Vec::new),
            activate: Box::new(|| Services { usage_poke: None, activity_ask: None, finish: None, release: None }),
            from: None,
            exact: false,
            others: Some(Others {
                finder: transcript::Finder::new(&dirs, &config),
                runtime: dirs.runtime_dir("two"),
                sandbox_home: "/home/agent".into(),
            }),
        };
        let mut client = Client::new(Box::new(File::create(dir.join("wire")).unwrap()), None);
        client.system_prompt = true;
        let (tx, rx) = std::sync::mpsc::channel();
        let options =
            json!([{"id":"model","category":"model","currentValue":chosen,"options":[{"value":"gpt","name":"GPT"}]}]);
        for (id, result) in
            [(1, json!({"configOptions":options})), (2, json!({"sessionId":"second","configOptions":options}))]
        {
            tx.send(Incoming::Response { id, result: Ok(result) }).unwrap();
        }
        let agent = Agent { client, rx, child: None, log: None, cwd: "/w".into(), open: true };
        let info = Info { harness: "codex".into(), sandbox: "two".into(), ..Default::default() };
        Candidate {
            agent,
            spec,
            info,
            init: json!({"agentCapabilities":{"sessionCapabilities":{"systemPrompt":{}}}}),
            session: Value::Null,
            updates: vec![],
        }
    }

    #[test]
    fn a_rejected_initial_model_does_not_replace_the_active_connection() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = driver();
        let mut candidate = Box::new(candidate(dir.path(), "other"));
        let options = candidate.options().unwrap();
        let result = candidate.open(options, "gpt", None);
        assert!(result.is_err());
        d.switched(result.map_err(|e| e.to_string()));
        assert_eq!(d.t.model_name(), Some("Opus"));
        assert_eq!(d.info.sandbox, "one");
    }

    #[test]
    fn a_queued_switch_waits_for_the_answer_then_sends_the_followup_to_the_new_agent() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let mut d = driver();
        let mut candidate = Box::new(candidate(dir.path(), "gpt"));
        candidate.spec.workspace = Some(dir.path().into());
        candidate.spec.profile.api_check_url = None;
        d.others = candidate.spec.others.clone();
        d.workspace = candidate.spec.workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        d.commands = tx;
        d.send(Prompt::text("Question"));
        d.open_model_menu(true);
        let options = candidate.options().unwrap();
        d.command(Command::Models(Ok((candidate, options))));
        d.msg(Msg::OtherModel("gpt".into()));
        d.send(Prompt::text("Follow-up"));
        d.composer.set("Unsent draft");
        d.composer.images.push(Image {
            id: 1,
            data: Arc::new(vec![1]),
            mime: "image/png".into(),
            name: "test.png".into(),
            dims: None,
            blob: None,
        });
        let wire = || fs::read_to_string(dir.path().join("wire")).unwrap();
        assert_eq!(wire().lines().count(), 1);
        assert_eq!(d.t.turn, Turn::Working);
        let file = dir.path().join("sandboxes/one/history/.claude_projects/original.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let user = json!({"type":"user","cwd":"/w","sessionId":"original","message":{"content":"Question"}});
        let answer =
            json!({"type":"assistant","message":{"model":"opus","content":[{"type":"text","text":"Latest reply"}]}});
        fs::write(file, format!("{user}\n{answer}\n")).unwrap();
        d.response(Call::Prompt, Ok(json!({"stopReason":"end_turn"})), Instant::now());
        assert_eq!(d.t.turn, Turn::Starting);
        d.command(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!(d.t.turn, Turn::Working);
        assert!(d.t.queue.is_empty());
        assert_eq!(d.composer.draft, "Unsent draft");
        assert_eq!(d.composer.images[0].name, "test.png");
        let history = dir.path().join("sandboxes/two/runtime/transcripts/claude-original.md");
        assert!(fs::read_to_string(history).unwrap().contains("Latest reply"));
        let lines: Vec<Value> = wire().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2]["method"], "session/prompt");
        assert_eq!(lines[2]["params"], json!({"sessionId":"second","prompt":[{"type":"text","text":"Follow-up"}]}));
    }

    /// A chat in Claude Code, and the Codex session of sandbox `two` it is to open.
    fn with_codex_session(dir: &Path) -> (Driver, Box<Candidate>, History, Sender<Incoming>) {
        let mut d = driver();
        d.workspace = Some(dir.into());
        d.t.entries.push(Entry::User("claude question".into(), Vec::new()));
        d.composer.set("Unsent draft");
        let mut candidate = Box::new(candidate(dir, "gpt"));
        candidate.spec.workspace = Some(dir.into());
        candidate.spec.profile.api_check_url = None;
        candidate.init["agentCapabilities"]["loadSession"] = true.into();
        let (tx, rx) = std::sync::mpsc::channel();
        candidate.agent.rx = rx;
        let file = dir.join("sandboxes/two/history/.codex_sessions/rollout-x.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let line = |kind: &str, payload: Value| json!({"type": kind, "payload": payload}).to_string() + "\n";
        let text = line("session_meta", json!({"id": "theirs", "cwd": "/w"}))
            + &line("turn_context", json!({"model": "gpt", "effort": "high"}))
            + &line("event_msg", json!({"type": "user_message", "message": "codex question"}))
            + &line("event_msg", json!({"type": "agent_message", "message": "codex answer"}));
        fs::write(file, text).unwrap();
        let found = candidate.spec.others.as_ref().unwrap().finder.sessions().remove(0);
        d.t.turn = Turn::Starting;
        d.reopening = true;
        (d, candidate, found, tx)
    }

    #[test]
    fn a_session_opens_in_its_own_harness_behind_the_chat_and_replaces_it_at_once() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        let chunk = |kind: &str, text: &str| {
            let update = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
            tx.send(Incoming::Update(Some("theirs".into()), update)).unwrap();
        };
        chunk("user_message_chunk", "codex question");
        chunk("agent_message_chunk", "codex answer");
        let options = json!([{"id": "model", "category": "model", "currentValue": "gpt",
                              "options": [{"value": "gpt", "name": "GPT"}]}]);
        tx.send(Incoming::Response { id: 1, result: Ok(json!({"configOptions": options})) }).unwrap();
        let ready = candidate.reopen(found);
        assert!(matches!(d.t.entries.as_slice(), [Entry::User(t, _)] if t == "claude question"), "still on screen");
        d.command(Command::Reopened(ready.map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);

        assert!(!d.quit && !d.reopening && d.t.turn == Turn::Idle);
        assert_eq!((d.info.harness.as_str(), d.session.as_deref()), ("codex", Some("theirs")));
        assert!(matches!(d.t.entries.as_slice(),
            [Entry::User(q, _), Entry::Agent(a), Entry::Resumed(_)] if q == "codex question" && a.text == "codex answer"));
        assert_eq!((d.t.model_name(), d.composer.draft.as_str()), (Some("GPT"), "Unsent draft"));
        let wire = fs::read_to_string(dir.path().join("wire")).unwrap();
        let sent: Value = serde_json::from_str(wire.lines().next().unwrap()).unwrap();
        assert_eq!((wire.lines().count(), &sent["method"]), (1, &json!("session/load")));
        assert_eq!(sent["params"]["sessionId"], "theirs");
        // A restart (onto a new image) goes on there, not where sand was started.
        assert_eq!(
            d.moved_to().unwrap().args(),
            ["codex", "--name", "two", "--resume", "--native", "--from", "codex:theirs"]
        );
    }

    /// What the agent answers: `efforts` come with the model `current`.
    fn configured(current: &str, efforts: &[&str], effort: &str) -> Value {
        let efforts: Vec<Value> = efforts.iter().map(|e| json!({"value": e, "name": e})).collect();
        json!({"configOptions": [
            {"id": "model", "category": "model", "currentValue": current,
             "options": [{"value": "gpt", "name": "GPT"}, {"value": "mini", "name": "Mini"}]},
            {"id": "effort", "category": "thought_level", "currentValue": effort, "options": efforts}]})
    }

    #[test]
    fn a_session_is_back_on_its_model_and_effort_before_it_shows() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        for (id, result) in [
            (1, configured("mini", &["low"], "low")),
            (2, configured("gpt", &["low", "high"], "low")),
            (3, configured("gpt", &["low", "high"], "high")),
        ] {
            tx.send(Incoming::Response { id, result: Ok(result) }).unwrap();
        }
        d.command(Command::Reopened(candidate.reopen(found).map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!(d.t.turn, Turn::Idle, "nothing is left to start");
        assert_eq!((d.t.choices(Setting::Model).1, d.t.choices(Setting::Effort).1), (Some("gpt"), Some("high")));
        let wire = fs::read_to_string(dir.path().join("wire")).unwrap();
        let sent: Vec<Value> = wire.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(sent.len(), 3, "each is set once: {wire}");
        assert_eq!(sent[1]["params"], json!({"sessionId": "theirs", "configId": "model", "value": "gpt"}));
        assert_eq!(sent[2]["params"], json!({"sessionId": "theirs", "configId": "effort", "value": "high"}));
    }

    #[test]
    fn a_session_whose_model_is_refused_or_gone_still_opens_and_says_so() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        tx.send(Incoming::Response { id: 1, result: Ok(configured("mini", &["low"], "low")) }).unwrap();
        tx.send(Incoming::Response { id: 2, result: Err("no".into()) }).unwrap();
        d.command(Command::Reopened(candidate.reopen(found).map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);
        d.response(Call::SetConfig, Err("no".into()), Instant::now());
        assert_eq!((d.t.turn, d.t.model_name()), (Turn::Idle, Some("Mini")));
        assert!(d.composer.alert().is_some_and(|a| a.text.contains("could not be changed")));

        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        let mut answer = configured("mini", &["low"], "low");
        answer["configOptions"][0]["options"].as_array_mut().unwrap().remove(0);
        tx.send(Incoming::Response { id: 1, result: Ok(answer) }).unwrap();
        d.command(Command::Reopened(candidate.reopen(found).map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!(d.t.turn, Turn::Idle);
        assert!(d.t.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.contains("no longer offered"))));
    }

    #[test]
    fn a_session_that_does_not_open_there_leaves_the_chat_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        d.send(Prompt::text("typed meanwhile"));
        tx.send(Incoming::Closed).unwrap();
        let failed = candidate.reopen(found);
        d.command(Command::Reopened(failed.map_err(|e| e.to_string())));
        assert_eq!((d.info.harness.as_str(), d.session.as_deref()), ("claude", Some("original")));
        assert!(matches!(d.t.entries.as_slice(), [Entry::User(t, _)] if t == "claude question"));
        assert!(d.t.turn == Turn::Idle && d.t.resuming.is_none() && !d.reopening && d.moved_to().is_none());
        assert!(d.t.queue_paused && d.t.queue.len() == 1, "it was not meant for this conversation");
        assert!(d.composer.alert().unwrap().text.contains("Could not resume"));
    }

    #[test]
    fn a_session_its_agent_refuses_goes_on_there_from_its_transcript() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, found, tx) = with_codex_session(dir.path());
        tx.send(Incoming::Response { id: 1, result: Err("gone".into()) }).unwrap();
        let mut new = configured("gpt", &["low", "high"], "high");
        new["sessionId"] = "new".into();
        tx.send(Incoming::Response { id: 2, result: Ok(new) }).unwrap();
        let ready = candidate.reopen(found);
        d.command(Command::Reopened(ready.map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!((d.info.harness.as_str(), d.session.as_deref(), d.t.turn), ("codex", Some("new"), Turn::Idle));
        assert!(matches!(&d.t.entries[0], Entry::User(t, _) if t == "codex question"));
        assert!(matches!(d.t.entries.last(), Some(Entry::Notice(n)) if n.contains("gone")));
        assert!(fs::read_to_string(dir.path().join("wire")).unwrap().contains("session/new"));
    }

    #[test]
    fn a_session_from_elsewhere_goes_on_in_a_new_one_that_is_ready_when_it_shows() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut d, candidate, mut found, tx) = with_codex_session(dir.path());
        found.sandbox = None;
        let mut new = configured("mini", &["low"], "low");
        new["sessionId"] = "new".into();
        for (id, result) in [
            (1, new),
            (2, configured("gpt", &["low", "high"], "low")),
            (3, configured("gpt", &["low", "high"], "high")),
        ] {
            tx.send(Incoming::Response { id, result: Ok(result) }).unwrap();
        }
        let ready = candidate.reopen(found);
        assert!(matches!(d.t.entries.as_slice(), [Entry::User(t, _)] if t == "claude question"), "still on screen");
        d.command(Command::Reopened(ready.map_err(|e| e.to_string())));
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!((d.session.as_deref(), d.t.turn), (Some("new"), Turn::Idle), "nothing is left to start");
        assert!(d.t.resuming.is_none() && d.restore.is_none());
        assert!(matches!(d.t.entries.as_slice(),
            [Entry::User(q, _), Entry::Agent(a)] if q == "codex question" && a.text == "codex answer"));
        assert_eq!((d.t.choices(Setting::Model).1, d.t.choices(Setting::Effort).1), (Some("gpt"), Some("high")));
        let wire = fs::read_to_string(dir.path().join("wire")).unwrap();
        assert_eq!(wire.lines().count(), 3, "each is set once: {wire}");
        let links = fs::read_to_string(dir.path().join("sandboxes/two/history/conversations.json")).unwrap();
        assert!(links.contains("codex:new") && links.contains("codex:theirs"), "one conversation: {links}");
    }

    #[test]
    fn switching_preserves_visible_history_and_sends_only_real_messages() {
        let _alone = HostAccess::alone();
        let dir = tempfile::tempdir().unwrap();
        let mut d = driver();
        let mut candidate = Box::new(candidate(dir.path(), "gpt"));
        let file = dir.path().join("sandboxes/one/history/.claude_projects/original.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let line = json!({"type":"user","cwd":"/w","sessionId":"original","message":{"content":"first question"}});
        fs::write(file, format!("{line}\n")).unwrap();
        let finder = candidate.spec.others.as_ref().unwrap().finder.clone();
        assert_eq!(finder.sessions().len(), 1);
        candidate.spec.workspace = Some(dir.path().into());
        candidate.spec.profile.api_check_url = None;
        d.t.entries.push(Entry::User("first question".into(), Vec::new()));
        d.composer.set("What changed?");
        let before = d.t.entries.clone();
        d.others = candidate.spec.others.clone();
        d.workspace = candidate.spec.workspace.clone();
        d.info.workspace_dir = d.workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        d.commands = tx;
        d.open_model_menu(true);
        let options = candidate.options().unwrap();
        d.command(Command::Models(Ok((candidate, options))));
        d.msg(Msg::OtherModel("gpt".into()));
        assert_eq!(d.t.turn, Turn::Starting);
        assert!(d.preview_agent.is_none());
        d.command(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        d.stop_probes.store(true, Ordering::Relaxed);
        assert_eq!(d.t.entries, before);
        assert_eq!(d.t.turn, Turn::Idle);
        assert_eq!(d.composer.draft, "What changed?");
        assert_eq!(d.info.harness, "codex");
        assert_eq!(d.t.model_name(), Some("GPT"));
        assert_eq!(d.t.other_models[0].id, "opus");
        assert!(d.t.queue.is_empty());
        let wire = || {
            fs::read_to_string(dir.path().join("wire"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect::<Vec<_>>()
        };
        let setup = wire();
        assert_eq!(setup.len(), 2);
        assert_eq!(setup[0]["method"], "session/options");
        assert_eq!(setup[1]["method"], "session/new");
        assert_eq!(setup[1]["params"]["configOptions"][0]["value"], "gpt");
        let instructions = setup[1]["params"]["systemPrompt"]["content"][0]["text"].as_str().unwrap();
        assert!(instructions.contains("/.sand/transcripts/") && !instructions.contains("first question"));
        d.submit();
        assert_eq!(
            wire()[2]["params"],
            json!({"sessionId":"second","prompt":[{"type":"text","text":"What changed?"}]})
        );
        assert!(dir.path().join("sandboxes/two/history/conversations.json").is_file());
    }

    /// What the transcript says of host actions, and where.
    fn told(d: &Driver) -> Vec<(usize, &str)> {
        let notices = d.t.entries.iter().enumerate().filter_map(|(i, e)| match e {
            Entry::Notice(n) if n.starts_with("Host actions") => Some((i, n.as_str())),
            _ => None,
        });
        notices.collect()
    }

    /// The chat's sandbox has host actions as `before`, and the candidate's as `after`, in its record.
    fn host_access(d: &mut Driver, candidate: &mut Candidate, before: Option<bool>, after: Option<bool>) {
        let services = |finish| Services { usage_poke: None, activity_ask: None, finish, release: None };
        d.services = Some(services(Some(Box::new(crate::network::end_auto_approve))));
        d.msg(Msg::HostAccess(before));
        candidate.spec.activate = Box::new(move || {
            if let Some(in_pane) = after {
                crate::network::approve_all(in_pane);
            }
            services(None)
        });
    }

    const CHANGES: [(Option<bool>, Option<bool>, Option<&str>); 7] = [
        (Some(false), None, Some(AUTO_OFF)),
        (Some(true), None, Some(AUTO_OFF)),
        (None, Some(false), Some(AUTO_ON)),
        (Some(false), Some(true), Some(AUTO_ON_PANE)),
        (Some(true), Some(false), Some(AUTO_ON)),
        (Some(true), Some(true), None),
        (None, None, None),
    ];

    #[test]
    fn a_switch_says_what_holds_for_host_actions_when_that_changes() {
        let _alone = HostAccess::alone();
        for (before, after, said) in CHANGES {
            let dir = tempfile::tempdir().unwrap();
            let mut d = driver();
            let mut candidate = Box::new(candidate(dir.path(), "gpt"));
            host_access(&mut d, &mut candidate, before, after);
            let shown = d.t.entries.len();
            d.t.queue.push(Prompt::text("Follow-up"));
            let options = candidate.options().unwrap();
            d.switched(candidate.open(options, "gpt", None).map_err(|e| e.to_string()));
            d.stop_probes.store(true, Ordering::Relaxed);
            assert_eq!(d.host_access(), after);
            let new: Vec<_> = told(&d).into_iter().filter(|(i, _)| *i >= shown).collect();
            assert_eq!(new, said.map(|s| (shown, s)).into_iter().collect::<Vec<_>>(), "{before:?} to {after:?}");
            assert!(matches!(d.t.entries.last(), Some(Entry::User(t, _)) if t == "Follow-up"), "sent below it");
        }
    }

    #[test]
    fn a_session_opened_in_another_harness_says_it_below_its_history() {
        let _alone = HostAccess::alone();
        for (before, after, said) in CHANGES {
            for refused in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (mut d, mut candidate, found, tx) = with_codex_session(dir.path());
                host_access(&mut d, &mut candidate, before, after);
                let update = json!({"sessionUpdate": "user_message_chunk",
                                    "content": {"type": "text", "text": "codex question"}});
                let mut new = configured("gpt", &["high"], "high");
                if refused {
                    tx.send(Incoming::Response { id: 1, result: Err("gone".into()) }).unwrap();
                    new["sessionId"] = "new".into();
                } else {
                    tx.send(Incoming::Update(Some("theirs".into()), update)).unwrap();
                }
                tx.send(Incoming::Response { id: 1 + u64::from(refused), result: Ok(new) }).unwrap();
                d.command(Command::Reopened(candidate.reopen(found).map_err(|e| e.to_string())));
                d.stop_probes.store(true, Ordering::Relaxed);
                assert_eq!((d.t.turn, d.info.harness.as_str()), (Turn::Idle, "codex"));
                assert!(matches!(&d.t.entries[0], Entry::User(t, _) if t == "codex question"));
                let last = d.t.entries.len() - 1;
                let expected: Vec<_> = said.map(|s| (last, s)).into_iter().collect();
                assert_eq!(told(&d), expected, "{before:?} to {after:?}, refused: {refused}");
            }
        }
    }
}
