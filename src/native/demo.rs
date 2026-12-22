//! An offline Tern session for screenshots. Only scene selection and dismissal
//! are live: an example approval must never trigger a host action.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tern_sdk::{Event, Input};

use super::client::Call;
use super::driver::{self, Driver};
use super::git::Git;
use super::model::{Blocked, Prompt};
use super::view::{Info, Msg, QueueAction, view};
use super::{Command, Confirm};
use crate::log::Line;

fn scene(number: &str) -> Driver {
    let info = Info {
        harness: "claude".into(),
        product: "Claude Code".into(),
        sandbox: "demo".into(),
        workspace: Some("~/dev/sand".into()),
        git: Some(Git { branch: "main".into(), ..Git::default() }),
        model: Some("opus".into()),
        effort: Some("high".into()),
        ..Info::default()
    };
    let mut d = Driver::new(info, mpsc::channel().0, None);
    let now = Instant::now();
    let prompt = |text: &str| Prompt { text: text.into(), ..Prompt::default() };
    d.t.prompt(&prompt("Run the tests and summarize the results."), now - Duration::from_secs(3));
    if matches!(number, "1" | "6" | "7") {
        if number == "6" {
            d.t.queue.push(prompt("Check the formatting too."));
            context(&mut d);
        }
        let error = if number == "7" {
            "The model is temporarily unavailable because the request exceeded your current usage limit. Try again at 3:00 PM or switch to another model to continue."
        } else {
            "Usage limit exceeded. Try again at 3:00 PM."
        };
        d.response(Call::Prompt, Err(error.into()), now);
    } else {
        d.t.apply(
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "All 24 tests passed. No failures or skipped tests."}
            }),
            now,
        );
        d.t.hidden = number == "3";
        d.response(Call::Prompt, Ok(serde_json::json!({"stopReason":"end_turn"})), now);
        d.t.hidden = false;
        match number {
            "2" => d.command(Command::Pasted(Err("the clipboard is empty".into()))),
            "4" => d.t.blocked.push(Blocked { host: "registry.npmjs.org".into(), ruled: false, sent: false }),
            "5" => d.t.confirms.push(Confirm::new(
                "Allow the agent to run a command on this computer?\n\n$ cargo test",
                "Allow",
                "Deny",
            )),
            "8" => {
                subagents(&mut d, now);
                context(&mut d);
            }
            "9" => context(&mut d),
            _ => {}
        }
    }
    d
}

/// A context in use, with what fills it.
fn context(d: &mut Driver) {
    use super::context::{Breakdown, Category};
    d.t.context = Some((184_000, 1_000_000));
    let category = |(id, name, tokens): (&str, &str, u64)| Category { id: id.into(), name: name.into(), tokens };
    d.t.breakdown = Some(Breakdown {
        categories: [
            ("system_prompt", "System prompt", 3_500),
            ("system_tools", "System tools", 11_400),
            ("memory_files", "Memory files", 10_000),
            ("skills", "Skills", 2_800),
            ("messages", "Messages", 156_300),
        ]
        .map(category)
        .to_vec(),
        window: 1_000_000,
        threshold: Some(967_000),
    });
}

/// Three subagents launched together: one done, one at work, one failed.
fn subagents(d: &mut Driver, now: Instant) {
    use serde_json::json;
    let long_ago = now - Duration::from_secs(12);
    d.t.prompt(&Prompt { text: "Look into this repository with three agents.".into(), ..Prompt::default() }, long_ago);
    for (id, title, brief) in [
        (
            "a1",
            "DependencyCheck",
            "## Target\n`Cargo.toml`, `Cargo.lock`\n\n## Acceptance\nCrate name and commit hash.",
        ),
        ("a2", "NativeUiMap", "## Target\n`src/native/`\n\n## Acceptance\nOne line per main file."),
        ("a3", "TernIntegration", "## Target\n`src/tern.rs`, `src/panes.rs`\n\n## Acceptance\nA short summary."),
    ] {
        let mut say = |session: Option<&str>, update| d.t.route(session, None, &update, long_ago);
        say(
            None,
            json!({"sessionUpdate": "subagent_update", "sessionId": id, "title": title, "description": "Explore",
                "capabilities": {"cancel": {}}, "state": {"state": "running"}}),
        );
        say(
            Some(id),
            json!({"sessionUpdate": "session_message", "messageId": id, "recipientSessionId": id,
                "content": [{"type": "text", "text": brief}]}),
        );
        say(
            Some(id),
            json!({"sessionUpdate": "config_option_update", "configOptions": [{"id": "model", "category": "model",
                "currentValue": "haiku", "options": [{"value": "haiku", "name": "Haiku 5.5"}]}]}),
        );
        say(
            Some(id),
            json!({"sessionUpdate": "tool_call", "toolCallId": format!("{id}-t"), "title": "Read", "kind": "read",
                "status": "in_progress", "locations": [{"path": "src/native/composer.rs"}]}),
        );
    }
    d.t.apply(
        &json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Three agents are at work. I'll report as each one finishes."}}),
        now,
    );
    let report = json!({"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "The crate is `sand`, and its Tern SDK is locked to `5803524`."}});
    d.t.route(Some("a1"), None, &report, now);
    for (id, state) in [
        ("a1", json!({"state": "idle", "stopReason": "end_turn"})),
        ("a3", json!({"state": "idle", "stopReason": "error", "error": {"message": "Usage limit exceeded"}})),
    ] {
        d.t.route(None, None, &json!({"sessionUpdate": "subagent_update", "sessionId": id, "state": state}), now);
    }
}

/// Feed the same setup events as a native launch, with fictional paths and no
/// receiver for the answers. The real setup and sign-in code never runs.
fn startup_scene(number: &str) -> Driver {
    let info = Info {
        harness: "codex".into(),
        product: "Codex".into(),
        sandbox: "demo".into(),
        workspace: Some("~/dev/sand".into()),
        tern_chips: true,
        ..Info::default()
    };
    let mut d = Driver::new(info, mpsc::channel().0, None);
    let (step, notes, question, options): (&str, &[&str], &str, &[&str]) = match number {
        "1" => (
            "Sandbox 'demo' exists with a different setup",
            &[
                "current mounts:",
                "  /home/dev/sand (rw)  [primary workspace]",
                "  /home/dev/docs (ro)",
                "requested mounts:",
                "  /home/dev/sand (rw)  [primary workspace]",
                "  /home/dev/shared (rw)",
            ],
            "How do you want to continue?",
            &[
                "Replace — change the sandbox to exactly what this command asks for",
                "Merge — keep what the sandbox has and add what is missing",
                "Abort — leave everything as it is",
            ],
        ),
        "2" => (
            "Sandbox 'demo' exists but was not created by sand",
            &["sand does not know which directories it has mounted."],
            "How do you want to continue?",
            &[
                "Adopt — keep the sandbox and add the requested mounts (merge)",
                "Recreate — remove it and create a fresh sandbox (replace)",
                "Abort — leave everything as it is",
            ],
        ),
        "3" => (
            "Looking for an existing sandbox",
            &["found 'demo'"],
            "Recreating 'demo': keep its conversation history?",
            &["Keep", "Drop"],
        ),
        "4" => (
            "Looking for an existing sandbox",
            &["no sandbox named 'demo'"],
            "codex is not signed in: sbx has no openai credential",
            &["Sign in with ChatGPT (opens a browser on this computer)", "Continue without signing in"],
        ),
        "5" => (
            "Looking for an existing sandbox",
            &["found 'demo'"],
            "'demo' was created before sbx had a credential for openai, so codex stays signed out in it",
            &["Recreate it now (history, mounts and MCP servers are kept)", "Not now"],
        ),
        "6" => {
            d.command(Command::Log(Line::Step("Looking for an existing sandbox".into())));
            d.command(Command::Failed(
                "Nothing to resume. No sandbox named 'demo' exists. Run without --resume to create it.".into(),
            ));
            return d;
        }
        "7" => {
            d.command(Command::Log(Line::Step("Starting the sandbox".into())));
            d.command(Command::Log(Line::Output(
                "Cannot mount /home/dev/shared. The directory does not exist.".into(),
            )));
            d.command(Command::Failed("Sandbox 'demo' could not start.".into()));
            return d;
        }
        _ => return d,
    };
    d.command(Command::Log(Line::Step(step.into())));
    for note in notes {
        d.command(Command::Log(Line::Info((*note).into())));
    }
    d.command(Command::Ask {
        question: question.into(),
        options: options.iter().map(|s| (*s).into()).collect(),
        reply: mpsc::channel().0,
    });
    d
}

pub fn run(startup: bool) -> Result<i32> {
    let scene = if startup { startup_scene } else { scene };
    let keys = if startup { "1234567" } else { "0123456789" };
    let mut session = super::connect().ok_or_else(|| anyhow!("run sand demo inside Tern with TSP enabled"))?;
    let mut d = scene("1");
    let sf = driver::open(&mut session, &d.info)?;
    loop {
        d.info.tern_tray = session.caps().has_feature("tray");
        session.render(sf, view(&d.t, &d.composer, &d.info))?;
        loop {
            match session.next(None)? {
                Some(Input::Key(key)) if key.is("escape") && d.t.viewing.is_some() => d.key(&key),
                Some(Input::Key(key)) if key.is("escape") || key.is("ctrl+c") || key.is("q") => {
                    session.close()?;
                    return Ok(0);
                }
                Some(Input::Key(key)) if key.name.len() == 1 && keys.contains(&key.name) => d = scene(&key.name),
                Some(Input::Msg(
                    msg @ (Msg::ViewAgent(_)
                    | Msg::DismissAlert
                    | Msg::ShowContext
                    | Msg::CloseContext
                    | Msg::DismissNotes
                    | Msg::Queue(_, QueueAction::Discard)
                    | Msg::DismissHost(_)),
                    _,
                )) => d.msg(msg),
                Some(Input::Event(Event::Gone(gone))) if gone.ids.iter().any(|id| id == session.surface_id(sf)) => {
                    return Ok(0);
                }
                Some(Input::Event(Event::Error(err))) => return Err(anyhow!("Tern: {}", err.msg)),
                _ => continue,
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_questions_replace_the_working_line_before_chat() {
        for (number, count, icon) in
            [("1", 3, "settings"), ("2", 3, "folder-plus"), ("3", 2, "history"), ("4", 2, "key"), ("5", 2, "revert")]
        {
            let d = startup_scene(number);
            assert!(d.t.entries.is_empty());
            assert_eq!(d.t.question.as_ref().unwrap().options.len(), count);
            let v = view(&d.t, &d.composer, &d.info);
            let dock = v.regions()[1].unwrap().child_nodes();
            let roles: Vec<_> = dock.iter().map(|n| n.props()["role"].as_str().unwrap()).collect();
            assert_eq!(roles, ["agent.request", "sand.composer"]);
            assert_eq!(dock[0].props()["icon"], icon);
            assert_eq!(dock[0].child_nodes()[0].kind(), "text");
        }
    }

    #[test]
    fn startup_errors_offer_close_instead_of_a_command_box() {
        for number in ["6", "7"] {
            let d = startup_scene(number);
            let v = view(&d.t, &d.composer, &d.info);
            let card = &v.regions()[1].unwrap().child_nodes()[0];
            assert_eq!(card.props()["icon"], "x-circle");
            assert_eq!(card.props()["tone"], "error");
            let body = card.child_nodes()[0].child_nodes();
            assert!(body.iter().all(|node| node.kind() == "text"));
            assert_eq!(body.len(), if number == "6" { 1 } else { 2 });
            assert_eq!(card.child_nodes()[1].child_nodes()[0].props()["text"], "Close");
        }
    }

    #[test]
    fn scenes_render_the_expected_dock_rows() {
        for (number, expected) in [
            ("0", &[][..]),
            ("1", &["sand.composer.alert"][..]),
            ("2", &["sand.composer.alert"][..]),
            ("3", &["sand.notes"][..]),
            ("4", &["agent.request"][..]),
            ("5", &["agent.request"][..]),
            ("6", &["sand.composer.alert", "sand.queue"][..]),
            ("7", &["sand.composer.alert"][..]),
        ] {
            let d = scene(number);
            assert!(d.t.failure.is_none());
            let v = view(&d.t, &d.composer, &d.info);
            let dock = v.regions()[1].unwrap().child_nodes();
            let mut roles = dock.iter().map(|n| n.props()["role"].as_str().unwrap());
            assert_eq!(roles.next_back(), Some("sand.composer"));
            assert_eq!(roles.collect::<Vec<_>>(), expected, "scene {number}");
        }
    }
}
