//! What sand knows about the sandboxes it manages. sbx does not report dynamic
//! mounts in a stable machine-readable form, so sand records what it applied.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::mounts::{Mode, MountSet};
use crate::paths::Dirs;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Project,
    /// Shared persistent scratch workspace (`--scratch`).
    Scratch,
    /// Throwaway mountless sandbox (`--dedicated-scratch`).
    Dedicated,
}

/// A mount sand manages itself (runtime dir, history) rather than one the user asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalMount {
    pub host: String,
    pub target: String,
    pub mode: Mode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxState {
    pub name: String,
    pub harness: String,
    pub agent: String,
    pub kind: Kind,
    pub mounts: MountSet,
    #[serde(default)]
    pub mcp: Vec<String>,
    #[serde(default)]
    pub template: Option<String>,
    /// Digest of the nightly image the sandbox was created from.
    #[serde(default)]
    pub image_digest: Option<String>,
    /// Newer nightly image the user chose not to switch to; not offered again.
    #[serde(default)]
    pub declined_digest: Option<String>,
    #[serde(default)]
    pub internal_mounts: Vec<InternalMount>,
    /// The Vertex AI token secret last registered with sbx for this sandbox.
    #[serde(default)]
    pub vertex_secret: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    /// The person's "Allow all" for host actions, kept for this sandbox's next
    /// sessions (`network::remember_auto_approve`). Here, out of the sandbox's reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_actions: Option<HostActions>,
}

/// Host actions approved without asking: commands in a Tern pane (`in_pane`) or in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostActions {
    pub in_pane: bool,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn load(dirs: &Dirs, name: &str) -> Result<Option<SandboxState>> {
    let file = dirs.state_file(name);
    match fs::read_to_string(&file) {
        Ok(text) => {
            let state = serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
            Ok(Some(state))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

pub fn save(dirs: &Dirs, state: &SandboxState) -> Result<()> {
    let file = dirs.state_file(&state.name);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = file.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(state)?).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

/// Changes the record of `name` with `change`, under a lock, so that sessions
/// of one sandbox recording at the same time keep each other's changes.
/// Answers the record as changed, or `None` when there is none.
pub fn update(dirs: &Dirs, name: &str, change: impl FnOnce(&mut SandboxState)) -> Result<Option<SandboxState>> {
    let _held = crate::lock::hold(&dirs.locks_dir().join(format!("{name}.state")))?;
    let Some(mut state) = load(dirs, name)? else { return Ok(None) };
    change(&mut state);
    save(dirs, &state)?;
    Ok(Some(state))
}

/// Forgets a sandbox. History lives in its own subdirectory and is only
/// removed when `keep_history` is false. Session worktrees that still hold
/// work are never removed here (see `worktree::clean_up`).
pub fn forget(dirs: &Dirs, name: &str, keep_history: bool) -> Result<()> {
    let dir = dirs.sandbox_dir(name);
    if !dir.exists() {
        return Ok(());
    }
    let history = dirs.history_dir(name);
    let worktrees = [dirs.worktrees_dir(name), dirs.worktree_records_dir(name)];
    let worktrees_left = has_entries(&worktrees[0]);
    if !keep_history && !worktrees_left {
        return fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()));
    }
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if (keep_history && path == history) || (worktrees_left && worktrees.contains(&path)) {
            continue;
        }
        remove_any(&path)?;
    }
    Ok(())
}

fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

pub fn remove_any(path: &Path) -> Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    result.with_context(|| format!("removing {}", path.display()))
}

/// Turns arbitrary text into a valid sandbox name (letters, digits, hyphens,
/// periods; at least two characters; starts with a letter or digit).
pub fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    match out.len() {
        0 => "sandbox".to_string(),
        1 => format!("{out}-sandbox"),
        _ => out,
    }
}

/// A 64-bit FNV-1a hash of `text` in hex: stable across runs and platforms.
#[cfg_attr(windows, allow(dead_code))]
pub fn long_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn short_hash(text: &str) -> String {
    // FNV-1a: stable across runs and platforms, unlike the std hasher.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{:04x}", hash & 0xffff)
}

/// Default sandbox name for a project: `<harness>-<dirname>`, or
/// `<harness>-<dirname>-<hash>` when that name already belongs to another directory.
pub fn default_name(dirs: &Dirs, harness: &str, primary: &Path) -> Result<String> {
    let dirname = primary.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let base = sanitize_name(&format!("{harness}-{dirname}"));
    let hashed = format!("{base}-{}", short_hash(&primary.to_string_lossy()));
    let owns = |name: &str| -> Result<Option<bool>> {
        Ok(load(dirs, name)?.map(|s| s.mounts.primary.as_ref().is_some_and(|m| m.path == primary)))
    };
    if owns(&hashed)? == Some(true) {
        return Ok(hashed);
    }
    match owns(&base)? {
        Some(false) => Ok(hashed),
        _ => Ok(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mounts::Mount;
    use std::path::PathBuf;

    fn dirs(root: &Path) -> Dirs {
        Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("config.toml") }
    }

    fn state(name: &str, primary: &str) -> SandboxState {
        SandboxState {
            name: name.into(),
            harness: "claude".into(),
            agent: "claude".into(),
            kind: Kind::Project,
            mounts: MountSet { primary: Some(Mount::rw(primary)), extras: vec![] },
            mcp: vec![],
            template: None,
            image_digest: None,
            declined_digest: None,
            internal_mounts: vec![],
            vertex_secret: None,
            created_at: 0,
            host_actions: None,
        }
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("claude-My Project_2"), "claude-my-project-2");
        assert_eq!(sanitize_name("--x--"), "x-sandbox");
        assert_eq!(sanitize_name("???"), "sandbox");
        assert_eq!(sanitize_name("codex-.dotdir"), "codex-dotdir");
    }

    #[test]
    fn default_name_avoids_collisions_between_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let a = PathBuf::from("/x/proj");
        let b = PathBuf::from("/y/proj");
        assert_eq!(default_name(&dirs, "claude", &a).unwrap(), "claude-proj");
        save(&dirs, &state("claude-proj", "/x/proj")).unwrap();
        assert_eq!(default_name(&dirs, "claude", &a).unwrap(), "claude-proj");
        let hashed = default_name(&dirs, "claude", &b).unwrap();
        assert!(hashed.starts_with("claude-proj-") && hashed != "claude-proj");
        // Once the hashed sandbox exists it stays the answer even if the base name frees up.
        save(&dirs, &state(&hashed, "/y/proj")).unwrap();
        forget(&dirs, "claude-proj", false).unwrap();
        assert_eq!(default_name(&dirs, "claude", &b).unwrap(), hashed);
    }

    #[test]
    fn forget_can_keep_history() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        save(&dirs, &state("s1", "/p")).unwrap();
        fs::create_dir_all(dirs.history_dir("s1").join("projects")).unwrap();
        fs::create_dir_all(dirs.runtime_dir("s1")).unwrap();
        forget(&dirs, "s1", true).unwrap();
        assert!(load(&dirs, "s1").unwrap().is_none());
        assert!(dirs.history_dir("s1").join("projects").exists());
        assert!(!dirs.runtime_dir("s1").exists());
        forget(&dirs, "s1", false).unwrap();
        assert!(!dirs.sandbox_dir("s1").exists());
    }

    #[test]
    fn forget_keeps_worktrees_that_are_left() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        save(&dirs, &state("s1", "/p")).unwrap();
        fs::create_dir_all(dirs.worktrees_dir("s1").join("brave-otter")).unwrap();
        fs::create_dir_all(dirs.worktree_records_dir("s1")).unwrap();
        fs::create_dir_all(dirs.history_dir("s1")).unwrap();
        forget(&dirs, "s1", false).unwrap();
        assert!(load(&dirs, "s1").unwrap().is_none() && !dirs.history_dir("s1").exists());
        assert!(dirs.worktrees_dir("s1").join("brave-otter").exists() && dirs.worktree_records_dir("s1").exists());
        fs::remove_dir(dirs.worktrees_dir("s1").join("brave-otter")).unwrap();
        forget(&dirs, "s1", false).unwrap();
        assert!(!dirs.sandbox_dir("s1").exists());
    }

    #[test]
    fn concurrent_updates_keep_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        save(&dirs, &state("s1", "/p")).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let dirs = dirs.clone();
                std::thread::spawn(move || {
                    update(&dirs, "s1", |s| s.mcp.push(format!("server-{i}"))).unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(load(&dirs, "s1").unwrap().unwrap().mcp.len(), 8);
        assert!(update(&dirs, "nope", |_| {}).unwrap().is_none());
    }
}
