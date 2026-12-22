//! Details behind the box in the composer.
use super::*;
use crate::native::inspector::Inspector;

fn line(key: &str, label: &str, value: &str) -> Node<Msg> {
    ui::text(spans(&[(label, "muted"), ("  ", ""), (value, "")])).key(key).wrap("word").into()
}

pub(super) fn sheet(t: &Transcript, info: &Info, panel: &Inspector) -> Node<Msg> {
    let details = panel.snapshot.as_ref();
    let status = match details {
        None => "Reading sandbox…",
        Some(s) => s.status.as_deref().unwrap_or("Status unavailable"),
    };
    let end = ui::row()
        .key("actions")
        .align("center")
        .child(
            ui::button("Refresh")
                .key("refresh")
                .variant("quiet")
                .size("sm")
                .busy(details.is_none())
                .on_click(Msg::Inspect),
        )
        .child(
            ui::button("Close").key("close").variant("quiet").size("sm").keys(["esc"]).on_click(Msg::CloseInspector),
        );
    let mut sheet = ui::overlay()
        .key("inspector")
        .role("sand.inspector")
        .side(ui::OverlaySide::Right)
        .size_fraction(0.60)
        .modal(true)
        .icon("box")
        .head("Sandbox")
        .end(end);
    let mut session = ui::card()
        .key("session")
        .head(info.sandbox.clone())
        .meta(status)
        .child(line("agent", "Agent", &info.product))
        .child(line("directory", "Directory", &panel.cwd));
    if let Some(git) = &info.git {
        session = session.child(line("git", "Git", &git.summary()));
    }
    let access = match (t.auto_approve, t.auto_in_pane) {
        (false, _) => "Ask before running commands",
        (true, false) => "Approved automatically in the background",
        (true, true) => "Approved automatically in a Tern pane",
    };
    sheet = sheet.child(
        session
            .child(line("access", "Host access", access))
            .child(ui::button("Open shell").key("shell").icon("terminal").size("sm").on_click(Msg::SandboxShell)),
    );

    let mut network = ui::card().key("network").head("Network").icon("globe");
    let (api, _) = api_status(info);
    network = network.child(line("api", info.api_host.as_deref().unwrap_or("Agent API"), api));
    for (i, pending) in t.network.iter().enumerate() {
        network = network.child(line(&format!("pending{i}"), "Awaiting approval", &pending.host));
    }
    for (i, blocked) in t.blocked.iter().enumerate().filter(|(_, b)| !t.network.iter().any(|a| a.host == b.host)) {
        network = network.child(line(
            &format!("blocked{i}"),
            if blocked.sent { "Updating" } else { "Blocked" },
            &blocked.host,
        ));
    }
    if let Some(details) = details {
        let mut recent = ui::section().key("recent").head("Recent connections").collapsible(true).collapsed(true);
        match details.connections.as_deref() {
            None => recent = recent.child(ui::text("Network log unavailable").key("error").tone("muted")),
            Some([]) => recent = recent.child(ui::text("No requests logged").key("none").tone("muted")),
            Some(rows) => {
                for (i, row) in rows.iter().enumerate() {
                    recent = recent.child(ui::text(row.clone()).key(i).wrap("word"));
                }
            }
        }
        network = network.child(recent);
    }
    sheet = sheet.child(network);

    let mut mounts = ui::card().key("mounts").head("Mounts").icon("folder").collapsible(true);
    for (i, mount) in info.mounts.iter().enumerate() {
        mounts = mounts.child(ui::text(mount.clone()).key(i).wrap("word"));
    }
    if info.mounts.is_empty() {
        mounts = mounts.child(ui::text("No mounts").key("none").tone("muted"));
    }
    let mut servers = ui::card().key("servers").head("MCP servers").icon("plug").collapsible(true);
    for item in mcp_items(info) {
        servers = servers.child(line(
            &item.id,
            item.label.as_deref().unwrap_or_default(),
            item.detail.as_deref().unwrap_or_default(),
        ));
    }
    sheet = sheet.child(mounts).child(servers);
    if let Some(details) = details {
        let mut log = ui::card().key("stderr").head("Agent log");
        if let Some(text) = &details.log {
            log = log.child(ui::code(text.clone()).key("tail").wrap(true));
        } else {
            log = log.child(ui::button("Show last lines").key("read").size("sm").on_click(Msg::ReadAgentLog));
        }
        sheet = sheet.child(log);
    }
    sheet.into()
}
