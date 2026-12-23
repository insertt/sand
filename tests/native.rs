//! End-to-end tests of `sand --native`: the real binary in a terminal that
//! speaks Tern's Surface Protocol, with a fake `sbx` and agents the test plays.
#![cfg(unix)]

mod common;

use common::agent::{Agent, Kind};
use common::tern::Session;
use common::{Env, old_daemon};

const CLAUDE: &str = "claude-proj";
const CODEX: &str = "codex-proj";

/// Claude Code and Codex in the project's sandboxes, and a session with the first.
fn start(env: &Env) -> (Agent, Agent, Session) {
    let claude = env.agent(Kind::Claude, CLAUDE, &["opus", "sonnet"]);
    let codex = env.agent(Kind::Codex, CODEX, &["gpt-large", "gpt-mini"]);
    let session = Session::start(env, &["claude"], &env.proj);
    (claude, codex, session)
}

/// Opens the model menu and picks `model` of the other agent, whose tab is `provider`.
fn switch(session: &Session, provider: &str, model: &str) {
    session.click("sand.composer.model.pick", "");
    session.click_titled("sand.models.tab", provider);
    // Its models are listed at once if its sandbox exists, and on request if not.
    let listed = session.wait("the other agent's models", |s| {
        let load = s.find("sand.models.choice", "Load ").map(|_| false);
        load.or_else(|| s.find("sand.models.choice", model).map(|_| true))
    });
    if !listed {
        session.pick("sand.models.choice", "Load ");
    }
    session.pick("sand.models.choice", model);
}

/// The conversation so far, as the agent's last session finds it: in a file its instructions name.
fn background(env: &Env, agent: &Agent, sandbox: &str) -> String {
    let session = agent.asked("session/new").pop().expect("a session");
    let told = session["systemPrompt"]["content"][0]["text"].as_str().expect("instructions").to_string();
    let file = told.split_whitespace().find_map(|w| w.strip_prefix("/home/agent/.sand/")).expect(&told);
    std::fs::read_to_string(env.sandbox_dir(sandbox).join("runtime").join(file.trim_end_matches('.'))).unwrap()
}

#[test]
fn a_command_runs_on_the_host_only_once_the_person_allows_it() {
    let env = Env::new();
    let (_claude, _codex, session) = start(&env);

    let refused = session.host_run(&env, CLAUDE, "touch refused");
    session.see("agent.request", "touch refused");
    assert!(!refused.answered(), "sand waits for the person");
    session.answer("touch refused", "Deny");
    assert_eq!(refused.result()["allowed"], false);
    assert!(!env.proj.join("refused").exists());

    let allowed = session.host_run(&env, CLAUDE, "touch allowed");
    session.answer("touch allowed", "Run");
    assert_eq!(allowed.result()["allowed"], true);
    assert!(env.proj.join("allowed").exists());

    // Allowed once is not allowed for good.
    let next = session.host_run(&env, CLAUDE, "touch next");
    session.answer("touch next", "Deny");
    assert_eq!(next.result()["allowed"], false);
}

#[test]
fn allow_all_runs_the_next_commands_without_asking_until_it_is_turned_off() {
    let env = Env::new();
    let (_claude, _codex, session) = start(&env);

    let first = session.host_run(&env, CLAUDE, "touch first");
    session.answer("touch first", "Allow all");
    assert_eq!(first.result()["allowed"], true);
    for name in ["second", "third"] {
        assert_eq!(session.host_run(&env, CLAUDE, &format!("touch {name}")).result()["allowed"], true);
        assert!(env.proj.join(name).exists());
    }
    assert_eq!(session.screen().asked.len(), 1, "only the first was asked about");

    session.click("sand.composer.access", "");
    session.click("sand.access.choice", "Ask first");
    session.see("omp.notice.warning", "Host actions ask first again");
    let fourth = session.host_run(&env, CLAUDE, "touch fourth");
    session.answer("touch fourth", "Deny");
    assert_eq!(fourth.result()["allowed"], false);
    assert!(!env.proj.join("fourth").exists());
}

#[test]
fn allow_all_in_one_session_leaves_another_asking() {
    let env = Env::new();
    let (_claude, _codex, session) = start(&env);
    let _agent = env.agent(Kind::Claude, "claude-other", &["opus"]);
    let other = Session::start(&env, &["claude"], &env.other);

    session.host_run(&env, CLAUDE, "touch first");
    session.answer("touch first", "Allow all");
    assert_eq!(session.host_run(&env, CLAUDE, "touch second").result()["allowed"], true);

    let asked = other.host_run(&env, "claude-other", "touch elsewhere");
    other.answer("touch elsewhere", "Deny");
    assert_eq!(asked.result()["allowed"], false);
    assert_eq!(session.screen().asked.len(), 1, "asked in its own session");
}

#[test]
fn a_conversation_goes_on_in_another_agent_and_back() {
    let env = Env::new();
    let (claude, codex, session) = start(&env);
    session.send("fix the login");
    session.see("omp.assistant", "claude-proj heard: fix the login");

    switch(&session, "OpenAI", "gpt-mini");
    session.see("agent.where", "sandbox codex-proj");
    claude.wait_for_end(1);
    // The new agent gets the model picked and the conversation; the screen keeps it.
    assert_eq!(codex.asked("session/new")[0]["configOptions"][0]["value"], "gpt-mini");
    assert!(background(&env, &codex, CODEX).contains("fix the login"));
    session.see("omp.assistant", "claude-proj heard: fix the login");
    session.send("now the logout");
    session.see("omp.assistant", "codex-proj heard: now the logout");
    assert_eq!(claude.prompts(), ["fix the login"]);

    switch(&session, "Anthropic", "sonnet");
    session.see("agent.where", "sandbox claude-proj");
    let history = background(&env, &claude, CLAUDE);
    assert!(history.contains("now the logout") && history.contains("fix the login"), "{history}");
    session.send("and a test");
    session.see("omp.assistant", "claude-proj heard: and a test");
    assert_eq!(codex.prompts(), ["now the logout"]);
    let told = session.screen().find("omp.notice.warning", "Host actions").is_some();
    assert!(!told, "they asked first all along");
}

#[test]
fn allow_all_does_not_follow_the_conversation_to_another_agent() {
    let env = Env::new();
    let (_claude, _codex, session) = start(&env);
    session.host_run(&env, CLAUDE, "touch first");
    session.answer("touch first", "Allow all");
    assert_eq!(session.host_run(&env, CLAUDE, "touch second").result()["allowed"], true);

    switch(&session, "OpenAI", "gpt-large");
    session.see("agent.where", "sandbox codex-proj");
    session.see("omp.notice.warning", "Host actions ask first again");
    let asked = session.host_run(&env, CODEX, "touch codex");
    session.answer("touch codex", "Deny");
    assert_eq!(asked.result()["allowed"], false);
    assert!(!env.proj.join("codex").exists());
}

#[test]
fn a_switch_during_a_turn_waits_for_it_and_takes_the_queue_along() {
    let env = Env::new();
    let (claude, codex, session) = start(&env);
    claude.hold();
    session.send("a long job");
    claude.wait_for_prompt("a long job");

    switch(&session, "OpenAI", "gpt-mini");
    session.send("then this");
    session.see("sand.queue", "then this");
    assert!(codex.asked("session/new").is_empty(), "Claude Code is still working");

    claude.release();
    session.see("omp.assistant", "codex-proj heard: then this");
    assert_eq!(claude.prompts(), ["a long job"]);
    assert_eq!(codex.prompts(), ["then this"]);
}

#[test]
fn a_failed_switch_leaves_the_conversation_with_its_agent() {
    let env = Env::new();
    let (claude, codex, session) = start(&env);
    codex.refuse_sessions("no credit left");
    session.send("fix the login");
    session.see("omp.assistant", "claude-proj heard: fix the login");

    switch(&session, "OpenAI", "gpt-mini");
    session.see("sand.composer.alert", "no credit left");
    session.see("agent.where", "sandbox claude-proj");
    session.send("go on");
    session.see("omp.assistant", "claude-proj heard: go on");
    assert_eq!(claude.prompts(), ["fix the login", "go on"]);
    assert!(codex.prompts().is_empty());
}

#[test]
fn a_daemon_of_an_older_build_is_restarted_when_the_person_says_so() {
    let env = Env::new();
    let _claude = env.agent(Kind::Claude, CLAUDE, &["opus"]);
    let old = old_daemon(&env);
    let session = Session::open(&env, &["claude"], &env.proj);
    session.answer("older build", "Restart it");
    session.ready();
    old.join().unwrap();

    // The new one serves the session, and is not asked about again.
    let status: serde_json::Value = serde_json::from_slice(&env.ok(&["daemon", "status", "--json"]).stdout).unwrap();
    assert!(!status["version"].as_str().unwrap().contains("0000000000"), "{status}");
    let asked = session.host_run(&env, CLAUDE, "touch served");
    session.answer("touch served", "Run");
    assert_eq!(asked.result()["allowed"], true);
    let _agent = env.agent(Kind::Claude, "claude-other", &["opus"]);
    Session::start(&env, &["claude"], &env.other);
}

#[test]
fn a_daemon_of_an_older_build_stays_when_the_person_declines() {
    let env = Env::new();
    let _claude = env.agent(Kind::Claude, CLAUDE, &["opus"]);
    let old = old_daemon(&env);
    let session = Session::open(&env, &["claude"], &env.proj);
    session.see("agent.request", "Esc keeps the older daemon");
    session.answer("older build", "Not now");
    session.ready();
    assert!(!old.is_finished());
}

#[test]
fn a_command_described_over_several_lines_takes_one_row_and_has_it_whole_in_its_tooltip() {
    let env = Env::new();
    let claude = env.agent(Kind::Claude, CLAUDE, &["opus"]);
    claude.offer_commands(serde_json::json!([
        {"name": "lookup", "description": "Look it up.\nTRIGGER: always\n\n  SKIP: never", "input": {"hint": "a\nword"}},
        {"name": "bare"}]));
    let session = Session::start(&env, &["claude"], &env.proj);

    session.type_text("/");
    session.wait("the agent's commands under the input", |s| {
        let row = s.row("/lookup")?;
        assert_eq!(row.prop("detail"), "Look it up. TRIGGER: always SKIP: never");
        assert_eq!(row.prop("title"), "Look it up.\nTRIGGER: always\nSKIP: never");
        assert_eq!(row.prop("value"), "a word");
        // Without a description there is nothing to show on hover.
        assert_eq!(s.row("/bare")?.prop("title"), "");
        // sand's own have a tooltip too.
        let own = s.row("/new")?;
        assert_eq!((own.prop("detail"), own.prop("title")), ("Start a new session", "Start a new session"));
        Some(())
    });
}

#[test]
fn the_sandbox_panel_marks_the_mounts_and_opens_the_inspector() {
    let env = Env::new();
    let _claude = env.agent(Kind::Claude, CLAUDE, &["opus"]);
    let session = Session::start(&env, &["claude", ".", "../other:ro"], &env.proj);
    let panel = |open: bool| {
        session.wait("the sandbox's panel", |s| (s.role("sand.sandbox").next().is_some() == open).then_some(()));
    };

    session.click("sand.composer.sandbox", "");
    session.see("sand.sandbox.mount", &format!("{} primary read-write", env.p(&env.proj)));
    session.see("sand.sandbox.mount", &format!("{} read-only", env.p(&env.other)));
    // The box closes it again.
    session.click("sand.composer.sandbox", "");
    panel(false);

    session.click("sand.composer.sandbox", "");
    session.click("sand.sandbox.inspect", "Inspect sandbox");
    session.see("sand.inspector", "read-only");
    panel(false);
}

#[test]
fn open_shell_in_the_sandbox_panel_needs_a_tern_pane() {
    let env = Env::new();
    let (_claude, _codex, session) = start(&env);
    session.click("sand.composer.sandbox", "");
    session.click("sand.sandbox.shell", "Open shell");
    session.see("agent.request", "Open a sandbox session in a Tern pane first");
}
