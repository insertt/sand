//! Subagents as omp shows them: a Task card where they were launched, a row
//! each that opens its conversation, a line when one ends later, and Tern's
//! tray of live cards over the composer. The nodes' shapes and roles are those
//! of Tern's own ACP chat (`app/tern-acpchat` of v1.0.1, MIT, © Stencil Labs,
//! Inc.), which Tern styles.

use tern_sdk::ui::{Actions, AgentStats, AgentStatus, AgentTool};

use super::super::model::{AgentState, Subagent};
use super::*;

/// Lines of what an agent was asked that its row shows: a longer brief is in
/// its conversation, and leaves the card one line of it.
const BRIEF_LINES: usize = 12;

/// The first line of Markdown that says something, without its marks: a
/// heading only where nothing else does.
fn first_line(text: &str) -> &str {
    let bare = |l: &'_ str| -> bool { !l.trim().trim_matches(['#', '*', '-', '>', ' ']).is_empty() };
    let mut lines = text.lines().filter(|l| bare(l));
    let first = lines.clone().next().unwrap_or_default();
    let line = lines.find(|l| !l.trim_start().starts_with('#')).unwrap_or(first);
    let line = line.trim().trim_start_matches(['#', '*', '-', '>']).trim();
    &line[..line.floor_char_boundary(240)]
}

/// What a tool call does, in a few words.
fn doing(tool: &ToolCall) -> String {
    match (tool.summary(), &tool.target) {
        (Some(summary), _) => summary.to_string(),
        (None, Some((target, _))) => target.clone(),
        (None, None) => tool.title.clone(),
    }
}

/// What `agent` is at, or how it ended.
fn activity(agent: &Subagent) -> String {
    match agent.state {
        AgentState::Asking => "Needs your permission".into(),
        AgentState::Failed => agent.error.clone().unwrap_or_else(|| "Failed".into()),
        _ => match (agent.talk.running_tool(), &agent.report, &agent.brief) {
            (Some(tool), ..) => doing(tool),
            (None, Some(text), _) | (None, None, Some(text)) => first_line(text).to_string(),
            (None, None, None) => String::new(),
        },
    }
}

/// The agents launched together, in one card.
pub(super) fn task_card(key: String, agents: &[&Subagent], t: &Transcript) -> Node<Msg> {
    let live = agents.iter().any(|a| a.state.live());
    let target = match agents {
        [agent] => agent.name.clone(),
        _ => format!("{} agents", agents.len()),
    };
    let mut card =
        ui::tool("task").role("omp.tool.task").title("Task").target(target).target_kind("text").frame("card").status(
            if live {
                "running"
            } else if agents.iter().any(|a| a.state == AgentState::Failed) {
                "error"
            } else if agents.iter().all(|a| a.state == AgentState::Stopped) {
                "cancelled"
            } else {
                "done"
            },
        );
    if live {
        if let Some(started) = agents.iter().filter(|a| a.state.live()).map(|a| a.started).min() {
            card = card.age(t.age(started));
        }
    } else if let Some(took) = agents.iter().filter_map(|a| a.took).max() {
        card = card.took(millis(took));
    }
    let card = card.key("card").children(agents.iter().map(|agent| row(agent, t)));
    // In a column of its own: Tern folds a bare tool into one line once the
    // reply goes on, and the rows that open the conversations with it.
    ui::col().key(key).role("sand.agents").child(card).into()
}

fn row(agent: &Subagent, t: &Transcript) -> Node<Msg> {
    let live = agent.state.live();
    let tools = agent.tools() as u64;
    let mut row = ui::agent(agent.name.clone())
        .key(agent.id.clone())
        .role("sand.agent")
        .title("Open its conversation")
        .status(match agent.state {
            AgentState::Running | AgentState::Asking => AgentStatus::Running,
            AgentState::Done => AgentStatus::Done,
            AgentState::Failed => AgentStatus::Failed,
            AgentState::Stopped => AgentStatus::Aborted,
            AgentState::Idle => AgentStatus::Idle,
        })
        .stats(AgentStats {
            tools: (tools > 0).then_some(tools),
            age: live.then(|| t.age(agent.started)),
            took: agent.took.map(millis),
            ..AgentStats::default()
        })
        .on_click(Msg::ViewAgent(Some(agent.name.clone())));
    if let Some(role) = &agent.role {
        row = row.agent(role.clone());
    }
    if let Some(model) = agent.model() {
        row = row.model(model.to_string());
    }
    if agent.state == AgentState::Asking {
        row = row.task(spans(&[("needs your permission", "warning")]));
    } else if let Some(error) = &agent.error {
        row = row.task(spans(&[(first_line(error), "error")]));
    } else if let Some(brief) = &agent.brief {
        row = row.task(first_line(brief).to_string());
    }
    if live && let Some(tool) = agent.talk.running_tool() {
        row = row.tool(AgentTool {
            name: tool_name(&tool.kind).to_string(),
            intent: Some(doing(tool)).filter(|d| !d.is_empty()),
            age: Some(t.age(tool.started)),
        });
    }
    if let Some(brief) = agent.brief.as_ref().filter(|b| b.lines().count() <= BRIEF_LINES) {
        row = row.child(ui::md(brief.trim().to_string()).key("brief").role("omp.task.assignment"));
    }
    row.into()
}

/// `✓ Name finished · 6.8s  what it reported`.
pub(super) fn ended(key: String, agent: &Subagent, state: AgentState, took: Option<Duration>) -> Node<Msg> {
    let (icon, tone, word) = match state {
        AgentState::Done => ("check", "success", "finished"),
        AgentState::Failed => ("x-circle", "error", "failed"),
        AgentState::Stopped => ("square", "warning", "stopped"),
        _ => ("minus", "muted", "ended"),
    };
    let mut said = spans(&[(&agent.name, "strong"), (" ", ""), (word, tone)]);
    if let Some(took) = took {
        said.push(Span::new(format!(" · {}", duration(took))).style("muted"));
    }
    let mut row = ui::row()
        .key(key)
        .role("sand.agent.ended")
        .gap("sm")
        .align("center")
        .title("Open its conversation")
        .on_click(Msg::ViewAgent(Some(agent.name.clone())))
        .child(ui::icon(icon).tone(tone).key("i"))
        .child(ui::text(said).key("t").wrap("none"));
    let why = if state == AgentState::Failed { agent.error.as_ref() } else { agent.report.as_ref() };
    if let Some(line) = why.map(|text| first_line(text)).filter(|line| !line.is_empty()) {
        row = row.child(ui::text(spans(&[(line, "muted")])).key("line").grow(1.0).wrap("none").truncate("end"));
    }
    row.into()
}

/// Whom the main conversation waits for, once it has nothing else to do.
pub(super) fn waiting(t: &Transcript) -> Option<String> {
    let names: Vec<&str> = t.agents_at_work().map(|a| a.name.as_str()).collect();
    match names.as_slice() {
        [] => None,
        [name] => Some(format!("Waiting for {name}")),
        _ => Some(format!("Waiting for {} agents: {}", names.len(), names.join(", "))),
    }
}

/// Tern's tray: a card per subagent since the last message, over the
/// composer. Tern lays it out, takes its keys and folds it once all is quiet.
/// `readonly`, as sand can show and stop an agent but not switch its model.
pub(super) fn tray(t: &Transcript, info: &Info) -> Option<Node<Msg>> {
    let mut agents: Vec<&Subagent> = t.agents.iter().filter(|a| !a.put_away).collect();
    if !info.tern_tray || agents.is_empty() {
        return None;
    }
    // The most urgent first, as Tern's protocol asks.
    agents.sort_by_key(|a| match a.state {
        AgentState::Failed => 0,
        AgentState::Asking => 1,
        AgentState::Running => 2,
        AgentState::Done => 3,
        AgentState::Stopped | AgentState::Idle => 4,
    });
    let quiet = !agents.iter().any(|a| a.state.live() || a.state == AgentState::Failed);
    Some(
        ui::col()
            .key("tray")
            .role("omp.tray")
            .prop("chatPart", "hud")
            .prop("quiet", quiet)
            .prop("readonly", true)
            .on_action_with("tray.open", |a| {
                Msg::ViewAgent(a.value.as_ref().and_then(Value::as_str).map(str::to_string))
            })
            .children(agents.into_iter().map(|agent| card(agent, t)))
            .into(),
    )
}

fn card(agent: &Subagent, t: &Transcript) -> Node<Msg> {
    let (status, tone) = match agent.state {
        AgentState::Running => ("running", "accent"),
        AgentState::Asking => ("running", "warning"),
        AgentState::Done => ("done", "success"),
        AgentState::Failed => ("failed", "error"),
        AgentState::Stopped | AgentState::Idle => ("stopped", "muted"),
    };
    let mut head =
        ui::row().key("head").role("omp.tray.head").align("center").gap("xs").child(
            ui::text(agent.name.clone()).key("name").role("omp.tray.name").grow(1.0).wrap("none").truncate("end"),
        );
    if agent.state.live() || agent.took.is_some() {
        let mut time = ui::elapsed().key("time").role("omp.tray.time").format("short").age(t.age(agent.started));
        if let Some(took) = agent.took {
            time = time.stopped(millis(took));
        }
        head = head.child(time);
    }
    let tools = agent.tools();
    if tools > 0 {
        head = head.child(
            ui::row()
                .key("tools")
                .role("omp.tray.tools")
                .align("center")
                .child(ui::text(format!("/{tools}")).key("n").wrap("none"))
                .child(ui::icon("gear").key("icon").tone("muted")),
        );
    }
    let activity = activity(agent);
    let doing = first_line(&activity).to_string();
    let mut card = ui::col()
        .key(agent.id.clone())
        .role("omp.tray.card")
        .prop("item", "agent")
        .prop("ref", agent.name.clone())
        .prop("status", status)
        .prop("look", false)
        .tone(tone)
        .aria(format!("{}, {status}, {doing}", agent.name))
        .child(head)
        .child(ui::text(doing).key("doing").role("omp.tray.doing").wrap("none").truncate("end"));
    if let Some(model) = agent.model() {
        let model = match agent.talk.effort_name() {
            Some(effort) => format!("{model} · {effort}"),
            None => model.to_string(),
        };
        card = card.child(
            ui::row()
                .key("meta")
                .role("omp.tray.meta")
                .child(ui::text(model).key("model").role("omp.tray.model").wrap("none").truncate("end")),
        );
    }
    card.into()
}

/// Over the editor while a subagent's conversation shows: whose it is, what
/// stops it and the way back. Tern's tray reads the name and the way back.
pub(super) fn viewing(agent: &Subagent) -> Node<Msg> {
    let mut row = ui::row()
        .key("focus")
        .role("omp.composer.focus")
        .gap("xs")
        .align("center")
        .child(ui::icon("eye").key("eye"))
        .child(ui::text("Viewing").key("label").wrap("none"))
        .child(ui::text(agent.name.clone()).key("agent").role("omp.composer.agent").wrap("none").truncate("end"));
    if agent.can_stop && agent.state.live() {
        row = row.child(
            ui::button("Stop agent").key("stop").variant("quiet").size("sm").on_click(Msg::StopAgent(agent.id.clone())),
        );
    }
    row.child(
        ui::row()
            .key("exit")
            .role("omp.composer.exit")
            .gap("xs")
            .align("center")
            .actions(Actions::new().click("focus:Main"))
            .on_click(Msg::ViewAgent(None))
            .child(ui::kbd(["escape"]).key("key"))
            .child(ui::text("Back").key("back")),
    )
    .into()
}
