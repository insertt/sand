//! The subagents of a session. An agent that knows ACP's `subagents`
//! announces each on the session that launched it (`subagent_update`) and
//! then sends that one's work as updates of a session of its own. Each keeps
//! its conversation in a `Transcript`; all of them, a subagent's own too, are
//! listed on the root's.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    Running,
    /// Waiting for the person to allow a tool.
    Asking,
    Done,
    Failed,
    Stopped,
    /// Not known to work, and nothing says how its work ended.
    Idle,
}

impl AgentState {
    fn parse(state: &Value) -> Self {
        match state["state"].as_str() {
            Some("running") => Self::Running,
            Some("requires_action") => Self::Asking,
            Some("idle") => match state["stopReason"].as_str() {
                Some("end_turn") => Self::Done,
                Some("cancelled") => Self::Stopped,
                Some("error" | "refusal" | "max_tokens" | "max_turn_requests") => Self::Failed,
                _ => Self::Idle,
            },
            _ => Self::Idle,
        }
    }

    pub fn live(self) -> bool {
        matches!(self, Self::Running | Self::Asking)
    }
}

#[derive(Debug)]
pub struct Subagent {
    /// Its session's id.
    pub id: String,
    /// The session that launched it, when that is a subagent's.
    parent: Option<String>,
    /// What it is called, unlike any other: Tern names the tray's cards by it.
    pub name: String,
    title: Option<String>,
    /// Its type (`Explore`).
    pub role: Option<String>,
    /// What it was asked to do.
    pub brief: Option<String>,
    /// What it answered its parent.
    pub report: Option<String>,
    pub error: Option<String>,
    pub state: AgentState,
    pub started: Instant,
    /// How long its last run took; `None` while it runs, and for a run of the
    /// past replayed, whose times nobody knows.
    pub took: Option<Duration>,
    replayed: bool,
    /// The agent lets the client stop it.
    pub can_stop: bool,
    /// Settled before the last message: its card leaves the tray.
    pub put_away: bool,
    pub talk: Transcript,
}

impl Subagent {
    fn new(id: &str, parent: Option<String>, now: Instant) -> Self {
        Self {
            id: id.to_string(),
            parent,
            name: String::new(),
            title: None,
            role: None,
            brief: None,
            report: None,
            error: None,
            state: AgentState::Idle,
            started: now,
            took: None,
            replayed: false,
            can_stop: false,
            put_away: false,
            talk: Transcript::default(),
        }
    }

    pub fn tools(&self) -> usize {
        self.talk.entries.iter().filter(|e| matches!(e, Entry::Tool(_))).count()
    }

    /// The model it answers with, once it did.
    pub fn model(&self) -> Option<&str> {
        self.talk.model_name()
    }

    fn enter(&mut self, state: AgentState, detail: &Value, replayed: bool, now: Instant) {
        let was = std::mem::replace(&mut self.state, state);
        if state.live() {
            if !was.live() {
                self.started = now;
                self.took = None;
                self.error = None;
                self.report = None;
                self.replayed = replayed;
                self.put_away = false;
                self.talk.turn = Turn::Working;
                self.talk.turn_start = (!replayed).then_some((now, None));
            }
        } else if was.live() {
            self.took = (!self.replayed).then(|| now.saturating_duration_since(self.started));
            self.error = detail["error"]["message"].as_str().map(str::to_string);
            // Codex does not always send the report as a message: then it is the last reply.
            if state == AgentState::Done && self.report.is_none() {
                let mut run = self.talk.entries.iter().rev().take_while(|e| !matches!(e, Entry::User(..)));
                self.report = run.find_map(|e| match e {
                    Entry::Agent(reply) if !reply.text.trim().is_empty() => Some(reply.text.clone()),
                    _ => None,
                });
            }
            self.talk.turn_ended(detail["stopReason"].as_str(), &Value::Null, now);
        }
    }
}

/// The text `update` has under `key`, if it says anything.
fn said(update: &Value, key: &str) -> Option<String> {
    update[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

impl Transcript {
    fn agent_at(&self, id: &str) -> Option<usize> {
        self.agents.iter().position(|a| a.id == id)
    }

    pub fn agent(&self, id: &str) -> Option<&Subagent> {
        self.agents.iter().find(|a| a.id == id)
    }

    /// The subagent on screen in place of the conversation.
    pub fn viewed(&self) -> Option<&Subagent> {
        self.agent(self.viewing.as_deref()?)
    }

    /// Shows the subagent called `name`, or the conversation again.
    pub fn view_agent(&mut self, name: Option<&str>) {
        let id = name.and_then(|name| self.agents.iter().find(|a| a.name == name)).map(|a| a.id.clone());
        if id != self.viewing {
            self.viewing = id;
            self.shown_since = Instant::now();
        }
    }

    /// What a clock of something that began at `started` is to start from. It
    /// stays the same from render to render, as Tern counts on by itself, but
    /// a clock drawn again after another conversation was shown is not late.
    pub fn age(&self, started: Instant) -> i64 {
        i64::try_from(self.shown_since.saturating_duration_since(started).as_millis()).unwrap_or(i64::MAX)
    }

    /// Whether `session` is the conversation `root`, or one of its subagents'.
    pub fn knows(&self, session: Option<&str>, root: Option<&str>) -> bool {
        match (session, root) {
            (Some(session), Some(root)) => session == root || self.agent_at(session).is_some(),
            _ => true,
        }
    }

    /// Applies an update of `session`, the conversation `root` or a subagent's.
    pub fn route(&mut self, session: Option<&str>, root: Option<&str>, update: &Value, now: Instant) {
        if !self.knows(session, root) {
            return;
        }
        let at = session.and_then(|id| self.agent_at(id));
        match (update["sessionUpdate"].as_str(), at) {
            (Some("subagent_update"), _) => self.announce(at, update, now),
            (Some("session_message"), _) => self.message(at, update, now),
            (_, None) => {
                self.apply(update, now);
                self.name_agents_of_tool(None, update);
            }
            // Codex names a thread on its own session.
            (Some("session_info_update"), Some(at)) if self.agents[at].title.is_none() => {
                if let Some(title) = said(update, "title") {
                    self.rename(at, Some(title));
                }
            }
            (_, Some(at)) => {
                let talk = &mut self.agents[at].talk;
                talk.apply(update, now);
                // The hosts its tools saw blocked are the person's to allow, wherever they look.
                let hosts = std::mem::take(&mut talk.checks);
                let hosts: Vec<_> = hosts.into_iter().map(|h| (talk.checking.remove(&h).unwrap_or(false), h)).collect();
                if self.resuming.is_none() {
                    hosts.into_iter().for_each(|(ruled, host)| self.check_host(host, ruled));
                }
                self.name_agents_of_tool(Some(at), update);
            }
        }
    }

    /// Codex's calls that act on subagents already launched (`wait`,
    /// `sendInput`) refer to their sessions: the call's title says their names.
    fn name_agents_of_tool(&mut self, at: Option<usize>, update: &Value) {
        if !matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update")) {
            return;
        }
        let items = update["content"].as_array().into_iter().flatten().filter(|item| item["type"] == "session");
        let names: Vec<&str> =
            items.filter_map(|item| self.agent(item["sessionId"].as_str()?)).map(|agent| agent.name.as_str()).collect();
        let names = names.join(", ");
        let Some(id) = update["toolCallId"].as_str().filter(|_| !names.is_empty()) else { return };
        let talk = self.talk_of(at);
        let Some(&index) = talk.tools.get(id) else { return };
        let Some(Entry::Tool(tool)) = talk.entries.get_mut(index) else { return };
        let does = match tool.title.as_str() {
            "wait" => "Wait for",
            "sendInput" | "sendMessage" | "followupTask" => "Message",
            "resumeAgent" => "Resume",
            "closeAgent" => "Close",
            "interruptAgent" => "Interrupt",
            _ => return,
        };
        tool.title = format!("{does} {names}");
    }

    /// Calls the subagent at `at` by `title`, or without one by its role.
    fn rename(&mut self, at: usize, title: Option<String>) {
        let base = title.clone().or_else(|| self.agents[at].role.clone()).unwrap_or_else(|| "Agent".into());
        self.agents[at].name = self.free_name(at, &base);
        self.agents[at].title = title;
    }

    /// The conversation a subagent of `parent` was launched in.
    fn talk_of(&mut self, parent: Option<usize>) -> &mut Transcript {
        match parent {
            Some(at) => &mut self.agents[at].talk,
            None => self,
        }
    }

    /// `subagent_update`: a new subagent of `parent`, or what changed of one.
    fn announce(&mut self, parent: Option<usize>, update: &Value, now: Instant) {
        let Some(id) = update["sessionId"].as_str() else { return };
        let at = self.agent_at(id).unwrap_or_else(|| {
            let parent_id = parent.map(|at| self.agents[at].id.clone());
            self.agents.push(Subagent::new(id, parent_id, now));
            let talk = self.talk_of(parent);
            talk.settle_thought(now);
            talk.entries.push(Entry::Subagent(id.to_string()));
            self.agents.len() - 1
        });
        let role = said(update, "description");
        let new_role = role.is_some() && role != self.agents[at].role;
        if new_role {
            self.agents[at].role = role;
        }
        // Codex tells the title and the role one by one, once it knows them.
        let title = said(update, "title");
        let untitled = self.agents[at].title.is_none();
        if title.is_some() && title != self.agents[at].title {
            self.rename(at, title);
        } else if self.agents[at].name.is_empty() || (untitled && new_role) {
            self.rename(at, None);
        }
        if let Some(capabilities) = update.get("capabilities") {
            self.agents[at].can_stop = !capabilities["cancel"].is_null();
        }
        // Codex no longer knows the state of an agent it closed; how its work ended still holds.
        let was = self.agents[at].state;
        let forgotten = |detail: &Value| detail["state"] == "unknown" && !was.live();
        if let Some(detail) = update.get("state").filter(|detail| !forgotten(detail)) {
            let state = AgentState::parse(detail);
            let replayed = self.resuming.is_some();
            self.agents[at].enter(state, detail, replayed, now);
            if was.live() && !state.live() {
                self.say_ended(at);
            }
        }
    }

    /// `base`, numbered when another subagent has that name.
    fn free_name(&self, at: usize, base: &str) -> String {
        let taken = |name: &str| self.agents.iter().enumerate().any(|(i, a)| i != at && a.name == name);
        let numbered = (2..).map(|n| format!("{base} {n}"));
        std::iter::once(base.to_string()).chain(numbered).find(|name| !taken(name)).unwrap_or_default()
    }

    /// A line that a subagent ended, once the conversation went on past its card.
    fn say_ended(&mut self, at: usize) {
        let agent = &self.agents[at];
        if agent.replayed {
            return;
        }
        let ended = Entry::AgentEnded { id: agent.id.clone(), state: agent.state, took: agent.took };
        let parent = agent.parent.clone().and_then(|id| self.agent_at(&id));
        let talk = self.talk_of(parent);
        let count = talk.entries.len();
        let place = match talk.entries.last() {
            Some(Entry::Subagent(_)) => return,
            // A reply being written stays in one piece. The entry moved is no
            // tool, so the tools' indices hold.
            Some(Entry::Agent(_) | Entry::Thought(_)) if talk.turn == Turn::Working => count - 1,
            _ => count,
        };
        talk.entries.insert(place, ended);
    }

    /// `session_message`, a message between two sessions as the one at `at` has it.
    fn message(&mut self, at: Option<usize>, update: &Value, now: Instant) {
        let blocks = update["content"].as_array().into_iter().flatten();
        let text = blocks.filter_map(block_text).collect::<Vec<_>>().join("\n\n");
        if text.trim().is_empty() {
            return;
        }
        let here = at.map(|at| self.agents[at].id.clone());
        let sender = update["senderSessionId"].as_str();
        let recipient = update["recipientSessionId"].as_str();
        let child = |id: Option<&str>| {
            let found = self.agent_at(id?)?;
            (self.agents[found].parent == here).then_some(found)
        };
        // What a subagent reports to this session.
        if let Some(from) = child(sender) {
            self.agents[from].report = Some(text);
            return;
        }
        // What this one tells its subagent stands in that one's conversation.
        if let Some(to) = child(recipient) {
            self.agents[to].brief.get_or_insert(text);
            return;
        }
        let Some(at) = at else { return };
        let agent = &mut self.agents[at];
        agent.talk.settle_thought(now);
        agent.talk.entries.push(if sender == Some(agent.id.as_str()) {
            Entry::Agent(Reply { text, ..Reply::default() })
        } else {
            agent.brief.get_or_insert_with(|| text.clone());
            Entry::User(text, Vec::new())
        });
    }

    /// The subagents at work that this conversation itself launched.
    pub fn agents_at_work(&self) -> impl Iterator<Item = &Subagent> {
        self.agents.iter().filter(|a| a.state.live() && a.parent.is_none())
    }

    /// Tool call IDs are local to the session requesting permission.
    pub fn permission_tool(&self, permission: &Permission) -> Option<&ToolCall> {
        match &permission.agent {
            Some(id) => self.agent(id)?.talk.tool(&permission.tool),
            None => self.tool(&permission.tool),
        }
    }

    /// Takes back the permission requests `which` picks, to be answered as
    /// cancelled; the next one that waits comes up.
    pub fn withdraw(&mut self, which: impl Fn(&Self, &Permission) -> bool) -> Vec<Value> {
        let asks: Vec<Permission> = self.permission.take().into_iter().chain(std::mem::take(&mut self.asks)).collect();
        let (gone, kept): (Vec<_>, Vec<_>) = asks.into_iter().partition(|ask| which(self, ask));
        self.asks = kept.into();
        self.permission = self.asks.pop_front();
        gone.into_iter().map(|ask| ask.request).collect()
    }

    /// The requests of subagents that ended meanwhile: nobody waits for them.
    pub fn withdraw_ended(&mut self) -> Vec<Value> {
        self.withdraw(|t, ask| ask.agent.as_ref().and_then(|id| t.agent(id)).is_some_and(|a| !a.state.live()))
    }

    /// The agent is gone, and its subagents with it.
    pub(super) fn stop_agents(&mut self, now: Instant) {
        for agent in self.agents.iter_mut().filter(|a| a.state.live()) {
            agent.enter(AgentState::Stopped, &Value::Null, false, now);
            agent.can_stop = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn say(t: &mut Transcript, session: &str, update: Value) {
        t.route(Some(session), Some("S"), &update, Instant::now());
    }

    fn announce(t: &mut Transcript, parent: &str, id: &str, title: &str) {
        say(
            t,
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": id, "title": title,
            "description": "Explore", "capabilities": {"cancel": {}}, "state": {"state": "running"}}),
        );
    }

    fn end(t: &mut Transcript, parent: &str, id: &str, stop: &str) {
        say(
            t,
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": id,
            "state": {"state": "idle", "stopReason": stop}}),
        );
    }

    fn text(t: &mut Transcript, session: &str, text: &str) {
        say(t, session, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
    }

    #[test]
    fn a_subagents_work_goes_to_its_own_conversation() {
        let mut t = Transcript::default();
        announce(&mut t, "S", "a1", "Map the UI");
        say(
            &mut t,
            "a1",
            json!({"sessionUpdate": "session_message", "messageId": "m", "senderSessionId": "S",
            "recipientSessionId": "a1", "content": [{"type": "text", "text": "List the files"}]}),
        );
        say(&mut t, "a1", json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "ls", "kind": "search"}));
        say(
            &mut t,
            "a1",
            json!({"sessionUpdate": "config_option_update", "configOptions": [{"id": "model",
            "category": "model", "currentValue": "haiku", "options": [{"value": "haiku", "name": "Haiku 5.5"}]}]}),
        );
        text(&mut t, "stranger", "nobody's");
        assert_eq!(t.entries, [Entry::Subagent("a1".into())]);
        let agent = t.agent("a1").unwrap();
        assert_eq!((agent.name.as_str(), agent.role.as_deref()), ("Map the UI", Some("Explore")));
        assert_eq!((agent.brief.as_deref(), agent.tools()), (Some("List the files"), 1));
        assert_eq!((agent.model(), agent.can_stop), (Some("Haiku 5.5"), true));
        assert_eq!(t.option(Setting::Model), None, "the conversation's own model stays");
    }

    #[test]
    fn names_are_unique_and_nested_agents_belong_to_their_parent() {
        let mut t = Transcript::default();
        announce(&mut t, "S", "a1", "Review");
        announce(&mut t, "S", "a2", "Review");
        announce(&mut t, "a1", "a3", "Check");
        // Announced again, it keeps its name.
        announce(&mut t, "S", "a2", "Review");
        let names: Vec<_> = t.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Review", "Review 2", "Check"]);
        assert_eq!(t.entries.len(), 2);
        assert_eq!(t.agent("a1").unwrap().talk.entries, [Entry::Subagent("a3".into())]);
        assert_eq!(t.agents_at_work().count(), 2);
    }

    #[test]
    fn an_end_is_said_only_past_the_card_and_never_inside_a_reply() {
        let mut t = Transcript { turn: Turn::Working, ..Transcript::default() };
        announce(&mut t, "S", "a1", "One");
        announce(&mut t, "S", "a2", "Two");
        end(&mut t, "S", "a1", "end_turn");
        assert_eq!(t.entries.len(), 2, "the card shows it");
        text(&mut t, "S", "Both ");
        end(&mut t, "S", "a2", "error");
        text(&mut t, "S", "ran");
        assert!(matches!(&t.entries[2], Entry::AgentEnded { id, state: AgentState::Failed, .. } if id == "a2"));
        assert!(matches!(&t.entries[3], Entry::Agent(reply) if reply.text == "Both ran"));
    }

    #[test]
    fn a_report_is_kept_with_its_agent() {
        let mut t = Transcript::default();
        announce(&mut t, "S", "a1", "One");
        let report = json!({"sessionUpdate": "session_message", "messageId": "r", "senderSessionId": "a1",
            "recipientSessionId": "S", "content": [{"type": "text", "text": "All good"}]});
        say(&mut t, "S", report.clone());
        assert_eq!(t.agent("a1").unwrap().report.as_deref(), Some("All good"));
        assert_eq!(t.entries.len(), 1);
        // Its own copy closes its conversation.
        say(&mut t, "a1", report);
        assert!(matches!(t.agent("a1").unwrap().talk.entries.last(), Some(Entry::Agent(r)) if r.text == "All good"));
    }

    #[test]
    fn permissions_wait_their_turn_and_go_with_their_agent() {
        let mut t = Transcript::default();
        announce(&mut t, "S", "a1", "One");
        let ask = |session: &str, tool: &str| {
            json!({"sessionId": session, "toolCall": {"toolCallId": tool, "title": "Write", "kind": "edit"},
            "options": [{"optionId": "y", "name": "Allow", "kind": "allow_once"}]})
        };
        t.ask(json!(1), &ask("S", "t1"), Instant::now());
        t.ask(json!(2), &ask("a1", "t2"), Instant::now());
        t.ask(json!(3), &ask("S", "t3"), Instant::now());
        assert!(t.agent("a1").unwrap().talk.tool("t2").is_some());
        assert!(!t.entries.iter().any(|e| matches!(e, Entry::Tool(tool) if tool.id == "t2")));
        assert_eq!(t.answer(Approval::Once), Some((json!(1), Some("y".into()))));
        assert_eq!(t.permission.as_ref().unwrap().agent.as_deref(), Some("a1"));
        end(&mut t, "S", "a1", "cancelled");
        assert_eq!(t.withdraw_ended(), [json!(2)]);
        assert_eq!(t.permission.as_ref().unwrap().request, json!(3));
    }

    #[test]
    fn permission_uses_the_requesting_session_even_when_tool_ids_match() {
        let mut t = Transcript::default();
        announce(&mut t, "S", "a1", "One");
        announce(&mut t, "S", "a2", "Two");
        for (session, title) in [("S", "Root"), ("a1", "First"), ("a2", "Second")] {
            say(&mut t, session, json!({"sessionUpdate":"tool_call","toolCallId":"1","title":title}));
        }
        let params = json!({"sessionId":"a2","toolCall":{"toolCallId":"1","title":"Second"},
            "options":[{"optionId":"y","name":"Allow","kind":"allow_once"}]});
        t.ask(json!(42), &params, Instant::now());
        assert_eq!(t.permission_tool(t.permission.as_ref().unwrap()).unwrap().title, "Second");
        assert_eq!(t.answer(Approval::Once), Some((json!(42), Some("y".into()))));
        assert_eq!(t.tool("1").unwrap().approval, None);
        assert_eq!(t.agent("a1").unwrap().talk.tool("1").unwrap().approval, None);
        assert_eq!(t.agent("a2").unwrap().talk.tool("1").unwrap().approval, Some(Approval::Once));
    }

    #[test]
    fn a_replayed_agent_has_no_times_and_no_line() {
        let mut t = Transcript { resuming: Some("Old".into()), ..Transcript::default() };
        announce(&mut t, "S", "a1", "One");
        text(&mut t, "S", "later");
        end(&mut t, "S", "a1", "end_turn");
        assert_eq!(t.entries.len(), 2);
        let agent = t.agent("a1").unwrap();
        assert_eq!((agent.state, agent.took), (AgentState::Done, None));
    }

    #[test]
    fn codex_subagents_get_their_names_reports_and_ends() {
        let mut t = Transcript::default();
        let id = "S:subagent:c1";
        let update = |fields: Value| {
            let mut update = json!({"sessionUpdate": "subagent_update", "sessionId": id});
            update.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            update
        };
        say(&mut t, "S", update(json!({"capabilities": {}})));
        assert_eq!(t.agent(id).unwrap().name, "Agent");
        say(&mut t, "S", update(json!({"description": "explorer"})));
        assert_eq!(t.agent(id).unwrap().name, "explorer");
        say(&mut t, id, json!({"sessionUpdate": "session_info_update", "title": "Map the UI"}));
        say(&mut t, "S", update(json!({"capabilities": {"cancel": {}}})));
        say(&mut t, "S", update(json!({"state": {"state": "running"}})));
        let brief = json!({"sessionUpdate": "session_message", "messageId": "m", "senderSessionId": "S",
            "recipientSessionId": id, "content": [{"type": "text", "text": "List the files"}]});
        say(&mut t, "S", brief);
        let wait = json!({"sessionUpdate": "tool_call", "toolCallId": "w", "title": "wait", "kind": "other",
            "content": [{"type": "session", "sessionId": id}]});
        say(&mut t, "S", wait);
        assert_eq!(t.tool("w").unwrap().title, "Wait for Map the UI");
        text(&mut t, id, "Three files");
        end(&mut t, "S", id, "end_turn");
        say(&mut t, "S", update(json!({"state": {"state": "unknown"}, "capabilities": {"cancel": null}})));
        let agent = t.agent(id).unwrap();
        assert_eq!((agent.state, agent.can_stop), (AgentState::Done, false));
        assert_eq!((agent.brief.as_deref(), agent.report.as_deref()), (Some("List the files"), Some("Three files")));
    }
}
