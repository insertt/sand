//! Prepare a second ACP connection off the surface thread. Only a successful
//! setup response for the requested model commits a switch.
use super::super::model::ConfigOption;
use super::*;
use anyhow::{Context, bail, ensure};
use serde_json::json;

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
    fn wait(&mut self, expected: Call, updates: &mut Vec<Value>) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs(90);
        loop {
            let timeout = end.checked_duration_since(Instant::now()).context("adapter timed out")?;
            match self.rx.recv_timeout(timeout).context("waiting for adapter setup")? {
                Incoming::Response { id, result } if self.client.call(id) == Some(expected) => {
                    return result.map_err(anyhow::Error::msg);
                }
                Incoming::Update(_, update) => updates.push(update),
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
    updates: Vec<Value>,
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
        let (info, spec) =
            crate::session::prepare_native(&self.harness, &self.workspace, self.name, self.mode, existing_only)?;
        let mut agent = Agent::spawn(&spec, self.waker)?;
        agent.client.initialize()?;
        let init = agent.wait(Call::Initialize, &mut Vec::new())?;
        let capabilities = &init["agentCapabilities"]["sessionCapabilities"];
        ensure!(
            !capabilities["options"].is_null(),
            "{} does not support session/options. Update its ACP adapter.",
            info.product
        );
        agent.client.system_prompt = !capabilities["systemPrompt"].is_null();
        let mut candidate = Box::new(Candidate { agent, spec, info, init, session: Value::Null, updates: Vec::new() });
        let options = candidate.options()?;
        Ok((candidate, options))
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
            self.t.queue.insert(0, forced);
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
        let Candidate { agent, spec, mut info, init, session, updates } = *candidate;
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
        self.t.last_session = None;
        self.t.context = None;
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
        self.t.next_model = None;
        self.agent = Some(agent);
        self.capabilities(&init);
        self.session = session["sessionId"].as_str().map(String::from);
        for update in updates {
            self.t.apply(&update, Instant::now());
        }
        // File mentions queued before the switch must resolve against this
        // sandbox's mounts, just like drafts submitted after the switch.
        if let Some(root) = &self.workspace {
            for prompt in &mut self.t.queue {
                prompt.links = files::links(&prompt.text, root, &self.mounts);
            }
        }
        self.ready(&session);
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn switching_preserves_visible_history_and_sends_only_real_messages() {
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
}
