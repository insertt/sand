//! Host preferences for future sand runs. Only the controls changed in
//! this dialog are written, leaving implicit defaults and overrides alone.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use tern_sdk::ui::{self, Node};
use toml_edit::DocumentMut;

use super::view::Msg;
use crate::config::{Attach, Config, NightlyUpdates};
use crate::harness::SBX_AGENTS;

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Open,
    Harness(String),
    Shell(bool),
    Native(bool),
    Limits(bool),
    Nightly(bool),
    Updates(NightlyUpdates),
    Cancel,
    Save,
}

#[derive(Clone, Debug, PartialEq)]
struct Defaults {
    harness: String,
    shell: bool,
    native: bool,
    limits: bool,
    nightly: bool,
    updates: NightlyUpdates,
}

#[derive(Debug)]
pub struct Dialog {
    path: PathBuf,
    source: String,
    harnesses: Vec<String>,
    original: Defaults,
    draft: Defaults,
    error: Option<String>,
}

fn read(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(source),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("Reading {}", path.display())),
    }
}

impl Dialog {
    pub fn open(path: PathBuf) -> Result<Self> {
        let source = read(&path)?;
        let config: Config =
            toml::from_str(&source).with_context(|| format!("Invalid config in {}", path.display()))?;
        let draft = Defaults {
            harness: config.default_harness().to_owned(),
            shell: config.attach.unwrap_or_default() == Attach::Shell,
            native: config.tern_native.unwrap_or(true),
            limits: config.usage_limits.unwrap_or(true),
            nightly: config.nightly.unwrap_or(false),
            updates: config.nightly_updates.unwrap_or_default(),
        };
        let mut harnesses: Vec<_> = SBX_AGENTS.iter().map(|s| s.to_string()).collect();
        harnesses.extend(config.harness.into_keys());
        harnesses.push(draft.harness.clone());
        harnesses.sort();
        harnesses.dedup();
        Ok(Self { path, source, harnesses, original: draft.clone(), draft, error: None })
    }

    /// Return true when the dialog should close.
    pub fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Harness(name) if self.harnesses.contains(&name) => self.draft.harness = name,
            Action::Harness(_) | Action::Open => return false,
            Action::Shell(on) => self.draft.shell = on,
            Action::Native(on) => self.draft.native = on,
            Action::Limits(on) => self.draft.limits = on,
            Action::Nightly(on) => self.draft.nightly = on,
            Action::Updates(mode) => self.draft.updates = mode,
            Action::Cancel => return true,
            Action::Save => match self.save() {
                Ok(()) => return true,
                Err(err) => self.error = Some(format!("{err:#}")),
            },
        }
        false
    }

    fn save(&self) -> Result<()> {
        let (old, new) = (&self.original, &self.draft);
        if old == new {
            return Ok(());
        }
        let mut doc = self.source.parse::<DocumentMut>()?;
        let mut set = |key: &str, mut value: toml_edit::Value| {
            if let Some(previous) = doc.get(key).and_then(|item| item.as_value()) {
                *value.decor_mut() = previous.decor().clone();
            }
            doc[key] = toml_edit::Item::Value(value);
        };
        if old.harness != new.harness {
            set("default_harness", new.harness.as_str().into());
        }
        if old.shell != new.shell {
            set("attach", (if new.shell { "shell" } else { "harness" }).into());
        }
        if old.native != new.native {
            set("tern_native", new.native.into());
        }
        if old.limits != new.limits {
            set("usage_limits", new.limits.into());
        }
        if old.nightly != new.nightly {
            set("nightly", new.nightly.into());
        }
        if old.updates != new.updates {
            set("nightly_updates", updates_value(new.updates).into());
        }
        let text = doc.to_string();
        toml::from_str::<Config>(&text)?;

        // Replace the target atomically, keeping a symlink to it intact.
        let path = match fs::canonicalize(&self.path) {
            Ok(path) => path,
            Err(e) if e.kind() == ErrorKind::NotFound && !self.path.is_symlink() => self.path.clone(),
            Err(e) => return Err(e.into()),
        };
        let dir = path.parent().context("Missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(text.as_bytes())?;
        if let Ok(meta) = path.metadata() {
            file.as_file().set_permissions(meta.permissions())?;
        }
        ensure!(read(&path)? == self.source, "Settings changed on disk. Reopen this dialog to load them.");
        file.persist(path).context("Could not save settings")?;
        Ok(())
    }
}

/// Makes `harness` the one a plain `sand` starts, if it is not already.
pub fn set_default_harness(path: &Path, harness: &str) -> Result<()> {
    let mut dialog = Dialog::open(path.to_path_buf())?;
    dialog.draft.harness = harness.to_owned();
    dialog.save()
}

fn updates_value(mode: NightlyUpdates) -> &'static str {
    match mode {
        NightlyUpdates::Ask => "ask",
        NightlyUpdates::Auto => "auto",
        NightlyUpdates::Off => "off",
    }
}

fn toggle(key: &str, label: &str, hint: &str, on: bool, action: fn(bool) -> Action) -> Node<Msg> {
    ui::switch(label)
        .key(key)
        .hint(hint)
        .on(on)
        .on_change(move |change| Msg::Settings(action(change.value.as_bool().unwrap_or(on))))
        .into()
}

impl Dialog {
    pub fn view(&self) -> Node<Msg> {
        let draft = &self.draft;
        let harness = ui::select()
            .key("harness")
            .options(self.harnesses.iter().map(|name| ui::SelectOption::new(name, name)).collect::<Vec<_>>())
            .value(&draft.harness)
            .on_change(|change| Msg::Settings(Action::Harness(change.value.as_str().unwrap_or_default().into())));
        let updates = ui::select()
            .key("updates")
            .option(ui::SelectOption::new("ask", "Ask first"))
            .option(ui::SelectOption::new("auto", "Automatic"))
            .option(ui::SelectOption::new("off", "Off"))
            .value(updates_value(draft.updates))
            .on_change(|change| {
                Msg::Settings(Action::Updates(match change.value.as_str() {
                    Some("auto") => NightlyUpdates::Auto,
                    Some("off") => NightlyUpdates::Off,
                    _ => NightlyUpdates::Ask,
                }))
            });
        let mut body = ui::col()
            .key("body")
            .gap("lg")
            .child(ui::field("Default harness").key("default").variant("row").child(harness))
            .child(toggle("shell", "Open a shell", "Start a shell instead of the agent.", draft.shell, Action::Shell))
            .child(ui::rule().key("surface"))
            .child(toggle(
                "native",
                "Native Tern interface",
                "Use sand’s chat in supported Tern panes.",
                draft.native,
                Action::Native,
            ))
            .child(toggle(
                "limits",
                "Show usage limits",
                "Read subscription limits with your sandboxes’ logins.",
                draft.limits,
                Action::Limits,
            ))
            .child(ui::rule().key("images"))
            .child(toggle(
                "nightly",
                "Nightly images",
                "Use nightly builds for new sandboxes.",
                draft.nightly,
                Action::Nightly,
            ))
            .child(
                ui::field("Nightly updates")
                    .key("downloads")
                    .variant("row")
                    .hint("Download newer images for nightly sandboxes.")
                    .child(updates),
            );
        if draft.shell || !draft.native {
            body = body.child(
                ui::text("To return to settings, run sand --native --no-shell in Tern.")
                    .key("return")
                    .tone("warning")
                    .prop("wrap", "word"),
            );
        }
        if let Some(error) = &self.error {
            body = body.child(ui::text(error.clone()).key("error").tone("error").prop("wrap", "word"));
        }
        let actions = ui::row()
            .key("actions")
            .gap("sm")
            .align("center")
            .child(ui::text("Applies to future runs").key("note").tone("muted").grow(1.0))
            .child(
                ui::button("Cancel")
                    .key("cancel")
                    .variant("quiet")
                    .keys(["esc"])
                    .on_click(Msg::Settings(Action::Cancel)),
            )
            .child(
                ui::button("Save")
                    .key("save")
                    .variant("primary")
                    .disabled(*draft == self.original)
                    .on_click(Msg::Settings(Action::Save)),
            );
        ui::overlay()
            .key("settings")
            .role("sand.settings")
            .anchor(ui::Anchor::Center)
            .size("md")
            .modal(true)
            .head("Sand settings")
            .child(body)
            .foot(actions)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_edited_defaults_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let extra = "[harness.work]\nattach = 'harness'\noverlay = { model = 'opus' }\n";
        fs::write(&path, format!("# shared\nnightly  = false # stable\n{extra}")).unwrap();
        let mut dialog = Dialog::open(path.clone()).unwrap();
        assert!(dialog.harnesses.contains(&"work".to_string()));
        dialog.apply(Action::Harness("work".into()));
        dialog.apply(Action::Nightly(true));
        dialog.apply(Action::Updates(NightlyUpdates::Auto));
        dialog.apply(Action::Shell(true));
        dialog.apply(Action::Limits(false));
        dialog.apply(Action::Native(false));
        dialog.apply(Action::Native(true));
        assert!(dialog.apply(Action::Save), "{:?}", dialog.error);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("# shared\nnightly  = true # stable\n"), "{saved}");
        assert!(saved.ends_with(extra));
        assert!(!saved.contains("tern_native"));
        assert_eq!(Dialog::open(path).unwrap().draft, dialog.draft);
    }

    #[test]
    fn cancel_and_unchanged_save_create_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/config.toml");
        let mut dialog = Dialog::open(path.clone()).unwrap();
        assert!(dialog.apply(Action::Save));
        dialog.apply(Action::Native(false));
        assert!(dialog.apply(Action::Cancel));
        assert!(!path.exists());
        let mut dialog = Dialog::open(path.clone()).unwrap();
        dialog.apply(Action::Native(false));
        assert!(dialog.apply(Action::Save));
        assert_eq!(fs::read_to_string(path).unwrap(), "tern_native = false\n");
    }

    #[test]
    fn external_edits_keep_the_dialog_open_and_the_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut dialog = Dialog::open(path.clone()).unwrap();
        dialog.apply(Action::Limits(false));
        fs::write(&path, "nightly =").unwrap();
        assert!(!dialog.apply(Action::Save));
        assert!(dialog.error.is_some());
        assert_eq!(fs::read_to_string(&path).unwrap(), "nightly =");
        assert!(Dialog::open(path).is_err());
    }

    #[test]
    fn the_modal_enables_save_only_for_changed_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let mut dialog = Dialog::open(dir.path().join("config.toml")).unwrap();
        let save_disabled = |dialog: &Dialog| {
            let view = dialog.view();
            assert_eq!(view.kind(), "overlay");
            assert_eq!(view.props()["modal"], true);
            let foot = view.child_nodes().iter().find(|node| node.props()["key"] == "foot").unwrap();
            let save = foot.child_nodes().iter().find(|node| node.props()["key"] == "save").unwrap();
            save.props()["disabled"].as_bool().unwrap()
        };
        assert!(save_disabled(&dialog));
        dialog.apply(Action::Harness("codex".into()));
        assert!(!save_disabled(&dialog));
        dialog.apply(Action::Harness("claude".into()));
        assert!(save_disabled(&dialog));
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_symlink_preserves_the_link_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("actual.toml");
        let link = dir.path().join("config.toml");
        fs::write(&target, "").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, &link).unwrap();
        let mut dialog = Dialog::open(link.clone()).unwrap();
        dialog.apply(Action::Nightly(true));
        assert!(dialog.apply(Action::Save));
        assert!(link.is_symlink());
        assert_eq!(target.metadata().unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_to_string(target).unwrap(), "nightly = true\n");
    }
}
