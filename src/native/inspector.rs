//! Read-only details for the active sandbox. Refresh and closing the panel
//! retire its request so a late reply cannot reach another sandbox.
pub(super) mod ports;

use std::sync::Arc;
use std::time::Duration;

use crate::args;
use crate::sbx::Sbx;

#[derive(Debug)]
pub struct Inspector {
    pub request: Arc<()>,
    pub cwd: String,
    pub snapshot: Option<Snapshot>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub status: Option<String>,
    pub ports: ports::Ports,
    /// Connections in reverse chronological order. None means unavailable.
    pub connections: Option<Vec<String>>,
    /// The agent's stderr is only read and sent to Tern on request.
    pub log: Option<String>,
}

impl Snapshot {
    pub fn read(sbx: &Sbx, name: &str) -> Self {
        let read = |args| String::from_utf8(sbx.capture_bounded(args, 512 * 1024, Duration::from_secs(3)).ok()?).ok();
        let status = read(args!["ls", "--json"]).and_then(|s| crate::sbx::parse_ls_state(&s, name));
        let (connections, ports) = std::thread::scope(|scope| {
            let probe = scope.spawn(|| ports::Ports::read(sbx, name, status.as_deref() == Some("running")));
            let connections = read(args!["policy", "log", name, "--json", "--limit", "10"])
                .and_then(|s| crate::policy::recent_connections(&s, name).ok());
            (connections, probe.join().unwrap_or_default())
        });
        Self { status, connections, ports, log: None }
    }
}
