//! The MCP servers the agent itself is connected to: sand's own, the sandbox
//! gateway, and those of its settings and plugins. Only the agent knows them;
//! `crate::mcp` is what sbx says of the servers it puts behind the gateway.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    Connected,
    Connecting,
    NeedsAuth,
    Failed,
    Disabled,
    /// The agent has it, but has not said how it is doing.
    Unreported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub state: ServerState,
}

/// The `mcp_servers` of Claude Code's `system`/`init` message.
pub fn parse(servers: &Value) -> Vec<Server> {
    let Some(servers) = servers.as_array() else { return Vec::new() };
    servers
        .iter()
        .filter_map(|server| {
            let state = match server["status"].as_str().unwrap_or_default() {
                "connected" => ServerState::Connected,
                "pending" => ServerState::Connecting,
                "needs-auth" => ServerState::NeedsAuth,
                "failed" => ServerState::Failed,
                "disabled" => ServerState::Disabled,
                _ => ServerState::Unreported,
            };
            Some(Server { name: server["name"].as_str()?.to_string(), state })
        })
        .collect()
}

/// Adds the servers sand gave the session that the agent has not reported.
pub fn attach(servers: &mut Vec<Server>, names: Vec<String>) {
    for name in names {
        if !servers.iter().any(|s| s.name == name) {
            servers.push(Server { name, state: ServerState::Unreported });
        }
    }
}

/// The server a session update says did not start. Codex's adapter tells only
/// of failures, each as a failed tool call `mcp__<server>__startup`.
pub fn startup_failure(update: &Value) -> Option<&str> {
    let call = matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update"));
    if !call || update["status"] != "failed" {
        return None;
    }
    update["title"].as_str()?.strip_prefix("mcp__")?.strip_suffix("__startup")
}

/// Marks `name` as failed, adding it if it is new.
pub fn fail(servers: &mut Vec<Server>, name: &str) {
    attach(servers, vec![name.to_string()]);
    for server in servers.iter_mut().filter(|s| s.name == name) {
        server.state = ServerState::Failed;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn claude_codes_statuses_are_read() {
        // As claude-agent-acp 0.119.1 forwards them.
        let servers = parse(&json!([
            {"name": "mcp-gateway", "status": "connected", "source": "user"},
            {"name": "broken", "status": "failed", "source": "dynamic"},
            {"name": "slow", "status": "pending"},
            {"name": "notion", "status": "needs-auth"},
            {"name": "off", "status": "disabled"},
            {"name": "odd", "status": "something new"},
            {"status": "connected"}
        ]));
        let states: Vec<(&str, ServerState)> = servers.iter().map(|s| (s.name.as_str(), s.state)).collect();
        assert_eq!(
            states,
            [
                ("mcp-gateway", ServerState::Connected),
                ("broken", ServerState::Failed),
                ("slow", ServerState::Connecting),
                ("notion", ServerState::NeedsAuth),
                ("off", ServerState::Disabled),
                ("odd", ServerState::Unreported),
            ]
        );
        assert!(parse(&Value::Null).is_empty());
    }

    #[test]
    fn codexs_startup_failures_mark_the_server() {
        let mut servers = Vec::new();
        attach(&mut servers, vec!["sand-acp".into()]);
        let failure = json!({"sessionUpdate": "tool_call", "title": "mcp__sand-acp__startup", "status": "failed"});
        fail(&mut servers, startup_failure(&failure).unwrap());
        assert_eq!(servers, [Server { name: "sand-acp".into(), state: ServerState::Failed }]);
        // Attaching again, as every session opened does, keeps what is known.
        attach(&mut servers, vec!["sand-acp".into()]);
        assert_eq!((servers.len(), servers[0].state), (1, ServerState::Failed));
        for other in [
            json!({"sessionUpdate": "tool_call", "title": "mcp__sand-acp__host_run", "status": "failed"}),
            json!({"sessionUpdate": "tool_call", "title": "mcp__sand-acp__startup", "status": "completed"}),
            json!({"sessionUpdate": "plan"}),
        ] {
            assert_eq!(startup_failure(&other), None);
        }
    }
}
