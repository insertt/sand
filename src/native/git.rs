//! The workspace's git state, as the status line's branch chip shows it, and
//! the changes its click opens: read on the host, where the workspace lives.

use std::path::Path;
use std::process::{Command, Stdio};

/// A file's diff larger than this is cut, for Tern to draw it quickly.
const MAX_DIFF_BYTES: usize = 256 * 1024;
/// At most this many files' diffs are read; the rest are only listed.
const MAX_FILES: usize = 200;

/// The branch, how it stands against its upstream, and what changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Git {
    /// The branch checked out, or the commit when detached.
    pub branch: String,
    pub head: String,
    pub pull: super::pull::State,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<Change>,
}

/// A path that differs from `HEAD`, staged or not, or that git doesn't track.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: String,
    /// The path it was renamed or copied from.
    pub from: Option<String>,
    pub kind: ChangeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

impl ChangeKind {
    /// The letter `git status --short` shows for it.
    pub fn letter(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "U",
            Self::Conflict => "!",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Untracked => "untracked",
            Self::Conflict => "conflict",
        }
    }

    pub fn tone(self) -> &'static str {
        match self {
            Self::Modified | Self::Renamed => "warning",
            Self::Added | Self::Untracked => "success",
            Self::Deleted | Self::Conflict => "error",
        }
    }
}

impl Git {
    /// As Tern's branch chip titles it: `main · 1 modified · up to date with origin/main`.
    pub fn summary(&self) -> String {
        let mut parts = vec![self.branch.clone()];
        let untracked = self.changes.iter().filter(|c| c.kind == ChangeKind::Untracked).count();
        let changed = self.changes.len() - untracked;
        if changed > 0 {
            parts.push(format!("{changed} modified"));
        }
        if untracked > 0 {
            parts.push(format!("{untracked} untracked"));
        }
        if self.changes.is_empty() {
            parts.push("clean".to_string());
        }
        parts.push(match (&self.upstream, self.ahead, self.behind) {
            (None, ..) => "no upstream".to_string(),
            (Some(up), 0, 0) => format!("up to date with {up}"),
            (Some(up), a, 0) => format!("{a} ahead of {up}"),
            (Some(up), 0, b) => format!("{b} behind {up}"),
            (Some(up), a, b) => format!("{a} ahead, {b} behind {up}"),
        });
        parts.join(" · ")
    }
}

/// One file's changes, as the changes sheet shows them.
#[derive(Clone, Debug, PartialEq)]
pub struct FileDiff {
    pub change: Change,
    pub body: DiffBody,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffBody {
    /// The unified diff's hunks, from the first `@@`; `cut` when shortened.
    Text {
        text: String,
        cut: bool,
    },
    Binary,
    /// Nothing to show: an empty new file, a mode change, or past [`MAX_FILES`].
    Empty,
}

fn git(dir: &Path, args: &[&str]) -> Option<(bool, Vec<u8>)> {
    let out = Command::new("git")
        .args(["--no-optional-locks", "--literal-pathspecs", "-c", "core.quotepath=off", "-C"])
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((out.status.success(), out.stdout))
}

/// The state of the repository at `dir`, or `None` outside one.
pub fn status(dir: &Path) -> Option<Git> {
    let (ok, out) = git(dir, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"])?;
    if !ok {
        return None;
    }
    Some(parse_status(&String::from_utf8_lossy(&out)))
}

/// `git status --porcelain=v2 --branch -z`'s output.
fn parse_status(out: &str) -> Git {
    let mut git = Git::default();
    let mut oid = String::new();
    let mut fields = out.split('\0');
    while let Some(record) = fields.next() {
        if let Some(header) = record.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.oid" => oid = value.to_string(),
                "branch.head" => git.branch = value.to_string(),
                "branch.upstream" => git.upstream = Some(value.to_string()),
                "branch.ab" => {
                    for n in value.split(' ') {
                        if let Some(a) = n.strip_prefix('+') {
                            git.ahead = a.parse().unwrap_or(0);
                        } else if let Some(b) = n.strip_prefix('-') {
                            git.behind = b.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        // The path is the last field; a few fields precede it by kind.
        let (kind, path, from) = match record.split_at_checked(2) {
            Some(("1 ", rest)) => {
                let mut f = rest.splitn(8, ' ');
                let xy = f.next().unwrap_or("..");
                (entry_kind(xy), f.nth(6).unwrap_or(""), None)
            }
            Some(("2 ", rest)) => {
                let mut f = rest.splitn(9, ' ');
                f.next();
                let path = f.nth(7).unwrap_or("");
                (ChangeKind::Renamed, path, fields.next())
            }
            Some(("u ", rest)) => (ChangeKind::Conflict, rest.splitn(10, ' ').nth(9).unwrap_or(""), None),
            Some(("? ", path)) => (ChangeKind::Untracked, path, None),
            _ => continue,
        };
        if !path.is_empty() {
            git.changes.push(Change { path: path.to_string(), from: from.map(str::to_string), kind });
        }
    }
    git.head = oid.clone();
    if git.branch == "(detached)" || git.branch.is_empty() {
        git.branch = oid.chars().take(7).collect();
    }
    git
}

/// An ordinary entry's kind, by its `XY` (index, then worktree).
fn entry_kind(xy: &str) -> ChangeKind {
    if xy.contains('D') {
        ChangeKind::Deleted
    } else if xy.starts_with('A') {
        ChangeKind::Added
    } else {
        ChangeKind::Modified
    }
}

/// Each changed file's diff against `HEAD` (the index and the worktree both),
/// untracked files as new ones.
pub fn diffs(dir: &Path, changes: &[Change]) -> Vec<FileDiff> {
    // A repository without commits yet compares with the empty tree.
    let base = match git(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Some((true, _)) => "HEAD".to_string(),
        _ => git(dir, &["hash-object", "-t", "tree", "/dev/null"])
            .map(|(_, out)| String::from_utf8_lossy(&out).trim().to_string())
            .unwrap_or_default(),
    };
    changes
        .iter()
        .enumerate()
        .map(|(i, change)| {
            let body = if i >= MAX_FILES {
                DiffBody::Empty
            } else {
                let mut args = vec!["diff", "--no-color", "--no-ext-diff"];
                if change.kind == ChangeKind::Untracked {
                    // Exits 1 when they differ, as they always do.
                    args.extend(["--no-index", "--", "/dev/null", change.path.as_str()]);
                } else {
                    args.extend(["-M", base.as_str(), "--"]);
                    args.extend(change.from.as_deref());
                    args.push(change.path.as_str());
                }
                git(dir, &args).map_or(DiffBody::Empty, |(_, out)| body(&out))
            };
            FileDiff { change: change.clone(), body }
        })
        .collect()
}

/// A file's `git diff` output, from its first hunk.
fn body(out: &[u8]) -> DiffBody {
    let text = String::from_utf8_lossy(out);
    let Some(start) = text.find("\n@@").map(|i| i + 1).or_else(|| text.starts_with("@@").then_some(0)) else {
        let binary = text.lines().any(|l| l.starts_with("Binary files ") || l == "GIT binary patch");
        return if binary { DiffBody::Binary } else { DiffBody::Empty };
    };
    let hunks = &text[start..];
    if hunks.len() <= MAX_DIFF_BYTES {
        return DiffBody::Text { text: hunks.to_string(), cut: false };
    }
    let mut end = MAX_DIFF_BYTES;
    while !hunks.is_char_boundary(end) {
        end -= 1;
    }
    let end = hunks[..end].rfind('\n').map_or(end, |i| i + 1);
    DiffBody::Text { text: hunks[..end].to_string(), cut: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reads_the_branch_its_upstream_and_each_kind_of_change() {
        let out = [
            "# branch.oid 448d8f0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -1",
            "1 .M N... 100644 100644 100644 aaa bbb src/a b.rs",
            "1 A. N... 000000 100644 100644 000 bbb new.rs",
            "1 D. N... 100644 000000 000000 aaa 000 gone.rs",
            "2 R. N... 100644 100644 100644 aaa bbb R100 to.rs",
            "from.rs",
            "u UU N... 100644 100644 100644 100644 a b c both.rs",
            "? notes/todo.md",
            "",
        ]
        .join("\0");
        let git = parse_status(&out);
        assert_eq!((git.branch.as_str(), git.upstream.as_deref()), ("main", Some("origin/main")));
        assert_eq!((git.ahead, git.behind), (2, 1));
        let seen: Vec<(&str, Option<&str>, ChangeKind)> =
            git.changes.iter().map(|c| (c.path.as_str(), c.from.as_deref(), c.kind)).collect();
        assert_eq!(
            seen,
            [
                ("src/a b.rs", None, ChangeKind::Modified),
                ("new.rs", None, ChangeKind::Added),
                ("gone.rs", None, ChangeKind::Deleted),
                ("to.rs", Some("from.rs"), ChangeKind::Renamed),
                ("both.rs", None, ChangeKind::Conflict),
                ("notes/todo.md", None, ChangeKind::Untracked),
            ]
        );
        assert_eq!(git.summary(), "main · 5 modified · 1 untracked · 2 ahead, 1 behind origin/main");
    }

    #[test]
    fn a_detached_head_shows_its_commit_and_a_clean_tree_says_so() {
        let git = parse_status("# branch.oid 448d8f0abc\0# branch.head (detached)\0");
        assert_eq!(git.branch, "448d8f0");
        assert_eq!(git.summary(), "448d8f0 · clean · no upstream");
        let git = Git {
            branch: "main".into(),
            upstream: Some("origin/main".into()),
            changes: vec![Change { path: "a".into(), from: None, kind: ChangeKind::Modified }],
            ..Git::default()
        };
        assert_eq!(git.summary(), "main · 1 modified · up to date with origin/main");
    }

    #[test]
    fn a_diff_keeps_its_hunks_and_tells_binaries() {
        let out = b"diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(body(out), DiffBody::Text { text: "@@ -1 +1 @@\n-a\n+b\n".into(), cut: false });
        assert_eq!(body(b"diff --git a/i b/i\nBinary files a/i and b/i differ\n"), DiffBody::Binary);
        assert_eq!(body(b""), DiffBody::Empty);
        let long = format!("@@ -1 +1 @@\n{}", "+line\n".repeat(MAX_DIFF_BYTES / 6 + 10));
        let DiffBody::Text { text, cut } = body(long.as_bytes()) else { panic!("text") };
        assert!(cut && text.len() <= MAX_DIFF_BYTES && text.ends_with('\n'));
    }

    #[test]
    fn diffs_read_a_real_repository() {
        let dir = std::env::temp_dir().join(format!("sand-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        // Before any commit: everything is new, against the empty tree.
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let git = status(&dir).expect("a repository");
        assert_eq!(git.branch, "main");
        let read = diffs(&dir, &git.changes);
        assert!(matches!(&read[0].body, DiffBody::Text { text, .. } if text.contains("+one")));
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "a"]);
        std::fs::write(dir.join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(dir.join("b.txt"), "new\n").unwrap();
        let git = status(&dir).unwrap();
        let kinds: Vec<_> = git.changes.iter().map(|c| (c.path.as_str(), c.kind)).collect();
        assert_eq!(kinds, [("a.txt", ChangeKind::Modified), ("b.txt", ChangeKind::Untracked)]);
        let read = diffs(&dir, &git.changes);
        assert!(matches!(&read[0].body, DiffBody::Text { text, .. } if text.contains("-two\n+TWO")));
        assert!(matches!(&read[1].body, DiffBody::Text { text, .. } if text.contains("+new")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
