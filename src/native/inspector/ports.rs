//! Listener discovery and host port mappings for the inspector. Only the user
//! publishes ports. The preview URL comes from an active host binding, never
//! from what a command in the sandbox printed.
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{args, panes::Tern, sbx::Sbx};

const WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
pub struct Ports {
    pub published: Option<Vec<Binding>>,
    pub listeners: Option<BTreeSet<Listener>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Binding {
    #[serde(default)]
    host_ip: String,
    #[serde(default)]
    host_port: u16,
    sandbox_port: u16,
    protocol: String,
    #[serde(default)]
    inactive: bool,
}

impl Binding {
    fn host(&self) -> Option<SocketAddr> {
        if self.host_port == 0 {
            return None;
        }
        let ip = match self.host_ip.as_str() {
            "" if self.protocol.ends_with('6') => IpAddr::V6(Ipv6Addr::LOCALHOST),
            "" => IpAddr::V4(Ipv4Addr::LOCALHOST),
            ip => ip.parse().ok()?,
        };
        Some(SocketAddr::new(ip, self.host_port))
    }

    pub fn label(&self) -> String {
        let host = self.host().map_or_else(|| "No host address".to_string(), |host| host.to_string());
        let state = if self.inactive { " · inactive" } else { "" };
        format!("{host} → {} / {}{state}", self.sandbox_port, self.protocol)
    }

    pub fn preview(&self) -> Option<String> {
        if self.inactive || !matches!(self.protocol.as_str(), "tcp" | "tcp4" | "tcp6") {
            return None;
        }
        let mut host = self.host()?;
        if host.ip().is_unspecified() {
            host.set_ip(if host.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() });
        }
        host.ip().is_loopback().then(|| format!("http://{host}/"))
    }

    pub fn unpublish(&self, sandbox: &str) -> Option<String> {
        let host = self.host()?;
        let source = if host.ip() == Ipv4Addr::LOCALHOST || host.ip() == Ipv6Addr::LOCALHOST {
            host.port().to_string()
        } else {
            host.to_string()
        };
        let spec = format!("{source}:{}/{}", self.sandbox_port, self.protocol);
        Some(format!("sbx port unpublish {} {}", crate::sbx::shell_quote(sandbox), crate::sbx::shell_quote(&spec)))
    }
}

fn published(sbx: &Sbx, name: &str) -> Option<Vec<Binding>> {
    let output = sbx.capture_bounded(args!["port", "ls", name, "--json"], 512 * 1024, WAIT).ok()?;
    parse_bindings(&output)
}

fn parse_bindings(output: &[u8]) -> Option<Vec<Binding>> {
    let mut json: Value = serde_json::from_slice(output).ok()?;
    if let Some(map) = json.as_object_mut() {
        json = map.remove("ports").or_else(|| map.remove("published_ports"))?;
    }
    if json.is_null() {
        return Some(vec![]);
    }
    let bindings: Vec<Binding> = serde_json::from_value(json).ok()?;
    bindings
        .iter()
        .all(|b| {
            b.sandbox_port != 0 && matches!(b.protocol.as_str(), "tcp" | "tcp4" | "tcp6" | "udp" | "udp4" | "udp6")
        })
        .then_some(bindings)
}

#[derive(Debug, Ord, PartialOrd, Eq, PartialEq)]
pub struct Listener(SocketAddr);

impl Listener {
    pub fn label(&self) -> String {
        self.0.to_string()
    }

    pub fn instruction(&self, sandbox: &str) -> String {
        if !self.0.ip().is_unspecified() {
            let bind = if self.0.is_ipv4() { "0.0.0.0" } else { "::" };
            return format!("To serve on all sandbox interfaces, bind to {bind} and refresh.");
        }
        let port = self.0.port();
        // The default, tcp4: a server on `::` takes IPv4 too unless it asked not to.
        format!("sbx port publish {} {port}:{port}", crate::sbx::shell_quote(sandbox))
    }

    pub fn covered(&self, published: &[Binding]) -> bool {
        published.iter().any(|b| {
            b.sandbox_port == self.0.port()
                && match b.protocol.as_str() {
                    "tcp" => true,
                    "tcp4" => self.0.is_ipv4() || self.0.ip().is_unspecified(),
                    "tcp6" => self.0.is_ipv6(),
                    _ => false,
                }
        })
    }
}

/// /proc/net/tcp and tcp6 store each address as native-endian u32 words
/// on Linux. Only LISTEN (0A) rows can be development servers.
fn listeners(text: &str) -> BTreeSet<Listener> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (addr, port) = fields.nth(1)?.split_once(':')?;
            if fields.nth(1)? != "0A" || !addr.is_ascii() {
                return None;
            }
            let port = u16::from_str_radix(port, 16).ok().filter(|p| *p != 0)?;
            let word = |s| u32::from_str_radix(s, 16).ok().map(u32::to_le_bytes);
            let ip = match addr.len() {
                8 => IpAddr::V4(Ipv4Addr::from(word(addr)?)),
                32 => {
                    let mut octets = [0; 16];
                    for (i, dst) in octets.chunks_mut(4).enumerate() {
                        dst.copy_from_slice(&word(&addr[i * 8..i * 8 + 8])?);
                    }
                    IpAddr::V6(Ipv6Addr::from(octets))
                }
                _ => return None,
            };
            Some(Listener(SocketAddr::new(ip, port)))
        })
        .collect()
}

impl Ports {
    pub fn read(sbx: &Sbx, name: &str, running: bool) -> Self {
        let published = published(sbx, name);
        // sbx exec starts stopped sandboxes. Only probe a known running sandbox.
        let listeners = if running {
            let script = "cat /proc/net/tcp || exit 1; if test -r /proc/net/tcp6; then cat /proc/net/tcp6; fi";
            sbx.capture_bounded(args!["exec", name, "sh", "-c", script], 1024 * 1024, WAIT)
                .ok()
                .map(|bytes| listeners(&String::from_utf8_lossy(&bytes)))
        } else {
            None
        };
        Self { published, listeners }
    }
}

pub fn preview(sbx: &Sbx, sandbox: &str, binding: &Binding, split: bool) -> Result<(), String> {
    // Re-check the host mapping. An ephemeral port may have changed on restart.
    let mappings = published(sbx, sandbox).ok_or("Could not check the published ports")?;
    if !mappings.contains(binding) {
        return Err("The port mapping changed. Refresh the inspector.".into());
    }
    let owner = crate::panes::own_pane().and_then(|id| id.parse().ok()).ok_or("No Tern pane")?;
    let tern = crate::panes::host_tern().ok_or("No Tern CLI")?;
    open(&tern, owner, binding, split)
}

fn open(tern: &Tern, owner: u64, binding: &Binding, split: bool) -> Result<(), String> {
    let url = binding.preview().ok_or("No active local TCP address")?;
    let mut request = json!({"op":"open","owner":owner,"url":url});
    if split {
        request["how"] = "beside".into();
    }
    let reply = tern(&["browser", &request.to_string(), "--timeout", "15"])?;
    let reply: Value = serde_json::from_str(&reply).map_err(|_| "Invalid preview response")?;
    let block = reply["ok"]["block"].as_u64().ok_or("Tern did not return a browser block")?;
    // The preview belongs to the user. Restore the page's ordinary dialogs.
    let release = json!({"op":"release","block":block});
    tern(&["browser", &release.to_string(), "--timeout", "5"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAPPINGS: &[u8] = br#"[
        {"host_ip":"127.0.0.1","host_port":40001,"sandbox_port":3000,"protocol":"tcp4"},
        {"host_ip":"::1","host_port":40002,"sandbox_port":3000,"protocol":"tcp6"},
        {"host_ip":"127.0.0.1","host_port":40003,"sandbox_port":3001,"protocol":"udp"},
        {"host_ip":"192.168.10.2","host_port":9443,"sandbox_port":3002,"protocol":"tcp4"},
        {"host_ip":"127.0.0.1","host_port":8081,"sandbox_port":3003,"protocol":"tcp","inactive":true},
        {"sandbox_port":3004,"protocol":"tcp4","inactive":true}
    ]"#;

    #[test]
    fn only_active_local_tcp_mappings_have_previews() {
        let bindings = parse_bindings(MAPPINGS).unwrap();
        assert_eq!(bindings[0].preview().unwrap(), "http://127.0.0.1:40001/");
        assert_eq!(bindings[1].preview().unwrap(), "http://[::1]:40002/");
        assert!(bindings[2..].iter().all(|b| b.preview().is_none()));
        assert_eq!(bindings[0].unpublish("dev").unwrap(), "sbx port unpublish dev 40001:3000/tcp4");
        assert!(bindings[5].label().contains("inactive"));
        assert_eq!(parse_bindings(br#"{"ports":[]}"#), Some(vec![]));
        assert_eq!(parse_bindings(br#"{"ports":[{"host_port":70000}]}"#), None);
        assert_eq!(parse_bindings(br#"{"changed":[]}"#), None);
    }

    #[test]
    fn listeners_ignore_connected_sockets_and_distinguish_address_families() {
        let rows = listeners(
            "sl local_address rem_address st
         0: 00000000:0BB8 00000000:0000 0A
         1: 00000000:0BB8 00000000:0000 0A
         2: 00000000:0BB9 00000000:0000 0A
         3: 0100007F:0BBC 00000000:0000 0A
         4: 00000000:2000 0100007F:ACBD 01
         5: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A",
        );
        assert_eq!(rows.len(), 4);
        let bindings = parse_bindings(MAPPINGS).unwrap();
        let instructions: Vec<_> =
            rows.iter().filter(|l| !l.covered(&bindings[..1])).map(|l| l.instruction("dev")).collect();
        assert_eq!(instructions.len(), 2, "tcp4 also reaches the server on ::");
        assert_eq!(instructions[0], "sbx port publish dev 3001:3001");
        assert!(instructions[1].contains("bind to 0.0.0.0"));
        let dual = rows.iter().find(|l| l.label() == "[::]:3000").unwrap();
        assert!(!dual.covered(&[]));
        assert_eq!(dual.instruction("dev"), "sbx port publish dev 3000:3000");
        let local = Listener("[::1]:3000".parse().unwrap());
        assert!(!local.covered(&bindings[..1]), "IPv6 loopback alone takes no IPv4");
    }

    #[test]
    fn preview_opens_the_mapped_address_and_releases_the_page_to_the_user() {
        use std::sync::{Arc, Mutex};
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sent = messages.clone();
        let tern: Tern = Box::new(move |args| {
            assert_eq!(args[0], "browser");
            let op: Value = serde_json::from_str(args[1]).unwrap();
            sent.lock().unwrap().push(op);
            Ok(r#"{"ok":{"block":42}}"#.into())
        });
        let bindings = parse_bindings(MAPPINGS).unwrap();
        open(&tern, 7, &bindings[0], false).unwrap();
        open(&tern, 7, &bindings[1], true).unwrap();
        assert!(open(&tern, 7, &bindings[2], false).is_err());
        assert_eq!(
            *messages.lock().unwrap(),
            [
                json!({"op":"open","owner":7,"url":"http://127.0.0.1:40001/"}),
                json!({"op":"release","block":42}),
                json!({"op":"open","owner":7,"url":"http://[::1]:40002/","how":"beside"}),
                json!({"op":"release","block":42}),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn stopped_sandboxes_are_not_probed_and_changed_mappings_are_not_opened() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sbx");
        let ran = temp.path().join("ran");
        let script =
            format!("#!/bin/sh\necho \"$@\" >> {}\necho '[]'\n", crate::sbx::shell_quote(ran.to_str().unwrap()));
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sbx = Sbx::with_bin(path.to_str().unwrap());
        let ports = Ports::read(&sbx, "mine", false);
        assert!(ports.listeners.is_none());
        let bindings = parse_bindings(MAPPINGS).unwrap();
        assert!(preview(&sbx, "mine", &bindings[0], true).unwrap_err().contains("changed"));
        assert_eq!(std::fs::read_to_string(ran).unwrap(), "port ls mine --json\n".repeat(2));
    }
}
