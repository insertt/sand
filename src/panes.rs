//! Tern panes for the agent, and Tern's own dialog for sand's questions.
//!
//! When sand runs in a Tern pane, the agent can ask for the panes of that
//! window (`tern_ls`) and for the text one of them shows (`host_capture`).
//! sand runs the `tern` command line on the host for it; the sandbox has
//! neither `tern` nor Tern's socket. Listing shows names alone; reading a
//! pane is asked about first, once per pane for the session.
//!
//! sand's questions (a host to allow, a directory to mount, a pane to read)
//! are asked in Tern itself when it can: a card at the top of sand's own
//! pane, which sand draws and its Tern plugin (installed by sand) answers.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::attention;
use crate::network::Answer;

/// Runs `tern` on the host with these arguments; answers its standard output.
pub type Tern = Box<dyn Fn(&[&str]) -> Result<String, String> + Send>;

/// At most this much of a pane's text goes to the agent: the end of it, where
/// the latest output is.
pub const MAX_CAPTURE: usize = 256 * 1024;

/// How long a question in Tern waits for an answer before it counts as declined.
const DIALOG_TIMEOUT: Duration = Duration::from_secs(300);

/// The block sand runs in, when sand runs in a Tern pane.
pub fn own_pane() -> Option<String> {
    std::env::var("TERN_PANE").ok().filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// `tern` on the host, when sand runs in a Tern pane: commands then work on
/// that pane's window.
pub fn host_tern() -> Option<Tern> {
    own_pane()?;
    let bin = std::env::var_os("SAND_TERN").filter(|b| !b.is_empty()).unwrap_or_else(|| OsString::from("tern"));
    Some(Box::new(move |args: &[&str]| run_tern(&bin, args)))
}

fn run_tern(bin: &OsString, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("tern: {err}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        Err(if said.is_empty() { format!("tern {} failed ({})", args.join(" "), out.status) } else { said.into() })
    }
}

/// Runs `launch`, the arguments of an interactive `sbx exec`, in a split right
/// of `pane`. Tern quotes the words after `--` for the user's shell.
pub fn sandbox_shell(tern: &Tern, pane: &str, sbx: &crate::sbx::Sbx, launch: &[OsString]) -> Result<(), String> {
    let path = std::path::Path::new(sbx.program());
    // Tern can start in a different host directory. Keep a relative SAND_SBX
    // path pointing at the CLI we started with, and leave bare names on PATH.
    let path = if path.components().count() > 1 {
        std::path::absolute(path).map_err(|e| e.to_string())?
    } else {
        path.to_owned()
    };
    let bin = path.to_str().ok_or("Tern needs a UTF-8 path to sbx")?;
    let mut args = vec!["split", pane, "right", "--", bin];
    for word in launch {
        args.push(word.to_str().ok_or("Tern needs a UTF-8 path to the working directory")?);
    }
    tern(&args)?;
    Ok(())
}

/// One block of the window, as `tern ls --json` lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pane {
    pub id: u64,
    pub session: String,
    pub tab: u64,
    pub title: String,
    pub cwd: Option<String>,
    pub program: Option<String>,
    pub focused: bool,
    pub live: bool,
    /// Its program has ended (Tern keeps a block whose program failed open to read).
    pub exited: bool,
    /// Its size in cells, columns by rows.
    pub size: Option<(u64, u64)>,
    /// When it floats as a picture in picture: the pane it floats over, and the corner.
    pub pip: Option<(u64, String)>,
}

/// One tab of the window and how its split panes are laid out (floating panes
/// are not in `layout`; their `pip` says what they float over).
#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub session: String,
    pub number: u64,
    pub shown: bool,
    pub zoomed: bool,
    pub panes: Vec<u64>,
    pub layout: Option<Layout>,
}

/// A tab's split tree, as `tern ls --json` gives it: `side_by_side` splits put
/// `a` left of `b` (what `tern split … right` makes), the others `a` above `b`
/// (`down`); `ratio` is `a`'s share.
#[derive(Clone, Debug, PartialEq)]
pub enum Layout {
    Pane(u64),
    Split { side_by_side: bool, ratio: f64, a: Box<Layout>, b: Box<Layout> },
}

impl Layout {
    fn parse(v: &Value) -> Option<Self> {
        if let Some(id) = v.get("Leaf").and_then(Value::as_u64) {
            return Some(Self::Pane(id));
        }
        let split = v.get("Split")?;
        Some(Self::Split {
            side_by_side: split.get("axis").and_then(Value::as_str) == Some("Row"),
            ratio: split.get("ratio").and_then(Value::as_f64).unwrap_or(0.5).clamp(0.0, 1.0),
            a: Box::new(Self::parse(split.get("a")?)?),
            b: Box::new(Self::parse(split.get("b")?)?),
        })
    }

    fn holds(&self, id: u64) -> bool {
        match self {
            Self::Pane(p) => *p == id,
            Self::Split { a, b, .. } => a.holds(id) || b.holds(id),
        }
    }
}

/// The window as `tern ls --json` lists it: its blocks, and its tabs' layouts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
    pub panes: Vec<Pane>,
    pub tabs: Vec<Tab>,
}

impl Pane {
    /// How the pane is named to the person and the agent.
    pub fn label(&self) -> String {
        let title = one_line(&self.title, 120);
        let title = if title.is_empty() { "untitled".to_string() } else { title };
        format!("\u{201c}{title}\u{201d} (session {}, tab {})", one_line(&self.session, 60), self.tab)
    }
}

/// The blocks of the window's sessions in `tern ls --json`; `None` when it
/// does not read as such a listing.
pub fn parse_ls(json: &str) -> Option<Vec<Pane>> {
    parse_window(json).map(|w| w.panes)
}

/// The window's blocks and its tabs' layouts in `tern ls --json`; `None` when
/// it does not read as such a listing.
pub fn parse_window(json: &str) -> Option<Window> {
    let parsed: Value = serde_json::from_str(json).ok()?;
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let flag = |v: &Value, key: &str| v.get(key).and_then(Value::as_bool).unwrap_or(false);
    let mut window = Window::default();
    for session in parsed.get("sessions")?.as_array()? {
        let name =
            text(session, "name").or_else(|| session.get("id").map(|id| id.to_string())).unwrap_or_else(|| "?".into());
        for tab in session.get("tabs").and_then(Value::as_array).into_iter().flatten() {
            let number = tab.get("number").and_then(Value::as_u64).unwrap_or(0);
            let mut ids = Vec::new();
            for block in tab.get("blocks").and_then(Value::as_array).into_iter().flatten() {
                let Some(id) = block.get("id").and_then(Value::as_u64) else { continue };
                ids.push(id);
                let cells = |key: &str| block.get(key).and_then(Value::as_u64);
                let pip = block.get("pip").and_then(|p| {
                    let owner = p.get("owner").and_then(Value::as_u64)?;
                    Some((owner, text(p, "corner").unwrap_or_default()))
                });
                window.panes.push(Pane {
                    id,
                    session: name.clone(),
                    tab: number,
                    title: text(block, "title").unwrap_or_default(),
                    cwd: text(block, "cwd"),
                    program: text(block, "command").or_else(|| text(block, "program")),
                    focused: block.get("focused").and_then(Value::as_bool).unwrap_or(false),
                    live: block.get("live").and_then(Value::as_bool).unwrap_or(true),
                    exited: block.get("exited").is_some_and(|e| !e.is_null()),
                    size: cells("cols").zip(cells("rows")),
                    pip,
                });
            }
            window.tabs.push(Tab {
                session: name.clone(),
                number,
                shown: flag(tab, "shown"),
                zoomed: flag(tab, "zoomed"),
                panes: ids,
                layout: tab.get("splits").and_then(Layout::parse),
            });
        }
    }
    Some(window)
}

/// The listing the agent reads: tab by tab, how its panes are laid out, one
/// pane a line with its id first; `started` are the panes the agent's own
/// commands opened, which host_run can place new ones beside.
pub fn listing(window: &Window, own: Option<&str>, started: &HashSet<u64>) -> String {
    if window.panes.is_empty() {
        return "Tern shows no panes in this window.".into();
    }
    let mut out = String::from(
        "Panes of the Tern window sand runs in, tab by tab, laid out as Tern shows them (sizes in columns×rows). \
         Read one with host_capture and its id; the user is asked first. host_run places a new pane beside this \
         agent's own pane or one marked \"beside\" when the user chooses to run it in a pane: \"right\" splits it in \
         half side by side, \"down\" in half one above the other, \"float\" floats over it.\n",
    );
    let line = |pane: &Pane| {
        let mut notes = Vec::new();
        if own == Some(pane.id.to_string().as_str()) {
            notes.push("this agent's own pane".to_string());
        }
        if started.contains(&pane.id) {
            notes.push("opened by host_run, usable as beside".into());
        }
        if let Some((owner, corner)) = &pane.pip {
            let corner = match corner.as_str() {
                "tl" => " in the top left corner",
                "tr" => " in the top right corner",
                "bl" => " in the bottom left corner",
                "br" => " in the bottom right corner",
                _ => "",
            };
            notes.push(format!("floating over {owner}{corner}"));
        }
        if pane.focused {
            notes.push("focused".into());
        }
        if !pane.live || pane.exited {
            notes.push("exited".into());
        }
        if let Some(program) = &pane.program {
            // A line break shown as one: host_run puts the shell after the command on a line of its own.
            notes.push(format!("runs {}", one_line(&program.replace('\n', " \u{21b5} "), 80)));
        }
        if let Some(cwd) = &pane.cwd {
            notes.push(format!("in {}", one_line(cwd, 120)));
        }
        let title = one_line(&pane.title, 120);
        let mut text = format!("{}: \u{201c}{}\u{201d}", pane.id, if title.is_empty() { "untitled" } else { &title });
        if let Some((cols, rows)) = pane.size {
            text.push_str(&format!(" {cols}×{rows}"));
        }
        if !notes.is_empty() {
            text.push_str(&format!(" [{}]", notes.join(", ")));
        }
        text
    };
    let find = |id: u64| window.panes.iter().find(|p| p.id == id);
    for tab in &window.tabs {
        let mut state = Vec::new();
        if tab.shown {
            state.push("shown");
        }
        if tab.zoomed {
            state.push("zoomed to its focused pane");
        }
        let state = if state.is_empty() { String::new() } else { format!(" ({})", state.join(", ")) };
        out.push_str(&format!("Session {}, tab {}{state}:\n", one_line(&tab.session, 60), tab.number));
        if let Some(layout) = &tab.layout {
            tree(&mut out, layout, 1, &|id| find(id).map(line));
        }
        // Floating panes, and any the layout does not hold.
        for id in tab.panes.iter().filter(|id| !tab.layout.as_ref().is_some_and(|l| l.holds(**id))) {
            if let Some(pane) = find(*id) {
                out.push_str(&format!("  - {}\n", line(pane)));
            }
        }
    }
    out
}

/// A layout as an indented list: each split names how it divides, then its two sides.
fn tree(out: &mut String, layout: &Layout, depth: usize, line: &dyn Fn(u64) -> Option<String>) {
    let indent = "  ".repeat(depth);
    match layout {
        Layout::Pane(id) => {
            let text = line(*id).unwrap_or_else(|| format!("{id}"));
            out.push_str(&format!("{indent}- {text}\n"));
        }
        Layout::Split { side_by_side, ratio, a, b } => {
            let a_share = (ratio * 100.0).round() as u32;
            let how = if *side_by_side {
                format!("side by side, left {a_share}% | right {}%", 100 - a_share)
            } else {
                format!("one above the other, top {a_share}% / bottom {}%", 100 - a_share)
            };
            out.push_str(&format!("{indent}- {how}:\n"));
            tree(out, a, depth + 1, line);
            tree(out, b, depth + 1, line);
        }
    }
}

/// How many of a pane's last lines a capture of its scrollback returns when
/// the agent does not say: enough for a test run's end, without its whole log.
pub const DEFAULT_CAPTURE_LINES: usize = 200;

/// The lines of `text` the agent asked for: `lines` of them (all when `None`)
/// ending `offset` lines before the last, so that it can page back through a
/// long log. Trailing blank lines (an empty screen's rest) are not counted.
/// With a note on which lines these are, when they are not all of them.
pub fn window(text: &str, lines: Option<usize>, offset: usize) -> (String, Option<String>) {
    let all: Vec<&str> = text.trim_end().lines().collect();
    let total = all.len();
    let end = total.saturating_sub(offset);
    let start = lines.map_or(0, |n| end.saturating_sub(n));
    let mut shown = all[start..end].join("\n");
    if !shown.is_empty() {
        shown.push('\n');
    }
    if start == 0 && end == total {
        return (shown, None);
    }
    let range = if start == end { "no lines".to_string() } else { format!("lines {}-{}", start + 1, end) };
    let mut note = format!("[{range} of {total}");
    if start > 0 {
        note.push_str(&format!("; offset {} reads the ones before", total - start));
    }
    note.push(']');
    (shown, Some(note))
}

/// The last `max` bytes of `text`, cut at a line start where one is near,
/// and whether anything was cut.
pub fn tail(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let rest = &text[start..];
    match rest.find('\n') {
        Some(at) if at < 4096 => (&rest[at + 1..], true),
        _ => (rest, true),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &words[..at]),
        None => words,
    }
}

/// sand's Tern plugin: it answers the card's links and styles the card.
const PLUGIN_ID: &str = "sand";
const PLUGIN_FILES: &[(&str, &str)] = &[
    ("plugin.toml", include_str!("../assets/tern-plugin/plugin.toml")),
    ("window.luau", include_str!("../assets/tern-plugin/window.luau")),
    ("styles.css", include_str!("../assets/tern-plugin/styles.css")),
];
const ASK_SUFFIX: &str = "sand-ask";
const ANSWER_SUFFIX: &str = "sand-answer";
const VIEW_SUFFIX: &str = "sand-view";
/// The card's own style sheet, scoped to its surface.
const CARD_CSS: &str = r#"
/* Every open question: its card, or minimized its icon in the tray above the cards. */
[data-id="sa-stack"] {
  position: absolute; left: 14px; right: 26px; top: 10px;
  display: flex; flex-direction: column; gap: 8px;
}
[data-id="sa-tray"] { display: flex; flex-direction: row; justify-content: flex-end; gap: 6px; }
/* The auto-approve toggle: always the last icon, at the pane's top right; amber while on. */
[data-id="sa-auto"] {
  order: 99; width: 32px; height: 32px; border-radius: 16px; background: var(--pop-bg);
  box-shadow: 0 0 0 1px rgb(from var(--t1, #888) r g b / 18%), 0 4px 14px rgba(0,0,0,.35);
}
[data-id="sa-auto"][data-on="true"], [data-id="sa-auto"].on, [data-id="sa-auto"][aria-pressed="true"] {
  color: var(--warn);
  box-shadow: 0 0 0 1px rgb(from var(--warn) r g b / 70%), 0 4px 14px rgba(0,0,0,.35);
}
[data-id="sa-tray"]:empty { display: none; }
[data-id^="sa-ask-"] {
  background: var(--pop-bg); box-shadow: 0 6px 24px rgba(0,0,0,.4);
  animation: sa-appear 2.2s ease-out;
}
/* Noticed when it comes: in from the top, with an amber ring that pulses twice and settles. */
@keyframes sa-appear {
  0% { transform: translateY(-8px); opacity: 0; box-shadow: 0 0 0 0 rgb(from var(--warn) r g b / 0%), 0 6px 24px rgba(0,0,0,.4); }
  12% { transform: none; opacity: 1; box-shadow: 0 0 0 3px rgb(from var(--warn) r g b / 70%), 0 6px 24px rgba(0,0,0,.4); }
  35% { box-shadow: 0 0 0 7px rgb(from var(--warn) r g b / 0%), 0 6px 24px rgba(0,0,0,.4); }
  55% { box-shadow: 0 0 0 3px rgb(from var(--warn) r g b / 60%), 0 6px 24px rgba(0,0,0,.4); }
  80% { box-shadow: 0 0 0 7px rgb(from var(--warn) r g b / 0%), 0 6px 24px rgba(0,0,0,.4); }
  100% { box-shadow: 0 6px 24px rgba(0,0,0,.4); }
}
[data-id^="sa-allow-"] { background: var(--ok); border-color: var(--ok); color: #fff; }
[data-id^="sa-all-"], [data-id^="sa-allpane-"] { color: var(--warn); box-shadow: inset 0 0 0 1px rgb(from var(--warn) r g b / 45%); }
[data-id^="sa-pane-"] { color: var(--ok); box-shadow: inset 0 0 0 1px rgb(from var(--ok) r g b / 45%); }
[data-id^="sa-deny-"] { color: var(--bad); box-shadow: inset 0 0 0 1px rgb(from var(--bad) r g b / 45%); }
[data-id^="sa-pill-"] {
  width: 32px; height: 32px; border-radius: 16px;
  color: var(--warn); background: var(--pop-bg);
  box-shadow: 0 0 0 1px rgb(from var(--warn) r g b / 55%), 0 4px 14px rgba(0,0,0,.35);
  animation: sa-pulse 1.6s ease-in-out infinite;
}
@keyframes sa-pulse {
  0%, 100% { box-shadow: 0 0 0 1px rgb(from var(--warn) r g b / 55%), 0 4px 14px rgba(0,0,0,.35); }
  50% { box-shadow: 0 0 0 4px rgb(from var(--warn) r g b / 30%), 0 4px 14px rgba(0,0,0,.35); }
}
"#;

/// The plugin's version, as its manifest says it.
fn plugin_version() -> &'static str {
    PLUGIN_FILES[0]
        .1
        .lines()
        .find_map(|l| l.strip_prefix("version = ").map(|v| v.trim().trim_matches('"')))
        .unwrap_or_default()
}

/// The version of plugin `sand` Tern lists ready, from `tern plugin list --json`.
fn ready_version(listed: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(listed).ok()?;
    parsed["plugins"].as_array()?.iter().find_map(|p| {
        (p["id"] == PLUGIN_ID && p["status"] == "ready").then(|| p["version"].as_str().unwrap_or_default().to_string())
    })
}

/// Whether Tern lists plugin `sand` ready at this version.
fn plugin_ready(listed: &str) -> bool {
    ready_version(listed).as_deref() == Some(plugin_version())
}

/// Whether two plugin versions speak the same links: the same major version.
fn same_major(a: &str, b: &str) -> bool {
    let major = |v: &str| v.split('.').next().unwrap_or_default().to_string();
    !a.is_empty() && major(a) == major(b)
}

/// Makes sure Tern runs sand's plugin at this build's version: installs or
/// updates it in Tern's plugins folder when not. A plugin `sand` already
/// ready at this version (installed, or linked while developing) is left as is.
fn ensure_plugin(tern: &Tern) -> Result<(), String> {
    if tern(&["plugin", "list", "--json"]).is_ok_and(|l| plugin_ready(&l)) {
        return Ok(());
    }
    let dir = tern(&["plugin", "dir", "--json"])?;
    let dir: Value = serde_json::from_str(&dir).map_err(|e| format!("tern plugin dir: {e}"))?;
    let plugins = PathBuf::from(dir["dir"].as_str().ok_or("tern plugin dir named no folder")?);
    // Linked from elsewhere (`tern plugin link`, while developing): not sand's to
    // overwrite, and used as it is while it speaks the same links.
    if plugins.join(format!("{PLUGIN_ID}.path")).exists() {
        let linked = tern(&["plugin", "list", "--json"]).ok().as_deref().and_then(ready_version);
        return match linked {
            Some(v) if same_major(&v, plugin_version()) => Ok(()),
            _ => Err(format!("plugin {PLUGIN_ID} is linked at another version; `tern plugin unlink {PLUGIN_ID}`")),
        };
    }
    let dir = plugins.join(PLUGIN_ID);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // Files of an earlier version that this one no longer has would still load.
    let _ = fs::remove_file(dir.join("host.luau"));
    for (name, text) in PLUGIN_FILES {
        fs::write(dir.join(name), text).map_err(|e| format!("{}: {e}", dir.join(name).display()))?;
    }
    tern(&["plugin", "reload", PLUGIN_ID])?;
    if tern(&["plugin", "list", "--json"]).is_ok_and(|l| plugin_ready(&l)) {
        Ok(())
    } else {
        Err("Tern did not load sand's plugin".into())
    }
}

/// The link sand's branch chip opens: the plugin opens Tern's git block on
/// `repo` (the workspace on the host) split beside sand's pane.
pub fn review_link(repo: &std::path::Path) -> String {
    let hex: String = repo.to_string_lossy().bytes().map(|b| format!("{b:02x}")).collect();
    format!("sand-review://beside/{hex}")
}

/// Whether a plugin version claims [`review_link`]s: 1.4 and later.
fn reviews(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (1, 4)
}

/// Whether Tern can open the workspace's changes for sand: sand runs in a
/// Tern pane whose plugin (installed now if it was not) claims [`review_link`]s.
pub fn tern_reviews() -> bool {
    let Some(tern) = host_tern() else { return false };
    ensure_plugin(&tern).is_ok()
        && tern(&["plugin", "list", "--json"]).ok().as_deref().and_then(ready_version).is_some_and(|v| reviews(&v))
}

/// Whether sand's questions go to its card in Tern: sand runs in a Tern pane
/// and `SAND_TERN_DIALOG=0` does not turn it off.
pub fn asks_in_tern() -> bool {
    own_pane().is_some() && !std::env::var("SAND_TERN_DIALOG").is_ok_and(|v| v == "0")
}

/// A question as the card shows it.
#[derive(Debug, PartialEq)]
struct Card {
    icon: &'static str,
    head: &'static str,
    meta: String,
    body: Vec<String>,
    /// What the buttons say.
    yes: String,
    no: String,
    /// Optional third button for running a command in a Tern pane instead of the background.
    pane: Option<String>,
    /// For a host action (a command, a pane to read): the button that allows
    /// it and approves the ones after it without asking.
    all: Option<String>,
    /// For a command: the button that runs it in a pane and opens the ones
    /// after it in panes without asking.
    all_pane: Option<String>,
}

impl Card {
    /// Reads sand's question: its first paragraph says who asks for what.
    fn of(question: &str) -> Self {
        let paragraphs: Vec<String> =
            question.split("\n\n").map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
        let first = paragraphs.first().map(String::as_str).unwrap_or_default();
        let is_run = first.contains("asks to run a command");
        let (icon, head) = if first.contains("nightly image") {
            ("download", "New sandbox image")
        } else if first.contains("asks to mount") {
            ("folder-plus", "Mount a directory")
        } else if is_run {
            ("play", "Run a command")
        } else if first.contains("asks to read a Tern pane") {
            ("terminal", "Read a pane")
        } else if first.contains("network access") {
            ("globe", "Network access")
        } else {
            ("shield-alert", "sand asks")
        };
        let meta = first
            .strip_prefix("Sandbox '")
            .and_then(|rest| rest.split_once('\''))
            .map(|(name, _)| name.to_string())
            .unwrap_or_default();
        let (yes, pane) = if is_run { ("Run".into(), Some("Run in pane".into())) } else { ("Allow".into(), None) };
        let host_action = is_run || first.contains("asks to read a Tern pane");
        let all = host_action.then(|| ALLOW_ALL.to_string());
        let all_pane = is_run.then(|| ALLOW_ALL_IN_PANE.to_string());
        Self { icon, head, meta, body: paragraphs, yes, no: "Deny".into(), pane, all, all_pane }
    }

    /// The card's node for question `n`, its buttons links the plugin answers.
    /// Ids carry `n`: several questions can be open at once.
    fn node(&self, n: u64, link: &dyn Fn(&str) -> String) -> Value {
        let button = |id: &str, text: &str, icon: &str, variant: &str, said: &str| {
            let mut p = json!({ "icon": icon, "variant": variant, "size": "sm", "href": link(said), "actions": { "click": "open" } });
            if text.is_empty() {
                p["title"] = json!("Minimize");
            } else {
                p["text"] = json!(text);
            }
            json!({ "id": id, "k": "button", "p": p })
        };
        let end = format!("sa-end-{n}");
        let mut actions = vec![
            button(&format!("sa-min-{n}"), "", "minimize", "quiet", "hide"),
            button(&format!("sa-deny-{n}"), &self.no, "x", "quiet", "deny"),
        ];
        if let Some(label) = &self.pane {
            actions.push(button(&format!("sa-pane-{n}"), label, "terminal", "quiet", "pane"));
        }
        if let Some(label) = &self.all {
            let mut all = button(&format!("sa-all-{n}"), label, "bolt", "quiet", "always");
            all["p"]["title"] =
                json!("Allow this, and approve the next host actions without asking (toggle it at the top right)");
            actions.push(all);
        }
        if let Some(label) = &self.all_pane {
            let mut all = button(&format!("sa-allpane-{n}"), label, "bolt", "quiet", "allpane");
            all["p"]["title"] = json!(
                "Run this in a pane, and open the next commands in panes without asking (toggle it at the top right)"
            );
            actions.push(all);
        }
        actions.push(button(&format!("sa-allow-{n}"), &self.yes, "check", "primary", "allow"));
        let mut children = vec![json!({ "id": end, "k": "row", "p": { "gap": "sm" }, "c": actions })];
        for (i, paragraph) in self.body.iter().enumerate() {
            let id = format!("sa-p{i}-{n}");
            children.push(if let Some(command) = paragraph.strip_prefix("$ ") {
                json!({ "id": id, "k": "code", "p": { "text": command, "lang": "sh" } })
            } else if let Some(said) = paragraph.strip_prefix("The agent says: ") {
                json!({ "id": id, "k": "text", "p": { "spans": [
                    { "t": "The agent says ", "s": "muted" }, { "t": said, "s": "em" },
                ] } })
            } else {
                json!({ "id": id, "k": "text", "p": { "text": paragraph } })
            });
        }
        json!({ "id": format!("sa-ask-{n}"), "k": "card", "p": {
            "icon": self.icon, "tone": "warning", "head": self.head, "meta": self.meta, "end": end,
            "collapsible": true, "collapsed": false, "preview": 3,
        }, "c": children })
    }

    /// The card minimized: its icon at the pane's top right, which says what waits.
    /// What the card asks, with the sandbox it asks for: `claude-sand: Mount a directory`.
    fn title(&self) -> String {
        if self.meta.is_empty() { self.head.to_string() } else { format!("{}: {}", self.meta, self.head) }
    }

    fn pill(&self, n: u64, link: &dyn Fn(&str) -> String) -> Value {
        let title = self.title();
        json!({ "id": format!("sa-pill-{n}"), "k": "button", "p": {
            "icon": self.icon, "title": format!("{title} (click to answer)"), "variant": "quiet", "size": "sm",
            "href": link("show"), "actions": { "click": "open" },
        } })
    }
}

/// One Surface Protocol message.
fn apc(verb: &str, body: &Value) -> String {
    format!("\x1b_tsp;{verb};{body}\x1b\\")
}

/// A secret for one question: the plugin answers only a link that carries it.
fn token() -> Option<String> {
    let mut bytes = [0u8; 16];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").ok()?, &mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Asks `question` in a card at the top of sand's own pane, drawn by Tern
/// from a surface sand writes there; `None` when sand does not run in Tern
/// or cannot draw it, so that the caller asks another way.
///
/// sand only writes the surface (`listen: false`): the pane's input is the
/// agent's. The card's buttons are links instead, `sand-answer://…` with a
/// secret token, which sand's Tern plugin claims, checks against the request
/// file and answers beside it. The card is a `screen` surface, the one kind
/// Tern allows over a program on the alternate screen; the plugin's styles
/// keep the program in sight under it and let the pointer through to it.
pub fn ask_in_tern(question: &str) -> Option<Answer> {
    let card = Card::of(question);
    // Not answered in time counts as denied.
    let said = ask_in_tern_card(question, card)?;
    Some(match said.as_deref() {
        Some("allow") => Answer::Allow,
        Some("pane") => Answer::AllowInPane,
        Some("always") => {
            crate::network::approve_all(false);
            AutoToggle::show();
            Answer::Allow
        }
        Some("allpane") => {
            crate::network::approve_all(true);
            AutoToggle::show();
            Answer::AllowInPane
        }
        _ => Answer::Deny,
    })
}

/// [`ask_in_tern`] with buttons that say `yes` and `no`: `Some(None)` when the
/// question was not answered in time.
pub fn ask_in_tern_with(question: &str, yes: &str, no: &str) -> Option<Option<bool>> {
    let card =
        Card { yes: yes.to_string(), no: no.to_string(), pane: None, all: None, all_pane: None, ..Card::of(question) };
    Some(ask_in_tern_card(question, card)?.map(|said| said == "allow"))
}

fn ask_in_tern_card(question: &str, card: Card) -> Option<Option<String>> {
    if !asks_in_tern() || !cfg!(unix) {
        return None;
    }
    let tern = host_tern()?;
    // Nothing is printed: the agent owns the terminal. The system dialog asks instead.
    ensure_plugin(&tern).ok()?;
    let (n, ask, answer, view) = request_files()?;
    let token = token()?;
    fs::write(&ask, json!({ "token": token }).to_string()).ok()?;
    let _ = fs::remove_file(&answer);
    let _ = fs::remove_file(&view);
    let hex: String = ask.to_str()?.bytes().map(|b| format!("{b:02x}")).collect();
    let link = move |said: &str| format!("sand-answer://{said}/{token}/{hex}");
    let opened = board().show(&card.node(n, &link), true);
    if opened {
        // Tern's inbox, and a notification while its window is in the background.
        let kind = if card.icon == "download" { attention::Kind::Question } else { attention::Kind::Permission };
        attention::asking(n, kind, &card.title(), question);
    }
    let mut minimized = false;
    let said = opened.then(|| {
        let started = Instant::now();
        loop {
            if let Some(said) = fs::read_to_string(&answer).ok().filter(|s| s.ends_with('\n')) {
                return Some(said);
            }
            if started.elapsed() >= DIALOG_TIMEOUT {
                return None;
            }
            let wanted = fs::read_to_string(&view).is_ok_and(|v| v.trim() == "hide");
            if wanted != minimized {
                minimized = wanted;
                let (gone, shown) = if minimized {
                    (format!("sa-ask-{n}"), card.pill(n, &link))
                } else {
                    (format!("sa-pill-{n}"), card.node(n, &link))
                };
                board().swap(&gone, &shown, !minimized);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    if opened {
        board().remove(&format!("sa-{}-{n}", if minimized { "pill" } else { "ask" }));
        attention::answered(n);
    }
    for file in [&ask, &answer, &view] {
        let _ = fs::remove_file(file);
    }
    Some(said?.map(|said| said.trim().to_string()))
}

/// The one surface in sand's pane that shows every open question: the cards
/// in a column, minimized ones as icons in a tray above them. Questions come
/// from several threads (the network bridge, the updater) and each adds and
/// removes its own node; the surface opens with the first and closes with the last.
struct Board {
    tty: Option<fs::File>,
    /// Which opening of the surface this is: each gets a fresh id.
    surface: u64,
    seq: u64,
    /// Questions on it.
    open: usize,
    /// The auto-approve toggle, in the tray for as long as it is pinned: it
    /// keeps the surface open when no question is.
    toggle: Option<Value>,
}

static BOARD: Mutex<Board> = Mutex::new(Board { tty: None, surface: 0, seq: 0, open: 0, toggle: None });

fn board() -> MutexGuard<'static, Board> {
    BOARD.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Board {
    fn sf(&self) -> String {
        format!("sand-ask-{}", self.surface)
    }

    fn frame(&mut self, ops: Value) -> bool {
        let sf = self.sf();
        let Some(tty) = self.tty.as_mut() else { return false };
        self.seq += 1;
        write_all(tty, &apc("f", &json!({ "sf": sf, "s": self.seq, "ops": ops })))
    }

    /// Whether the surface is up: a question or the toggle on it.
    fn up(&self) -> bool {
        self.open > 0 || self.toggle.is_some()
    }

    /// Adds a question's node, a card (`card`) or its icon; false when it cannot be drawn.
    fn show(&mut self, node: &Value, card: bool) -> bool {
        if !self.up() && !self.open_surface() {
            return false;
        }
        if !self.frame(json!([add(node, card)])) {
            if !self.up() {
                self.close();
            }
            return false;
        }
        self.open += 1;
        true
    }

    /// Puts the toggle in the tray, or redraws it as `node`; false when it cannot be drawn.
    fn pin(&mut self, node: Value) -> bool {
        if self.toggle.is_some() {
            let drawn = self.frame(json!([["del", TOGGLE_ID], add(&node, false)]));
            self.toggle = Some(node);
            return drawn;
        }
        // Drawn by `open_surface` when it opens the surface, added here when it was up.
        let was_up = self.up();
        self.toggle = Some(node.clone());
        let drawn = if was_up { self.frame(json!([add(&node, false)])) } else { self.open_surface() };
        if !drawn {
            self.toggle = None;
        }
        drawn
    }

    /// Takes the toggle down, and the surface with it when no question is open.
    fn unpin(&mut self) {
        if self.toggle.take().is_some() {
            self.frame(json!([["del", TOGGLE_ID]]));
            if !self.up() {
                self.close();
            }
        }
    }

    /// Replaces node `gone` of a question with `node`: minimized, or back.
    fn swap(&mut self, gone: &str, node: &Value, card: bool) {
        self.frame(json!([["del", gone], add(node, card)]));
    }

    /// Takes a question's node down, and the surface with the last one.
    fn remove(&mut self, id: &str) {
        self.frame(json!([["del", id]]));
        self.open = self.open.saturating_sub(1);
        if !self.up() {
            self.close();
        }
    }

    fn open_surface(&mut self) -> bool {
        let Ok(mut tty) = fs::OpenOptions::new().write(true).open("/dev/tty") else { return false };
        self.surface += 1;
        self.seq = 0;
        let sf = self.sf();
        let opened = write_all(
            &mut tty,
            &(apc("o", &json!({ "id": sf, "mode": "screen", "listen": false, "role": "sand.ask" }))
                + &apc("s", &json!({ "sf": sf, "name": "main", "css": CARD_CSS }))),
        );
        self.tty = Some(tty);
        let tray: Vec<Value> = self.toggle.iter().cloned().collect();
        let stack = json!({ "id": "sa-stack", "k": "col", "c": [{ "id": "sa-tray", "k": "row", "c": tray }] });
        let drawn = opened
            && self.frame(json!([
                ["add", "main", sf, null, { "id": "main", "k": "col" }],
                ["add", "layer", sf, null, { "id": "layer", "k": "col", "c": [stack] }],
            ]));
        if !drawn {
            self.close();
        }
        drawn
    }

    fn close(&mut self) {
        let sf = self.sf();
        if let Some(mut tty) = self.tty.take() {
            let _ = write_all(&mut tty, &apc("x", &json!({ "id": sf, "keep": false })));
        }
    }
}

/// The op that adds a question's node: a card to the column, an icon to the tray.
fn add(node: &Value, card: bool) -> Value {
    json!(["add", node["id"], if card { "sa-stack" } else { "sa-tray" }, null, node])
}

/// Writes `text` in one call, so that the agent's output never lands inside it.
fn write_all(tty: &mut fs::File, text: &str) -> bool {
    std::io::Write::write_all(tty, text.as_bytes()).and_then(|()| std::io::Write::flush(tty)).is_ok()
}

/// A request's number, its file, its answer's and its view's, in a folder of
/// the host's own that no sandbox mounts; numbered, so that no name depends on case.
fn request_files() -> Option<(u64, PathBuf, PathBuf, PathBuf)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sand-{}", std::process::id()));
    fs::create_dir_all(&dir).ok()?;
    let file = |suffix: &str| dir.join(format!("{n}.{suffix}"));
    Some((n, file(ASK_SUFFIX), file(ANSWER_SUFFIX), file(VIEW_SUFFIX)))
}

/// The auto-approve toggle's node id.
const TOGGLE_ID: &str = "sa-auto";

/// The toggle's button: whether host actions are approved without asking, a
/// link the plugin answers like a card's buttons.
fn toggle_node(on: bool, href: &str) -> Value {
    let (icon, title) = if on && crate::network::auto_in_pane() {
        ("bolt", "Host actions are approved without asking, commands in a pane (click to ask first again)")
    } else if on {
        ("bolt", "Host actions are approved without asking (click to ask first again)")
    } else {
        ("shield", "Host actions ask first (click to approve them without asking)")
    };
    json!({ "id": TOGGLE_ID, "k": "button", "p": {
        "icon": icon, "title": title, "variant": "quiet", "size": "sm", "on": on,
        "href": href, "actions": { "click": "open" },
    } })
}

/// What the button that allows a host action and approves the next ones without asking says.
pub const ALLOW_ALL: &str = "Allow all";

/// What the button that runs a command in a pane and opens the next ones in
/// panes without asking says.
pub const ALLOW_ALL_IN_PANE: &str = "Allow all in pane";

/// The auto-approve toggle at the top right of sand's pane: it appears the
/// first time the person picks "Allow all" on a card, and stays for the rest
/// of the session, a click turning approving host actions without asking
/// (`network::set_auto_approve`) off or on again. Only the person can click
/// it: the link carries a secret token the sandbox never sees.
pub struct AutoToggle {
    stop: Arc<AtomicBool>,
}

/// The toggle, once it was shown.
static TOGGLE: Mutex<Option<AutoToggle>> = Mutex::new(None);

impl AutoToggle {
    /// Shows the toggle, unless it is shown already.
    pub fn show() {
        let mut toggle = TOGGLE.lock().unwrap_or_else(PoisonError::into_inner);
        if toggle.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            std::thread::spawn(move || run_toggle(&flag));
            *toggle = Some(Self { stop });
        }
    }

    /// Takes the toggle down at the session's end, if it was shown.
    pub fn end() {
        if let Some(toggle) = TOGGLE.lock().unwrap_or_else(PoisonError::into_inner).take() {
            toggle.stop.store(true, Ordering::Relaxed);
        }
    }
}

fn run_toggle(stop: &AtomicBool) {
    let files = request_files().zip(token());
    let drawn = files.as_ref().and_then(|((_, ask, answer, _), token)| {
        ensure_plugin(&host_tern()?).ok()?;
        fs::write(ask, json!({ "token": token }).to_string()).ok()?;
        let _ = fs::remove_file(answer);
        let hex: String = ask.to_str()?.bytes().map(|b| format!("{b:02x}")).collect();
        let href = format!("sand-answer://auto/{token}/{hex}");
        board().pin(toggle_node(crate::network::auto_approve(), &href)).then_some(href)
    });
    match (&files, drawn) {
        (Some(((_, _, answer, _), _)), Some(href)) => {
            while !stop.load(Ordering::Relaxed) {
                if fs::read_to_string(answer).is_ok_and(|s| s.trim_end() == "auto" && s.ends_with('\n')) {
                    let _ = fs::remove_file(answer);
                    let on = !crate::network::auto_approve();
                    crate::network::set_auto_approve(on);
                    board().pin(toggle_node(on, &href));
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            board().unpin();
        }
        // Nothing would turn it off again: "Allow all" allowed this one alone, and the next asks again.
        _ => {
            drop(TOGGLE.lock().unwrap_or_else(PoisonError::into_inner).take());
            crate::network::pause_auto_approve();
        }
    }
    if let Some(((_, ask, answer, view), _)) = &files {
        for file in [ask, answer, view] {
            let _ = fs::remove_file(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_shell_passes_each_word_of_the_launch_unchanged() {
        let sbx = crate::sbx::Sbx::with_bin("custom-sbx");
        let tern: Tern = Box::new(|args| {
            assert_eq!(
                args,
                [
                    "split",
                    "17",
                    "right",
                    "--",
                    "custom-sbx",
                    "exec",
                    "-it",
                    "--workdir",
                    "/work/June's build $(touch x)",
                    "codex-123",
                    "env",
                    "TERM_PROGRAM=tern",
                    "bash",
                    "-l"
                ]
            );
            Err("dock the pane first".into())
        });
        let launch = crate::args![
            "exec",
            "-it",
            "--workdir",
            "/work/June's build $(touch x)",
            "codex-123",
            "env",
            "TERM_PROGRAM=tern",
            "bash",
            "-l"
        ];
        let result = sandbox_shell(&tern, "17", &sbx, &launch);
        assert_eq!(result, Err("dock the pane first".into()));
    }

    #[test]
    fn plugins_from_1_4_open_the_changes_beside() {
        assert!(reviews("1.4.0") && reviews("1.10.2") && reviews("2.0.0"));
        assert!(!reviews("1.3.0") && !reviews("0.9") && !reviews(""));
        assert!(reviews(plugin_version()), "the plugin sand ships claims the review link");
        assert_eq!(review_link(std::path::Path::new("/a b")), "sand-review://beside/2f612062");
    }

    const LS: &str = r#"{"sessions":[{"id":4,"name":"Default","tabs":[{"id":1,"number":1,"blocks":[
        {"id":35,"title":"me@host:~/w","cwd":"/w","program":"/bin/zsh","command":null,"focused":false,"live":true},
        {"id":43,"title":"tail -F eko.log","cwd":"/w/logs","program":"/bin/sh","command":"tail -F eko.log","focused":true,"live":true,"exited":null}
        ]}]},{"id":5,"name":"eko-logs","tabs":[{"number":2,"blocks":[{"id":7,"title":"","live":true,"exited":3}]}]}],"detached":[]}"#;

    #[test]
    fn the_window_listing_is_read() {
        let panes = parse_ls(LS).unwrap();
        assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), [35, 43, 7]);
        assert_eq!(panes[1].program.as_deref(), Some("tail -F eko.log"), "the command over the shell");
        assert_eq!(panes[0].program.as_deref(), Some("/bin/zsh"));
        assert_eq!(panes[2].session, "eko-logs");
        assert_eq!(panes.iter().map(|p| p.exited).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(panes[2].label(), "\u{201c}untitled\u{201d} (session eko-logs, tab 2)");
        assert!(parse_ls("[]").is_none());
        assert!(parse_ls("not json").is_none());
    }

    #[test]
    fn the_agent_reads_ids_and_names() {
        let text = listing(&parse_window(LS).unwrap(), Some("35"), &HashSet::new());
        assert!(
            text.contains("Session Default, tab 1:\n  - 35: \u{201c}me@host:~/w\u{201d} [this agent's own pane"),
            "{text}"
        );
        assert!(text.contains("- 43: ") && text.contains("focused, runs tail -F eko.log, in /w/logs]"), "{text}");
        assert!(text.contains("Session eko-logs, tab 2:\n  - 7: ") && text.contains("[exited]"), "{text}");
        assert_eq!(listing(&Window::default(), None, &HashSet::new()), "Tern shows no panes in this window.");
    }

    /// What Tern listed for a window with splits and a floating pane.
    const LAID_OUT: &str = r#"{"sessions":[{"id":4,"name":"Default","shown":true,"tabs":[
        {"number":1,"shown":true,"zoomed":false,"blocks":[
            {"id":10,"title":"Claude Code","cols":140,"rows":81,"focused":true,"live":true},
            {"id":77,"title":"npm run dev","cols":140,"rows":40,"live":true,"keep_open":true},
            {"id":78,"title":"logs","cols":140,"rows":40,"live":true,"command":"/bin/zsh -lc 'make\nexec /bin/zsh -l'"},
            {"id":90,"title":"","cols":70,"rows":40,"live":true,"pip":{"owner":10,"corner":"br","stashed":null}}],
         "splits":{"Split":{"id":1,"axis":"Row","ratio":0.6,"a":{"Leaf":10},
            "b":{"Split":{"id":2,"axis":"Column","ratio":0.5,"a":{"Leaf":77},"b":{"Leaf":78}}}}}}]}],"detached":[]}"#;

    #[test]
    fn the_agent_sees_how_panes_are_laid_out() {
        let window = parse_window(LAID_OUT).unwrap();
        assert_eq!(window.panes[0].size, Some((140, 81)));
        assert_eq!(window.panes[3].pip, Some((10, "br".into())));
        assert_eq!(window.tabs[0].panes, [10, 77, 78, 90]);
        let text = listing(&window, Some("10"), &HashSet::from([77, 90]));
        let tab = text.split_once("Session Default, tab 1 (shown):\n").unwrap().1;
        let lines: Vec<&str> = tab.lines().collect();
        assert_eq!(lines[0], "  - side by side, left 60% | right 40%:");
        assert!(
            lines[1].starts_with("    - 10: \u{201c}Claude Code\u{201d} 140×81 [this agent's own pane, focused"),
            "{tab}"
        );
        assert_eq!(lines[2], "    - one above the other, top 50% / bottom 50%:");
        assert!(
            lines[3]
                .starts_with("      - 77: \u{201c}npm run dev\u{201d} 140×40 [opened by host_run, usable as beside")
        );
        assert!(lines[4].starts_with("      - 78: \u{201c}logs\u{201d} 140×40"), "{tab}");
        assert!(!lines[4].contains("beside"), "the user's pane is not offered: {tab}");
        assert!(lines[4].contains("runs /bin/zsh -lc 'make \u{21b5} exec /bin/zsh -l'"), "{tab}");
        assert!(
            lines[5].starts_with(
                "  - 90: \u{201c}untitled\u{201d} 70×40 [opened by host_run, usable as beside, \
                 floating over 10 in the bottom right corner"
            ),
            "{tab}"
        );
    }

    #[test]
    fn the_plugin_is_used_only_when_ready_at_this_version() {
        assert!(!plugin_version().is_empty());
        let listed = |status: &str, version: &str| {
            serde_json::json!({"plugins": [{"id": "sand", "status": status, "version": version}]}).to_string()
        };
        assert!(plugin_ready(&listed("ready", plugin_version())));
        assert!(!plugin_ready(&listed("ready", "0.0.0")), "an older one is updated");
        assert!(!plugin_ready(&listed("failed: boom", plugin_version())));
        assert!(!plugin_ready(r#"{"plugins":[]}"#));
        assert!(!plugin_ready("not json"));
        assert_eq!(ready_version(&listed("ready", "1.0.2")).as_deref(), Some("1.0.2"));
        assert_eq!(ready_version(&listed("failed: boom", "1.0.2")), None);
        // A linked development copy is used while its major version matches.
        assert!(same_major("1.0.2", "1.0.0") && !same_major("2.0.0", "1.0.0") && !same_major("", "1.0.0"));
    }

    /// Asks two questions at once in the Tern pane it runs in, to see the cards
    /// stack: `cargo test cards_stack_in_tern -- --ignored --nocapture` in Tern.
    #[test]
    #[ignore = "draws in Tern and waits for clicks"]
    fn cards_stack_in_tern() {
        let update = std::thread::spawn(|| {
            ask_in_tern_with(
                "A newer nightly image is available for sandbox 'claude-test'\n\n\
                 docker.io/sbx/claude-image:latest has a new build (abc123); the sandbox runs def456.\n\n\
                 Download it in the background?",
                "Download",
                "Skip this build",
            )
        });
        std::thread::sleep(Duration::from_secs(1));
        let network = ask_in_tern(
            "Sandbox 'claude-test' asks for network access to pypi.org.\n\n\
             The agent says: \u{201c}pip install requests\u{201d}\n\nAllow it for this sandbox?",
        );
        let update = update.join().unwrap();
        println!("network: {network:?}, update: {update:?}");
        assert!(network.is_some() && update.is_some(), "Tern drew no card: is this a Tern pane?");
    }

    #[test]
    fn open_questions_stack_without_sharing_ids() {
        let card = Card::of("Sandbox 'claude-proj' asks for network access to pypi.org.\n\nAllow it?");
        let (one, two) = (card.node(1, &|s| s.to_string()), card.node(2, &|s| s.to_string()));
        assert_eq!((one["id"].as_str(), two["id"].as_str()), (Some("sa-ask-1"), Some("sa-ask-2")));
        assert_eq!(one["p"]["end"], one["c"][0]["id"], "the card's buttons are its own");
        assert_ne!(one["c"][0]["c"][2]["id"], two["c"][0]["c"][2]["id"]);
        assert_eq!(add(&one, true)[2], "sa-stack");
        assert_eq!(add(&card.pill(1, &|s| s.to_string()), false)[2], "sa-tray");
    }

    #[test]
    fn questions_become_cards() {
        let card = Card::of(
            "Sandbox 'claude-proj' asks for network access to pypi.org.\n\n\
             The agent says: \u{201c}pip install\u{201d}\n\nAllow it for this sandbox?",
        );
        assert_eq!((card.icon, card.head, card.meta.as_str()), ("globe", "Network access", "claude-proj"));
        assert_eq!(card.body.len(), 3);
        let node = card.node(7, &|said| format!("sand-answer://{said}/t/00"));
        assert_eq!(node["k"], "card");
        assert_eq!((node["p"]["collapsible"].as_bool(), node["p"]["collapsed"].as_bool()), (Some(true), Some(false)));
        let buttons = &node["c"][0]["c"];
        assert_eq!(buttons[2]["p"]["href"], "sand-answer://allow/t/00");
        assert_eq!(buttons[0]["p"]["href"], "sand-answer://hide/t/00");
        assert_eq!(node["c"][2]["p"]["spans"][0]["t"], "The agent says ");
        let pill = card.pill(7, &|said| format!("sand-answer://{said}/t/00"));
        assert_eq!(pill["p"]["icon"], "globe", "minimized, the card keeps its icon");
        assert_eq!(card.pill(7, &|said| said.to_string())["p"]["href"], "show");

        let mount = Card::of("Sandbox 'x' asks to mount a directory of this computer:\n\n/tmp\n\n$ ls\n\nMount it?");
        assert_eq!(mount.head, "Mount a directory");
        assert_eq!(mount.node(7, &|s| s.to_string())["c"][3]["k"], "code");
        assert_eq!(Card::of("Sandbox 'x' asks to read a Tern pane:\n\nx").head, "Read a pane");

        let run = Card::of("Sandbox 'x' asks to run a command on this computer:\n\n$ docker ps\n\nRun it?");
        assert_eq!((run.head, run.yes.as_str(), run.pane.as_deref()), ("Run a command", "Run", Some("Run in pane")));
        let run_buttons = &run.node(9, &|said| format!("sand-answer://{said}/t/00"))["c"][0]["c"];
        assert_eq!(run_buttons.as_array().unwrap().len(), 6);
        assert_eq!(run_buttons[2]["p"]["href"], "sand-answer://pane/t/00");
        assert_eq!(run_buttons[3]["p"]["href"], "sand-answer://always/t/00", "Allow all");
        assert_eq!(run_buttons[3]["p"]["text"], ALLOW_ALL);
        assert_eq!(run_buttons[4]["p"]["href"], "sand-answer://allpane/t/00", "Allow all in pane, next to Run");
        assert_eq!(run_buttons[4]["p"]["text"], ALLOW_ALL_IN_PANE);
        assert_eq!(run_buttons[5]["p"]["href"], "sand-answer://allow/t/00");
        let read = Card::of("Sandbox 'x' asks to read a Tern pane:\n\nx");
        assert_eq!((read.all.as_deref(), read.all_pane.as_deref()), (Some(ALLOW_ALL), None), "a read opens no pane");
        assert_eq!(card.all, None, "network access is no host action");
        assert_eq!(mount.all, None, "nor is a mount");
    }

    #[test]
    fn a_capture_returns_the_lines_asked_for_and_says_which() {
        let text = "1\n2\n3\n4\n5\n\n\n";
        assert_eq!(window(text, None, 0), ("1\n2\n3\n4\n5\n".into(), None));
        assert_eq!(window(text, Some(9), 0), ("1\n2\n3\n4\n5\n".into(), None));
        assert_eq!(
            window(text, Some(2), 0),
            ("4\n5\n".into(), Some("[lines 4-5 of 5; offset 2 reads the ones before]".into()))
        );
        assert_eq!(
            window(text, Some(2), 1),
            ("3\n4\n".into(), Some("[lines 3-4 of 5; offset 3 reads the ones before]".into()))
        );
        assert_eq!(window(text, Some(9), 3), ("1\n2\n".into(), Some("[lines 1-2 of 5]".into())));
        assert_eq!(window(text, Some(2), 7), (String::new(), Some("[no lines of 5]".into())));
        assert_eq!(window("", Some(2), 0), (String::new(), None));
    }

    #[test]
    fn long_captures_keep_their_end_from_a_line_start() {
        assert_eq!(tail("short", 10), ("short", false));
        let text = format!("{}\nlast line\n", "x".repeat(100));
        assert_eq!(tail(&text, 15), ("last line\n", true));
        // Never cut inside a character.
        let (cut, _) = tail("ééééé", 3);
        assert_eq!(cut, "é");
    }
}
