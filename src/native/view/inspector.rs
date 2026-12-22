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

    if let Some(details) = details {
        sheet = sheet.child(ports(&details.ports, &info.sandbox));
    }
    let mut network = ui::card().key("network").head("Network").icon("globe");
    let (api, _) = api_status(info);
    network = network.child(line("api", info.api_host.as_deref().unwrap_or("Agent API"), api));
    for pending in &t.network {
        network = network.child(
            ui::col()
                .key(format!("pending{}", pending.id))
                .gap("xs")
                .child(line("host", "Awaiting approval", &pending.host))
                .child(network_answers(pending)),
        );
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

fn ports(ports: &crate::native::inspector::ports::Ports, name: &str) -> Node<Msg> {
    let mut card = ui::card().key("ports").role("sand.ports").head("Ports").collapsible(true);
    let bindings = ports.published.as_deref().unwrap_or_default();
    if ports.published.is_none() {
        card = card.child(
            ui::text(format!("Cannot read published ports. Check sbx port ls {name} on the host."))
                .key("unavailable")
                .wrap("word"),
        );
    }
    for (i, binding) in bindings.iter().take(32).enumerate() {
        let mut row = ui::col()
            .key(format!("published{i}"))
            .gap("xs")
            .child(ui::text(binding.label()).key("address").wrap("word"));
        if let Some(url) = binding.preview() {
            row = row.child(
                ui::row()
                    .key("open")
                    .gap("sm")
                    .wrap(true)
                    .child(
                        ui::button("Preview")
                            .key("pip")
                            .title(format!("Float {url}"))
                            .size("sm")
                            .on_click(Msg::PreviewPort(binding.clone(), false)),
                    )
                    .child(
                        ui::button("Split right")
                            .key("split")
                            .title(format!("Open {url} beside the chat"))
                            .size("sm")
                            .on_click(Msg::PreviewPort(binding.clone(), true)),
                    ),
            );
        }
        if let Some(command) = binding.unpublish(name) {
            row = row.child(
                ui::section()
                    .key("unpublish")
                    .head("Remove on host")
                    .collapsible(true)
                    .collapsed(true)
                    .child(ui::code(command).key("cmd").wrap(true)),
            );
        }
        card = card.child(row);
    }
    if bindings.len() > 32 {
        card = card.child(ui::text(format!("Showing 32 of {} published ports.", bindings.len())).key("more"));
    }
    let Some(listeners) = &ports.listeners else {
        return card.child(ui::text("Sandbox listeners unavailable").key("error").tone("muted")).into();
    };
    let other: Vec<_> = listeners.iter().filter(|l| !l.covered(bindings)).collect();
    if other.is_empty() && bindings.is_empty() && ports.published.is_some() {
        card = card.child(ui::text("No published ports or TCP listeners").key("none").tone("muted"));
    }
    if !other.is_empty() {
        let hint = if ports.published.is_some() {
            "Unpublished TCP listeners · run commands on the host"
        } else {
            "TCP listeners"
        };
        card = card.child(ui::text(hint).key("hint").wrap("word").tone("muted"));
        for (i, listener) in other.iter().take(32).enumerate() {
            let instruction = listener.instruction(name);
            let mut item =
                ui::col().key(format!("listener{i}")).gap("xs").child(ui::text(listener.label()).key("address"));
            item = if ports.published.is_none() {
                item
            } else if instruction.starts_with("sbx ") {
                item.child(ui::code(instruction).key("cmd").wrap(true))
            } else {
                item.child(ui::text(instruction).key("bind").wrap("word").tone("muted"))
            };
            card = card.child(item);
        }
        if other.len() > 32 {
            card = card.child(ui::text(format!("Showing 32 of {} listeners.", other.len())).key("extra"));
        }
    }
    card.into()
}
