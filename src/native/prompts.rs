//! The messages sent in a sandbox, kept on the host for the composer's ↑
//! across resumes and runs: one JSON line each, in the sandbox's history
//! directory (whose top level is not mounted into the sandbox).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::composer::{SENT, Sent};

/// The file's name in the sandbox's history directory.
pub const FILE: &str = "sand-prompts.jsonl";

/// The file is cut back to the newest `SENT` lines once it holds this many.
const TRIM_AT: usize = SENT * 2;

/// A line of the file. `Sent`'s fields are spelled out, not flattened:
/// serde cannot read a flattened map's number keys.
#[derive(Serialize, Deserialize)]
struct Record {
    draft: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pastes: BTreeMap<usize, String>,
    /// When it was sent, in seconds since the epoch.
    #[serde(default)]
    at: u64,
}

/// Opens `path` for writing, readable by the person alone: prompts can hold secrets.
fn open(path: &Path, append: bool) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// The newest `SENT` messages in `path`, oldest first; lines that do not
/// read are skipped. A file grown past `TRIM_AT` lines is cut back.
pub fn load(path: &Path) -> Vec<Sent> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let newest = &lines[lines.len().saturating_sub(SENT)..];
    if lines.len() >= TRIM_AT {
        let _ = trim(path, newest);
    }
    newest
        .iter()
        .filter_map(|line| serde_json::from_str::<Record>(line).ok())
        .map(|r| Sent { draft: r.draft, pastes: r.pastes })
        .collect()
}

/// Rewrites `path` as `lines`, through a file beside it.
fn trim(path: &Path, lines: &[&str]) -> io::Result<()> {
    let tmp = path.with_extension("jsonl.tmp");
    let mut file = open(&tmp, false)?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Adds `sent` to `path`, in one write so that two panes' lines do not mix.
pub fn append(path: &Path, sent: &Sent) -> io::Result<()> {
    let record = Record { draft: sent.draft.clone(), pastes: sent.pastes.clone(), at: crate::state::now() };
    let mut line = serde_json::to_string(&record).map_err(io::Error::other)?;
    line.push('\n');
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    open(path, true)?.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(draft: &str) -> Sent {
        Sent { draft: draft.into(), ..Sent::default() }
    }

    #[test]
    fn keeps_messages_with_their_pastes_and_skips_lines_that_do_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE);
        assert!(load(&path).is_empty(), "no file, no messages");
        let pasted = Sent { draft: "see [Pasted text #2 +3 lines]".into(), pastes: [(2, "a\nb\nc\nd".into())].into() };
        append(&path, &sent("one")).unwrap();
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{not json\n").unwrap();
        append(&path, &pasted).unwrap();
        assert_eq!(load(&path), [sent("one"), pasted]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_long_file_is_cut_back_to_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE);
        for i in 0..TRIM_AT {
            append(&path, &sent(&i.to_string())).unwrap();
        }
        let loaded = load(&path);
        assert_eq!(loaded.len(), SENT);
        assert_eq!(loaded[0], sent(&(TRIM_AT - SENT).to_string()));
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), SENT);
        assert!(!path.with_extension("jsonl.tmp").exists());
    }
}
