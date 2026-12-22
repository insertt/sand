//! The models the person prefers (their favourites, and the default a new
//! session starts with), and how the model picker groups what it lists.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::model::{Choice, Setting, Transcript};
use super::view::model_icon;
use crate::paths::Dirs;
use crate::transcript::Settings;

/// A model of one harness. The name is kept to show it before that harness's
/// agent has listed its models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub harness: String,
    pub id: String,
    pub name: String,
}

impl Model {
    fn is(&self, harness: &str, id: &str) -> bool {
        self.harness == harness && self.id == id
    }
}

/// What a new session starts with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultModel {
    #[serde(flatten)]
    pub model: Model,
    /// The reasoning effort, as the agent's value and its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<(String, String)>,
}

impl DefaultModel {
    /// `Opus 5.6 · High`.
    pub fn label(&self) -> String {
        // An agent's effort can itself be called `Default`, which says nothing here.
        match &self.effort {
            Some((_, effort)) if !effort.eq_ignore_ascii_case("default") => format!("{} · {effort}", self.model.name),
            _ => self.model.name.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<DefaultModel>,
    pub favourites: Vec<Model>,
}

/// Beside the config file: these too are the person's, for every sandbox.
fn file(dirs: &Dirs) -> PathBuf {
    dirs.config_file.with_file_name("models.json")
}

fn read(path: &Path) -> Result<Preferences> {
    match fs::read(path) {
        Ok(text) => serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Preferences::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

impl Preferences {
    pub fn load(dirs: &Dirs) -> Result<Self> {
        read(&file(dirs))
    }

    /// Changes what is saved, keeping what other sessions saved meanwhile.
    /// A file that cannot be read is left as it is.
    pub fn update(dirs: &Dirs, change: impl FnOnce(&mut Self)) -> Result<Self> {
        let _held = crate::lock::hold(&dirs.locks_dir().join("models.lock"))?;
        let path = file(dirs);
        // Replace what a symlink points to, not the link.
        let path = fs::canonicalize(&path).unwrap_or(path);
        let mut preferences = read(&path)?;
        change(&mut preferences);
        let dir = path.parent().context("missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(&preferences)?)?;
        file.persist(&path).with_context(|| format!("writing {}", path.display()))?;
        Ok(preferences)
    }

    pub fn is_favourite(&self, harness: &str, id: &str) -> bool {
        self.favourites.iter().any(|m| m.is(harness, id))
    }

    pub fn is_default(&self, harness: &str, id: &str) -> bool {
        self.default.as_ref().is_some_and(|d| d.model.is(harness, id))
    }

    pub fn set_favourite(&mut self, model: Model, on: bool) {
        self.favourites.retain(|m| !m.is(&model.harness, &model.id));
        if on {
            self.favourites.push(model);
        }
    }

    /// What a new session of `harness` starts with, if the person set it.
    pub fn settings(&self, harness: &str) -> Option<Settings> {
        let default = self.default.as_ref().filter(|d| d.model.harness == harness)?;
        Some(Settings {
            model: Some(default.model.id.clone()),
            effort: default.effort.as_ref().map(|(value, _)| value.clone()),
        })
    }
}

/// What the model picker lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Favourites,
    /// The models of one maker, by its icon (`provider:anthropic`).
    Provider(String),
}

/// The name of the provider whose icon is `icon`.
pub fn provider_name(icon: &str) -> String {
    match icon.strip_prefix("provider:") {
        None => "Other models".into(),
        Some("openai") => "OpenAI".into(),
        Some("gemini") => "Google".into(),
        Some("xai") => "xAI".into(),
        Some("zai") => "Z.ai".into(),
        Some("deepseek") => "DeepSeek".into(),
        Some("minimax") => "MiniMax".into(),
        Some("kimi-code") => "Moonshot AI".into(),
        Some("qwen-portal") => "Qwen".into(),
        Some("nvidia") => "NVIDIA".into(),
        Some("openrouter") => "OpenRouter".into(),
        Some(id) => {
            let words = id.split('-').map(|word| {
                let mut chars = word.chars();
                chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
            });
            words.collect::<Vec<_>>().join(" ")
        }
    }
}

/// A model in the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// It runs in the other harness: picking it switches the conversation there.
    pub other: bool,
    pub harness: String,
    pub choice: Choice,
    pub icon: String,
}

impl Row {
    fn new(other: bool, harness: &str, choice: Choice) -> Self {
        let icon = model_icon(harness, &choice.id, &choice.name);
        Self { other, harness: harness.into(), choice, icon }
    }

    /// The model it stands for; `None` for the row that loads the other harness's.
    pub fn model(&self) -> Option<Model> {
        let Choice { id, name, .. } = &self.choice;
        (!id.is_empty()).then(|| Model { harness: self.harness.clone(), id: id.clone(), name: name.clone() })
    }
}

impl Transcript {
    /// Every model on offer, the agent's own (`harness`) first.
    fn model_rows(&self, harness: &str) -> Vec<Row> {
        let own = self.choices(Setting::Model).0.iter().map(|c| Row::new(false, harness, c.clone()));
        let other = self.other_harness.as_deref().unwrap_or_default();
        own.chain(self.other_models.iter().map(|c| Row::new(true, other, c.clone()))).collect()
    }

    /// The favourites this conversation can run, in the order they were added.
    /// The other harness's show before its models are loaded.
    fn favourite_rows(&self, rows: &[Row]) -> Vec<Row> {
        let other = self.other_harness.as_deref();
        let loaded = self.other_models.iter().any(|c| !c.id.is_empty());
        let favourites = self.preferences.favourites.iter();
        favourites
            .filter_map(|m| {
                rows.iter().find(|r| m.is(&r.harness, &r.choice.id)).cloned().or_else(|| {
                    let choice = Choice { id: m.id.clone(), name: m.name.clone(), description: None };
                    (!loaded && other == Some(m.harness.as_str())).then(|| Row::new(true, &m.harness, choice))
                })
            })
            .collect()
    }

    /// The icons of the providers whose models are on offer, a tab for each.
    pub fn model_providers(&self, harness: &str) -> Vec<String> {
        let mut icons: Vec<_> = self.model_rows(harness).into_iter().map(|r| r.icon).collect();
        // The same order whichever harness runs, with what has no known maker last.
        icons.sort_by_key(|icon| (!icon.starts_with("provider:"), icon.clone()));
        icons.dedup();
        icons
    }

    /// What the model picker lists: its tab's models, or while searching
    /// those of every tab that match.
    pub fn model_matches(&self, harness: &str) -> Vec<Row> {
        let Some(menu) = &self.model_menu else { return Vec::new() };
        let mut rows = self.model_rows(harness);
        let favourites = self.favourite_rows(&rows);
        let query = menu.query.to_lowercase();
        if query.trim().is_empty() {
            return match &menu.tab {
                Tab::Favourites => favourites,
                Tab::Provider(icon) => rows.into_iter().filter(|r| r.icon == *icon).collect(),
            };
        }
        let unlisted: Vec<_> = favourites.into_iter().filter(|f| !rows.contains(f)).collect();
        rows.extend(unlisted);
        rows.retain(|r| {
            let maker = provider_name(&r.icon);
            let hay = format!("{} {maker} {} {}", r.harness, r.choice.name, r.choice.id).to_lowercase();
            query.split_whitespace().all(|word| hay.contains(word))
        });
        rows
    }

    /// The tab the picker opens on: the favourites, once there are any, else
    /// the provider of the model in use.
    pub fn first_model_tab(&self, harness: &str) -> Tab {
        let rows = self.model_rows(harness);
        if !self.favourite_rows(&rows).is_empty() {
            return Tab::Favourites;
        }
        let (_, current) = self.choices(Setting::Model);
        let row = rows.iter().find(|r| !r.other && Some(r.choice.id.as_str()) == current).or(rows.first());
        row.map_or(Tab::Favourites, |r| Tab::Provider(r.icon.clone()))
    }

    /// The model and effort in use, as a default for new sessions.
    pub fn as_default(&self, harness: &str) -> Option<DefaultModel> {
        let (_, id) = self.choices(Setting::Model);
        let id = id.filter(|id| !id.is_empty())?.to_string();
        let name = self.model_name().unwrap_or(&id).to_string();
        let effort = self.option(Setting::Effort).filter(|o| !o.current.is_empty());
        let effort = effort.map(|o| (o.current.clone(), o.current_name().to_string()));
        Some(DefaultModel { model: Model { harness: harness.into(), id, name }, effort })
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::ModelMenu;
    use super::*;
    use serde_json::json;

    fn model(harness: &str, id: &str) -> Model {
        Model { harness: harness.into(), id: id.into(), name: id.to_uppercase() }
    }

    fn dirs(dir: &Path) -> Dirs {
        Dirs { home: dir.into(), data: dir.join("data"), config_file: dir.join("config/config.toml") }
    }

    #[test]
    fn preferences_last_and_an_unreadable_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        fs::create_dir_all(dirs.locks_dir()).unwrap();
        assert_eq!(Preferences::load(&dirs).unwrap(), Preferences::default());
        Preferences::update(&dirs, |p| p.set_favourite(model("claude", "opus"), true)).unwrap();
        let effort = Some(("high".to_string(), "High".to_string()));
        let default = DefaultModel { model: model("codex", "gpt"), effort };
        Preferences::update(&dirs, |p| p.default = Some(default)).unwrap();
        let saved = Preferences::load(&dirs).unwrap();
        assert!(saved.is_favourite("claude", "opus") && !saved.is_favourite("codex", "opus"));
        assert_eq!(saved.settings("codex"), Some(Settings { model: Some("gpt".into()), effort: Some("high".into()) }));
        assert_eq!(saved.settings("claude"), None, "another harness starts as it does");

        fs::write(file(&dirs), "{").unwrap();
        assert!(Preferences::update(&dirs, |p| p.default = None).is_err());
        assert_eq!(fs::read_to_string(file(&dirs)).unwrap(), "{");
    }

    #[test]
    fn tabs_group_the_models_by_provider_and_a_search_covers_them_all() {
        let mut t = Transcript::default();
        t.set_models(&json!({"currentModelId": "opus", "availableModels": [
            {"modelId": "opus", "name": "Opus"}, {"modelId": "sonnet", "name": "Sonnet"}]}));
        t.other_harness = Some("codex".into());
        t.other_models = vec![Choice { id: String::new(), name: "Load Codex models…".into(), description: None }];
        assert_eq!(t.model_providers("claude"), ["provider:anthropic", "provider:openai"]);
        assert_eq!(t.first_model_tab("claude"), Tab::Provider("provider:anthropic".into()));

        let shown = |t: &mut Transcript, tab: Tab, query: &str| {
            t.model_menu = Some(ModelMenu { query: query.into(), active: 0, tab });
            t.model_matches("claude").into_iter().map(|r| r.choice.name).collect::<Vec<_>>()
        };
        let openai = Tab::Provider("provider:openai".into());
        assert_eq!(shown(&mut t, Tab::Provider("provider:anthropic".into()), ""), ["Opus", "Sonnet"]);
        assert_eq!(shown(&mut t, openai.clone(), ""), ["Load Codex models…"]);
        assert!(shown(&mut t, Tab::Favourites, "").is_empty());

        // A favourite of the other harness shows before its models are loaded;
        // one of a harness this conversation cannot move to does not.
        for m in [model("codex", "gpt"), model("claude", "sonnet"), model("opencode", "x")] {
            t.preferences.set_favourite(m, true);
        }
        assert_eq!(t.first_model_tab("claude"), Tab::Favourites);
        assert_eq!(shown(&mut t, Tab::Favourites, ""), ["GPT", "Sonnet"]);
        assert_eq!(shown(&mut t, Tab::Favourites, "opus"), ["Opus"], "a search looks everywhere");
        assert_eq!(shown(&mut t, openai.clone(), "gpt"), ["GPT"]);
        // Loaded, only what is still offered.
        t.other_models = vec![Choice { id: "new".into(), name: "New".into(), description: None }];
        assert_eq!(shown(&mut t, Tab::Favourites, ""), ["Sonnet"]);
    }
}
