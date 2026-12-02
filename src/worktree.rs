//! Session worktrees (`--worktree`): a git worktree of the primary workspace
//! for one session, so that agents sharing a sandbox do not edit each other's
//! files. They live in sand's own directory for the sandbox rather than next
//! to the repository, where tools that do not read .gitignore would see a
//! second copy of it; that directory is mounted at the same path inside the
//! sandbox, so git's absolute links between worktree and repository hold on
//! both sides.
//!
//! Nothing in git says sand made them: the branch is named like any other and
//! sand sets no config. It tells its worktrees from the person's own by their
//! path alone, and keeps what it needs to know (whether it created the
//! branch) out of the repository and out of the sandbox's reach.

use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::lock;
use crate::paths::Dirs;
use crate::state;

const ADJECTIVES: &[&str] = &[
    "amber", "brave", "bright", "calm", "clever", "crisp", "eager", "fair", "gentle", "glad", "golden", "keen", "kind",
    "lively", "lucky", "merry", "mild", "nimble", "proud", "quick", "quiet", "rapid", "shy", "silver", "steady",
    "swift", "tidy", "vivid", "warm", "wise",
];
const NOUNS: &[&str] = &[
    "badger", "beaver", "crane", "falcon", "ferret", "finch", "fox", "gecko", "heron", "ibis", "koala", "lark",
    "lemur", "lynx", "marten", "moose", "newt", "otter", "owl", "panda", "puffin", "quail", "raven", "robin", "seal",
    "stoat", "swan", "tapir", "walrus", "wren",
];

/// What sand knows about a worktree it made.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    branch: String,
    /// sand created the branch, so it may delete it along with the worktree.
    branch_created: bool,
    created_at: u64,
}

/// The worktree a session runs in. `close` ends its use.
pub struct Worktree {
    /// Its directory's name, which `--worktree=NAME` and `sand worktree rm` take.
    pub name: String,
    pub path: PathBuf,
    /// The branch checked out in it when the session started.
    pub branch: String,
    repo: PathBuf,
    record: PathBuf,
    _lock: File,
}

/// What a worktree holds that removing it would lose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Changed and untracked files.
    pub changed: usize,
    /// Commits on its HEAD that no other branch, remote branch or tag has.
    pub commits: usize,
}

impl Work {
    pub fn is_empty(&self) -> bool {
        self.changed == 0 && self.commits == 0
    }

    pub fn describe(&self) -> String {
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        match (self.commits, self.changed) {
            (0, 0) => "nothing to keep".to_string(),
            (c, 0) => format!("{} not on any other branch", plural(c, "commit")),
            (0, f) => plural(f, "changed file"),
            (c, f) => format!("{} not on any other branch, {}", plural(c, "commit"), plural(f, "changed file")),
        }
    }
}

/// One of the sandbox's worktrees, as `sand worktree ls` shows it.
#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    /// A session runs in it.
    pub in_use: bool,
    pub work: Work,
}

pub enum Closed {
    Removed,
    /// Kept, with what it holds.
    Kept(Work),
}

/// The repository the primary workspace `primary` holds. Its git directory
/// must be inside the workspace, or the sandbox could not follow the
/// worktree's link to it.
pub fn repo_of(primary: &Path) -> Result<PathBuf> {
    let common = git(primary, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .with_context(|| format!("--worktree needs a git repository, and {} is not in one", primary.display()))?;
    let canonical = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if !canonical(Path::new(&common)).starts_with(canonical(primary)) {
        bail!(
            "--worktree needs the repository's git directory inside the workspace, and {}'s is {common}; \
             open the sandbox on the repository's top directory",
            primary.display()
        );
    }
    Ok(primary.to_path_buf())
}

/// Opens a worktree of `repo` for this session: `requested` when given (made
/// if missing, from the branch of that name or a new one at HEAD), else a new
/// one on a new branch at HEAD. Fails if another session uses it.
pub fn open(dirs: &Dirs, sandbox: &str, repo: &Path, requested: Option<&str>) -> Result<Worktree> {
    let root = dirs.worktrees_dir(sandbox);
    let records = dirs.worktree_records_dir(sandbox);
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    fs::create_dir_all(&records).with_context(|| format!("creating {}", records.display()))?;

    let (branch, name, held) = match requested {
        Some(branch) => {
            if branch.starts_with('-') || !git_ok(repo, &["check-ref-format", "--branch", branch]) {
                bail!("'{branch}' is not a valid branch name");
            }
            let name = dir_name(branch);
            let Some(held) = lock::try_hold(&records.join(format!("{name}.lock")))? else {
                bail!("worktree '{name}' is in use by another session of sandbox '{sandbox}'");
            };
            (branch.to_string(), name, held)
        }
        None => fresh_name(repo, &root, &records)?,
    };
    let path = root.join(&name);
    let record = records.join(format!("{name}.json"));

    let registered = registered(repo, &root)?;
    if let Some((_, current)) = registered.iter().find(|(p, _)| same_path(p, &path)) {
        // Kept from an earlier session: carry on in it, on whatever it has checked out.
        let branch = current.clone().unwrap_or(branch);
        return Ok(Worktree { name, path, branch, repo: repo.to_path_buf(), record, _lock: held });
    }
    if path.exists() {
        let _ = git(repo, &["worktree", "prune"]);
        if fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some()) {
            bail!("{} exists but is not a worktree of {}; move it away first", path.display(), repo.display());
        }
        let _ = fs::remove_dir(&path);
    }
    let target = path.to_string_lossy().into_owned();
    let exists = git_ok(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]);
    if exists {
        git(repo, &["worktree", "add", "--quiet", &target, &branch])?;
    } else {
        git(repo, &["worktree", "add", "--quiet", "-b", &branch, &target, "HEAD"])?;
    }
    let saved = Record { branch: branch.clone(), branch_created: !exists, created_at: state::now() };
    fs::write(&record, serde_json::to_string_pretty(&saved)?)
        .with_context(|| format!("writing {}", record.display()))?;
    Ok(Worktree { name, path, branch, repo: repo.to_path_buf(), record, _lock: held })
}

impl Worktree {
    /// Ends the session's use of the worktree: removed, with the branch sand
    /// made for it, when it holds nothing; else kept for a later session.
    pub fn close(self) -> Result<Closed> {
        let work = work_in(&self.path)?;
        if !work.is_empty() {
            return Ok(Closed::Kept(work));
        }
        remove_worktree(&self.repo, &self.path, &self.record, false)?;
        Ok(Closed::Removed)
    }
}

/// The sandbox's worktrees, with what each holds.
pub fn list(dirs: &Dirs, sandbox: &str, repo: &Path) -> Result<Vec<Entry>> {
    let root = dirs.worktrees_dir(sandbox);
    let records = dirs.worktree_records_dir(sandbox);
    let mut out = Vec::new();
    for (path, branch) in registered(repo, &root)? {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let in_use = lock::is_held(&records.join(format!("{name}.lock")));
        let work = work_in(&path).unwrap_or_default();
        out.push(Entry { name, path, branch, in_use, work });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Removes the worktree `name` (its directory name or branch). One that holds
/// work is only removed with `force`, losing that work; one in use never.
pub fn remove(dirs: &Dirs, sandbox: &str, repo: &Path, name: &str, force: bool) -> Result<Entry> {
    let entries = list(dirs, sandbox, repo)?;
    let Some(entry) = entries.into_iter().find(|e| e.name == name || e.branch.as_deref() == Some(name)) else {
        bail!("sandbox '{sandbox}' has no worktree named '{name}' (see `sand worktree ls`)");
    };
    let records = dirs.worktree_records_dir(sandbox);
    let Some(_held) = lock::try_hold(&records.join(format!("{}.lock", entry.name)))? else {
        bail!("worktree '{}' is in use by a running session", entry.name);
    };
    if !entry.work.is_empty() && !force {
        bail!(
            "worktree '{}' holds {}; pass --force to remove it anyway, losing that",
            entry.name,
            entry.work.describe()
        );
    }
    remove_worktree(repo, &entry.path, &records.join(format!("{}.json", entry.name)), force)?;
    Ok(entry)
}

/// Removes the worktrees that hold nothing and no session uses, before the
/// sandbox goes; answers the ones kept.
pub fn clean_up(dirs: &Dirs, sandbox: &str, repo: &Path) -> Vec<Entry> {
    let Ok(entries) = list(dirs, sandbox, repo) else { return Vec::new() };
    let records = dirs.worktree_records_dir(sandbox);
    let mut kept = Vec::new();
    for entry in entries {
        let removed = !entry.in_use
            && entry.work.is_empty()
            && lock::try_hold(&records.join(format!("{}.lock", entry.name))).ok().flatten().is_some_and(|_held| {
                remove_worktree(repo, &entry.path, &records.join(format!("{}.json", entry.name)), false).is_ok()
            });
        if !removed {
            kept.push(entry);
        }
    }
    kept
}

/// Removes the worktree at `path` and, when sand created it, its branch. With
/// `force` both go whatever they hold.
fn remove_worktree(repo: &Path, path: &Path, record_file: &Path, force: bool) -> Result<()> {
    let record: Option<Record> = fs::read_to_string(record_file).ok().and_then(|t| serde_json::from_str(&t).ok());
    let target = path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&target);
    git(repo, &args)?;
    if let Some(record) = record.filter(|r| r.branch_created) {
        let branch = record.branch;
        let only_here = || git(repo, &unique_commits_args(&branch, &branch)).ok().and_then(|n| n.parse::<usize>().ok());
        if force || only_here() == Some(0) {
            // Fails, and keeps the branch, while another worktree has it checked out.
            let _ = git(repo, &["branch", "-D", &branch]);
        }
    }
    let _ = fs::remove_file(record_file);
    let _ = fs::remove_file(record_file.with_extension("lock"));
    let _ = git(repo, &["worktree", "prune"]);
    Ok(())
}

/// What the worktree at `path` holds.
fn work_in(path: &Path) -> Result<Work> {
    let changed = git(path, &["status", "--porcelain"])?.lines().filter(|l| !l.trim().is_empty()).count();
    let branch = git(path, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|b| !b.is_empty());
    let args = match &branch {
        Some(branch) => unique_commits_args("HEAD", branch),
        None => {
            ["rev-list", "--count", "HEAD", "--not", "--branches", "--remotes", "--tags"].map(String::from).to_vec()
        }
    };
    let commits = git(path, &args)?.parse().unwrap_or(0);
    Ok(Work { changed, commits })
}

/// `git rev-list` counting the commits of `rev` that no branch but `branch`,
/// no remote branch and no tag has.
fn unique_commits_args(rev: &str, branch: &str) -> Vec<String> {
    // Applied to `--branches`, the pattern leaves out `refs/heads/`.
    let exclude = format!("--exclude={branch}");
    ["rev-list", "--count", rev, "--not", &exclude, "--branches", "--remotes", "--tags"].map(String::from).to_vec()
}

/// A random adjective-noun name that no branch, worktree or session has yet,
/// held for this session.
fn fresh_name(repo: &Path, root: &Path, records: &Path) -> Result<(String, String, File)> {
    let state = std::collections::hash_map::RandomState::new();
    for attempt in 0..64u64 {
        let mut hasher = state.build_hasher();
        hasher.write_u64(attempt);
        let pick = hasher.finish();
        let adjective = ADJECTIVES[(pick % ADJECTIVES.len() as u64) as usize];
        let noun = NOUNS[((pick >> 32) % NOUNS.len() as u64) as usize];
        let name = format!("{adjective}-{noun}");
        if root.join(&name).exists()
            || git_ok(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")])
        {
            continue;
        }
        if let Some(held) = lock::try_hold(&records.join(format!("{name}.lock")))? {
            return Ok((name.clone(), name, held));
        }
    }
    bail!("could not find a free name for a worktree; name one with --worktree=NAME")
}

/// A directory name for the worktree of `branch`: its slashes, and what
/// Windows does not allow in a file name, become dashes.
fn dir_name(branch: &str) -> String {
    branch.chars().map(|c| if matches!(c, '/' | '\\' | '<' | '>' | '|' | '"' | ':') { '-' } else { c }).collect()
}

/// The worktrees of `repo` under `root`, with the branch each has checked out.
fn registered(repo: &Path, root: &Path) -> Result<Vec<(PathBuf, Option<String>)>> {
    let out = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut found = Vec::new();
    for block in out.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch ") {
                branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            }
        }
        if let Some(path) = path.filter(|p| inside(p, root)) {
            found.push((path, branch));
        }
    }
    Ok(found)
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn inside(path: &Path, root: &Path) -> bool {
    let (path, root) = (canonical(path), canonical(root));
    path.starts_with(&root) && path != root
}

fn same_path(a: &Path, b: &Path) -> bool {
    canonical(a) == canonical(b)
}

fn git_command(dir: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    // Answers come from the repository as it is, not from a prompt.
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    cmd
}

/// Runs git in `dir` and answers its output, trimmed.
fn git(dir: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Result<String> {
    let shown: Vec<String> = args.iter().map(|a| a.as_ref().to_string_lossy().into_owned()).collect();
    let out = git_command(dir, args).output().context("running git (is it installed?)")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("`git {}` failed in {}: {}", shown.join(" "), dir.display(), err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_command(dir, args).output().is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        dirs: Dirs,
        repo: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.clone(), data: root.join("data"), config_file: root.join("c.toml") };
        let repo = root.join("proj");
        fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(&repo, args).unwrap();
        }
        fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-q", "-m", "first"]).unwrap();
        Fixture { _tmp: tmp, dirs, repo }
    }

    fn commit(dir: &Path, file: &str) {
        fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", "."]).unwrap();
        git(dir, &["commit", "-q", "-m", file]).unwrap();
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        git_ok(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
    }

    #[test]
    fn a_clean_worktree_goes_with_its_branch() {
        let f = fixture();
        let wt = open(&f.dirs, "s", &f.repo, None).unwrap();
        assert!(wt.path.starts_with(f.dirs.worktrees_dir("s")));
        assert!(wt.path.join("a.txt").exists());
        assert_eq!(wt.branch, wt.name);
        assert!(!wt.branch.contains("sand"));
        assert_eq!(git(&wt.path, &["branch", "--show-current"]).unwrap(), wt.branch);
        // git lists it, wherever it lives.
        let listed = git(&f.repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(listed.lines().filter_map(|l| l.strip_prefix("worktree ")).any(|p| same_path(Path::new(p), &wt.path)));
        let (path, branch) = (wt.path.clone(), wt.branch.clone());
        assert!(matches!(wt.close().unwrap(), Closed::Removed));
        assert!(!path.exists() && !branch_exists(&f.repo, &branch));
    }

    #[test]
    fn work_keeps_a_worktree_until_it_is_elsewhere() {
        let f = fixture();
        let wt = open(&f.dirs, "s", &f.repo, Some("feature/x")).unwrap();
        assert_eq!(wt.name, "feature-x");
        fs::write(wt.path.join("b.txt"), "b").unwrap();
        let Closed::Kept(work) = wt.close().unwrap() else { panic!("a changed file must keep it") };
        assert_eq!(work, Work { changed: 1, commits: 0 });

        // Resumed by name; a commit only it has keeps it too.
        let wt = open(&f.dirs, "s", &f.repo, Some("feature/x")).unwrap();
        git(&wt.path, &["add", "."]).unwrap();
        git(&wt.path, &["commit", "-q", "-m", "b"]).unwrap();
        let path = wt.path.clone();
        let Closed::Kept(work) = wt.close().unwrap() else { panic!("an unmerged commit must keep it") };
        assert_eq!(work, Work { changed: 0, commits: 1 });
        assert_eq!(work.describe(), "1 commit not on any other branch");

        // Once main has the commit there is nothing to keep.
        git(&f.repo, &["merge", "-q", "--ff-only", "feature/x"]).unwrap();
        let wt = open(&f.dirs, "s", &f.repo, Some("feature/x")).unwrap();
        assert!(matches!(wt.close().unwrap(), Closed::Removed));
        assert!(!path.exists() && !branch_exists(&f.repo, "feature/x"));
    }

    #[test]
    fn a_branch_sand_did_not_make_is_left_alone() {
        let f = fixture();
        git(&f.repo, &["branch", "mine"]).unwrap();
        let wt = open(&f.dirs, "s", &f.repo, Some("mine")).unwrap();
        assert!(matches!(wt.close().unwrap(), Closed::Removed));
        assert!(branch_exists(&f.repo, "mine"));
    }

    #[test]
    fn one_session_per_worktree() {
        let f = fixture();
        let wt = open(&f.dirs, "s", &f.repo, Some("x")).unwrap();
        let err = open(&f.dirs, "s", &f.repo, Some("x")).err().unwrap().to_string();
        assert!(err.contains("in use"), "{err}");
        let other = open(&f.dirs, "s", &f.repo, None).unwrap();
        assert_ne!(other.name, wt.name);
        let listed = list(&f.dirs, "s", &f.repo).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|e| e.in_use));
        let err = remove(&f.dirs, "s", &f.repo, "x", true).unwrap_err().to_string();
        assert!(err.contains("in use"), "{err}");
    }

    #[test]
    fn removal_needs_force_for_work() {
        let f = fixture();
        let wt = open(&f.dirs, "s", &f.repo, Some("x")).unwrap();
        commit(&wt.path, "c.txt");
        let path = wt.path.clone();
        assert!(matches!(wt.close().unwrap(), Closed::Kept(_)));
        assert_eq!(clean_up(&f.dirs, "s", &f.repo).len(), 1);
        let err = remove(&f.dirs, "s", &f.repo, "x", false).unwrap_err().to_string();
        assert!(err.contains("--force") && err.contains("1 commit"), "{err}");
        remove(&f.dirs, "s", &f.repo, "x", true).unwrap();
        assert!(!path.exists() && !branch_exists(&f.repo, "x"));
        assert!(list(&f.dirs, "s", &f.repo).unwrap().is_empty());
    }

    #[test]
    fn clean_up_removes_only_what_holds_nothing() {
        let f = fixture();
        let empty = open(&f.dirs, "s", &f.repo, Some("empty")).unwrap();
        let busy = open(&f.dirs, "s", &f.repo, Some("busy")).unwrap();
        fs::write(busy.path.join("d.txt"), "d").unwrap();
        // Ended without closing, as when sand is killed.
        drop(empty);
        drop(busy);
        let kept = clean_up(&f.dirs, "s", &f.repo);
        assert_eq!(kept.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["busy"]);
        assert!(!branch_exists(&f.repo, "empty"));
    }

    #[test]
    fn the_repository_must_be_inside_the_workspace() {
        let f = fixture();
        assert_eq!(repo_of(&f.repo).unwrap(), f.repo);
        fs::create_dir_all(f.repo.join("sub")).unwrap();
        let err = repo_of(&f.repo.join("sub")).unwrap_err().to_string();
        assert!(err.contains("top directory"), "{err}");
        let err = repo_of(&f.dirs.home).unwrap_err().to_string();
        assert!(err.contains("not in one"), "{err}");
        assert!(open(&f.dirs, "s", &f.repo, Some("-bad")).is_err());
    }
}
