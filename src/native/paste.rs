//! A long paste edited in a Tern file block. Tern saves by replacing the
//! file, so follow its name in a private directory rather than an open fd.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use tempfile::TempDir;

pub const POLL: Duration = Duration::from_millis(150);
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub struct Editor {
    dir: TempDir,
    child: Child,
    last: Instant,
    seen: Option<(SystemTime, u64)>,
}

impl Editor {
    pub fn open(text: &str) -> io::Result<Self> {
        let bin = ["SAND_TERN", "TERN_EXE"]
            .into_iter()
            .find_map(|key| std::env::var_os(key).filter(|b| !b.is_empty()))
            .unwrap_or_else(|| "tern".into());
        Self::start(&bin, text)
    }

    pub(super) fn start(bin: &OsStr, text: &str) -> io::Result<Self> {
        if text.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("paste larger than 16 MiB"));
        }
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.prefix("sand-paste-").tempdir()?;
        let path = dir.path().join("paste.txt");
        fs::write(&path, text)?;
        let child = Command::new(bin)
            .args(["open", "--wait", "--split", "right"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { dir, child, last: Instant::now(), seen: None })
    }

    /// The latest save, if any, and whether the file block closed. Always
    /// read on submission and close, including on coarse file clocks.
    pub fn poll(&mut self, force: bool) -> io::Result<(Option<String>, bool)> {
        if !force && self.last.elapsed() < POLL {
            return Ok((None, false));
        }
        self.last = Instant::now();
        let status = self.child.try_wait()?;
        let path = self.dir.path().join("paste.txt");
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::Error::other("expected a text file of at most 16 MiB"));
        }
        let stamp = (meta.modified()?, meta.len());
        if !force && status.is_none() && self.seen == Some(stamp) {
            return Ok((None, false));
        }
        let mut text = String::new();
        fs::File::open(path)?.take(MAX_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("edited paste larger than 16 MiB"));
        }
        self.seen = Some(stamp);
        if status.is_some_and(|s| !s.success()) {
            return Err(io::Error::other("Tern could not open the editor or changes were discarded"));
        }
        Ok((Some(text), status.is_some()))
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        // Only the waiting CLI belongs to us. Leave the user's file pane alone.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn follows_replacements_and_cleans_up_on_drop() {
        let base = tempfile::tempdir().unwrap();
        let bin = base.path().join("fake tern");
        fs::write(
            &bin,
            r#"#!/bin/sh
test "$1 $2 $3 $4" = "open --wait --split right" || exit 5
echo changed > "$5.new"
mv "$5.new" "$5"
exec sleep 30
"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let mut editor = Editor::start(bin.as_os_str(), "original").unwrap();
        let path = editor.dir.path().join("paste.txt");
        let start = Instant::now();
        while editor.poll(true).unwrap() != (Some("changed\n".into()), false) {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::write(&path, "next save").unwrap();
        assert_eq!(editor.poll(true).unwrap(), (Some("next save".into()), false));
        drop(editor);
        assert!(!path.parent().unwrap().exists());
    }
}
