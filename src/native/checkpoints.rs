//! Optional per-turn working tree snapshots. Keep only the changed text in
//! memory. The index, Git refs and user's stash are never used as storage.
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use cap_std::fs::{Dir, Permissions};
use cap_tempfile::TempFile;

const FILE: usize = 128 * 1024;
const TOTAL: usize = 32 * 1024 * 1024;
const TURNS: usize = 10;

#[derive(Debug, PartialEq)]
pub struct Contents {
    pub text: String,
    permissions: Permissions,
}

#[derive(Debug)]
pub struct Change {
    pub path: String,
    pub before: Option<Contents>,
    pub after: Option<Contents>,
    pub restored: bool,
}

impl Change {
    fn bytes(&self) -> usize {
        self.before.iter().chain(&self.after).map(|c| c.text.len()).sum()
    }
}

#[derive(Debug)]
pub struct Checkpoint {
    root: PathBuf,
    dir: Dir,
    pub label: String,
    pub files: Vec<Change>,
    pub skipped: usize,
}

#[derive(Default, Debug)]
pub struct History {
    pub enabled: bool,
    pub open: bool,
    pub turns: VecDeque<Checkpoint>,
    pub selected: usize,
    pub file: usize,
    pub confirm: bool,
    pub compare: bool,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Toggle,
    Compare,
    Close,
    Turn(usize),
    File(usize),
    Ask,
    Cancel,
    Restore,
}

impl History {
    pub fn later_change(&self) -> Option<&Change> {
        let path = &self.turns.get(self.selected)?.files.get(self.file)?.path;
        self.turns.iter().take(self.selected).find_map(|turn| turn.files.iter().find(|f| f.path == *path))
    }

    pub fn record(&mut self, checkpoint: Checkpoint) {
        self.turns.push_front(checkpoint);
        let mut bytes = 0;
        let keep = self
            .turns
            .iter()
            .take(TURNS)
            .take_while(|turn| {
                bytes += turn.files.iter().map(Change::bytes).sum::<usize>();
                bytes <= TOTAL
            })
            .count();
        self.turns.truncate(keep);
        self.selected = 0;
        self.file = 0;
        self.compare = false;
        self.confirm = false;
        self.message = None;
    }

    pub fn act(&mut self, action: Action, workspace: &Path) {
        if !self.open {
            return;
        }
        self.message = None;
        if matches!(action, Action::File(_) | Action::Turn(_) | Action::Close) {
            self.compare = false;
        }
        match action {
            Action::Compare if self.later_change().is_some() => self.compare = !self.compare,
            Action::Toggle => self.enabled = !self.enabled,
            Action::Close => self.open = false,
            Action::Turn(i) if i < self.turns.len() => {
                self.selected = i;
                self.file = 0;
            }
            Action::File(i) => self.file = i,
            Action::Ask if !self.compare => {
                self.confirm = true;
                return;
            }
            Action::Restore if self.confirm => {
                if let Some(turn) = self.turns.get_mut(self.selected) {
                    self.message = Some(match turn.restore(workspace, self.file) {
                        Ok(()) => "Restored the working copy. The Git index is unchanged.".into(),
                        Err(error) => format!("Could not restore file: {error}"),
                    });
                }
            }
            _ => {}
        }
        self.confirm = false;
    }
}

pub struct Snapshot {
    root: PathBuf,
    dir: Dir,
    files: BTreeMap<String, Option<Contents>>,
    skipped: HashSet<String>,
}

// A Git path can refer to a removed file, a submodule, or a link into
// another mount. Reject links in every component and confine I/O to dir.
// None when a folder is missing, unless `create` makes it.
fn parent(dir: &Dir, path: &Path, create: bool) -> anyhow::Result<Option<Dir>> {
    let mut at = dir.try_clone()?;
    for part in path.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(name) = part else { anyhow::bail!("invalid path") };
        match at.symlink_metadata(name) {
            Ok(meta) => anyhow::ensure!(meta.is_dir(), "folder replaced"),
            Err(e) if e.kind() == ErrorKind::NotFound && create => at.create_dir(name)?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        at = at.open_dir(name)?;
    }
    Ok(Some(at))
}

fn read(dir: &Dir, name: &Path) -> anyhow::Result<Option<Contents>> {
    let meta = match dir.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(meta.is_file() && meta.len() <= FILE as u64, "unsupported file");
    let mut text = String::new();
    dir.open(name)?.take(FILE as u64 + 1).read_to_string(&mut text)?;
    anyhow::ensure!(text.len() <= FILE && !text.contains('\0'), "unsupported file");
    Ok(Some(Contents { text, permissions: meta.permissions() }))
}

fn listed(root: &Path) -> anyhow::Result<Vec<String>> {
    let paths = super::files::git_files(root).ok_or_else(|| anyhow::anyhow!("Checkpoints need a Git workspace"))?;
    anyhow::ensure!(paths.len() <= 10000, "Over 10,000 files in this workspace");
    Ok(paths
        .into_iter()
        .filter(|path| {
            !path.contains('�')
                && !path.chars().any(char::is_control)
                && Path::new(path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(s) if !s.eq_ignore_ascii_case(".git")))
        })
        .collect())
}

fn contents(dir: &Dir, path: &str) -> anyhow::Result<Option<Contents>> {
    let path = Path::new(path);
    let name = path.file_name().ok_or_else(|| anyhow::anyhow!("missing filename"))?;
    // A file goes with its folder.
    parent(dir, path, false)?.map_or(Ok(None), |parent| read(&parent, Path::new(name)))
}

impl Snapshot {
    pub fn start(root: PathBuf) -> anyhow::Result<Self> {
        let dir = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        let mut bytes = 0;
        let mut files = BTreeMap::new();
        let mut skipped = HashSet::new();
        for path in listed(&root)? {
            match contents(&dir, &path) {
                Ok(file) => {
                    bytes += file.as_ref().map_or(0, |f| f.text.len());
                    anyhow::ensure!(bytes <= TOTAL, "Workspace text exceeds 32 MiB");
                    files.insert(path, file);
                }
                Err(_) => {
                    skipped.insert(path);
                }
            }
        }
        Ok(Self { dir, root, files, skipped })
    }

    pub fn finish(mut self, label: String) -> anyhow::Result<Checkpoint> {
        // An untracked file newly visible to Git might previously have been
        // ignored. Allow reviewing it but never infer permission to delete it.
        for path in listed(&self.root)? {
            if !self.skipped.contains(&path) {
                self.files.entry(path).or_insert(None);
            }
        }
        let mut point =
            Checkpoint { root: self.root, dir: self.dir, label, files: vec![], skipped: self.skipped.len() };
        let mut bytes = 0;
        for (path, before) in self.files {
            let Ok(after) = contents(&point.dir, &path) else {
                point.skipped += 1;
                continue;
            };
            if before != after {
                let change = Change { path, before, after, restored: false };
                bytes += change.bytes();
                if bytes <= TOTAL { point.files.push(change) } else { point.skipped += 1 }
            }
        }
        Ok(point)
    }
}

impl Checkpoint {
    fn restore(&mut self, root: &Path, file: usize) -> anyhow::Result<()> {
        anyhow::ensure!(root == self.root, "workspace changed");
        let change = self.files.get_mut(file).ok_or_else(|| anyhow::anyhow!("file not found"))?;
        anyhow::ensure!(!change.restored, "already restored");
        let before = change.before.as_ref().ok_or_else(|| anyhow::anyhow!("no original file"))?;
        let path = Path::new(&change.path);
        let parent = match parent(&self.dir, path, false)? {
            Some(parent) => parent,
            None => {
                anyhow::ensure!(change.after.is_none(), "file changed again after this turn");
                parent(&self.dir, path, true)?.ok_or_else(|| anyhow::anyhow!("folder missing"))?
            }
        };
        let name = path.file_name().ok_or_else(|| anyhow::anyhow!("missing filename"))?;
        let mut tmp = TempFile::new(&parent)?;
        tmp.as_file_mut().set_permissions(before.permissions.clone())?;
        tmp.as_file_mut().write_all(before.text.as_bytes())?;
        tmp.as_file_mut().sync_all()?;
        anyhow::ensure!(read(&parent, Path::new(name))? == change.after, "file changed again after this turn");
        tmp.replace(name)?;
        change.restored = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        assert!(Command::new("git").arg("init").arg("-q").arg(tmp.path()).status().unwrap().success());
        tmp
    }

    #[test]
    fn restore_needs_confirmation_and_keeps_preexisting_edits_and_index() {
        let tmp = repo();
        let root = tmp.path();
        let file = root.join("a");
        fs::write(&file, "staged").unwrap();
        assert!(Command::new("git").args(["add", "a"]).current_dir(root).status().unwrap().success());
        fs::write(&file, "draft").unwrap();
        fs::write(root.join("binary"), [0, 1]).unwrap();
        fs::write(root.join("big"), vec![1; FILE + 1]).unwrap();
        let snapshot = Snapshot::start(root.into()).unwrap();
        fs::write(&file, "edited").unwrap();
        fs::write(root.join("new"), "also edited").unwrap();
        let mut history = History { open: true, ..Default::default() };
        history.record(snapshot.finish("change".into()).unwrap());
        assert_eq!(history.turns[0].skipped, 2);
        assert_eq!(history.turns[0].files.len(), 2);
        history.act(Action::Restore, root);
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
        history.act(Action::Ask, root);
        history.act(Action::Restore, root);
        assert_eq!(fs::read_to_string(file).unwrap(), "draft", "{:?}", history.message);
        assert_eq!(fs::read_to_string(root.join("new")).unwrap(), "also edited");
        let index = Command::new("git").args(["show", ":a"]).current_dir(root).output().unwrap();
        assert_eq!(index.stdout, b"staged");
    }

    #[test]
    fn comparing_turns_finds_the_same_file_and_cancels_confirmation() {
        let tmp = repo();
        let root = tmp.path();
        let file = root.join("a");
        fs::write(&file, "original").unwrap();
        let mut history = History { open: true, ..Default::default() };
        for label in ["first", "second", "third"] {
            let before = Snapshot::start(root.into()).unwrap();
            fs::write(&file, label).unwrap();
            history.record(before.finish(label.into()).unwrap());
        }
        history.act(Action::Turn(2), root);
        history.act(Action::Ask, root);
        history.act(Action::Compare, root);
        assert!(history.compare && !history.confirm);
        assert_eq!(history.later_change().unwrap().after.as_ref().unwrap().text, "third");
        history.act(Action::Restore, root);
        assert_eq!(fs::read_to_string(file).unwrap(), "third");
    }

    #[test]
    fn a_later_edit_or_recreation_prevents_a_restore() {
        let tmp = repo();
        let root = tmp.path();
        let file = root.join("a");
        fs::write(&file, "first").unwrap();
        let before = Snapshot::start(root.into()).unwrap();
        fs::remove_file(&file).unwrap();
        let mut deleted = before.finish("delete".into()).unwrap();
        fs::write(&file, "again").unwrap();
        assert!(deleted.restore(root, 0).is_err());
        let next = Snapshot::start(root.into()).unwrap();
        fs::write(&file, "second").unwrap();
        let mut point = next.finish("edit".into()).unwrap();
        fs::write(&file, "later").unwrap();
        assert!(point.restore(root, 0).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "later");
        fs::remove_file(&file).unwrap();
        deleted.restore(root, 0).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "first");
    }

    #[test]
    fn a_folder_deleted_in_a_turn_can_be_restored() {
        let tmp = repo();
        let root = tmp.path();
        fs::create_dir_all(root.join("nested/deep")).unwrap();
        for name in ["nested/deep/a", "nested/deep/b", "nested/c"] {
            fs::write(root.join(name), name).unwrap();
        }
        let snapshot = Snapshot::start(root.into()).unwrap();
        fs::remove_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested-new"), "kept").unwrap();
        let mut point = snapshot.finish("rm -r nested".into()).unwrap();
        let paths: Vec<_> = point.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!((paths, point.skipped), (vec!["nested-new", "nested/c", "nested/deep/a", "nested/deep/b"], 0));
        // One at a time: the folders come back with the first file in them.
        point.restore(root, 3).unwrap();
        assert!(!root.join("nested/deep/a").exists());
        point.restore(root, 2).unwrap();
        assert_eq!(fs::read_to_string(root.join("nested/deep/a")).unwrap(), "nested/deep/a");
        // A folder deleted after the turn that edited its file is not brought back.
        let before = Snapshot::start(root.into()).unwrap();
        fs::write(root.join("nested/deep/a"), "edited").unwrap();
        let mut edited = before.finish("edit".into()).unwrap();
        fs::remove_dir_all(root.join("nested")).unwrap();
        assert!(edited.restore(root, 0).is_err());
        assert!(!root.join("nested").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_folder_cannot_redirect_a_restore() {
        let tmp = repo();
        let outside = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/a"), "before").unwrap();
        let snapshot = Snapshot::start(root.into()).unwrap();
        fs::write(root.join("nested/a"), "after").unwrap();
        let mut point = snapshot.finish("edit".into()).unwrap();
        fs::rename(root.join("nested"), root.join("old")).unwrap();
        fs::write(outside.path().join("a"), "after").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("nested")).unwrap();
        assert!(point.restore(root, 0).is_err());
        assert_eq!(fs::read_to_string(outside.path().join("a")).unwrap(), "after");
    }
}
