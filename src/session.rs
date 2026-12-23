//! The main flow: find or create the sandbox, reconcile mounts and MCP servers,
//! copy the host configuration in, and hand the terminal to the agent.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use console::Term;
use dialoguer::{MultiSelect, Select};

use crate::acp;
use crate::args;
use crate::attention;
use crate::cli::{ConflictChoice, MountArgs, RunArgs, WorktreeCommand};
use crate::config::{Attach, Config, StatuslineKind};
use crate::daemon;
use crate::daemon::client::{Link, Primary};
use crate::daemon::proto::SessionInfo;
use crate::harness::{self, AgentMod, Profile};
use crate::image;
use crate::lock;
use crate::log;
use crate::mcp;
use crate::mounts::{self, Mode, Mount, MountSet, Plan, Strategy};
use crate::native;
use crate::network::{self, Bridge};
use crate::panes;
use crate::paths::{Dirs, POLICY_DIR_NAME, REQUESTS_DIR_NAME, RUNTIME_DIR_NAME, container_path};
use crate::registry;
use crate::runtime::{self, ApiState};
use crate::sbx::{KeepAlive, Sbx, shell_quote};
use crate::signin;
use crate::state::{self, InternalMount, Kind, SandboxState};
use crate::sync;
use crate::template;
use crate::transcript;
use crate::update;
use crate::vertex;
use crate::worktree::{self, Worktree};

/// Set while the agent owns the terminal: Ctrl-C then belongs to the agent and
/// sand must survive it to clean up afterwards.
pub static IN_SESSION: AtomicBool = AtomicBool::new(false);

const READY_TIMEOUT: Duration = Duration::from_secs(180);

/// Splits `[HARNESS] [MOUNT...]` into the harness (if one was named) and mount specs.
pub fn split_targets(targets: &[String], config: &Config, cwd: &Path, home: &Path) -> (Option<String>, Vec<String>) {
    let Some(first) = targets.first() else { return (None, Vec::new()) };
    let (raw, _) = mounts::split_mode(first);
    let pathlike = raw.starts_with(['.', '~', '/', '\\']) || raw.contains(['/', '\\']);
    let exists = cwd.join(crate::paths::expand_tilde(raw, home)).exists();
    let is_harness = !pathlike && (harness::is_known(first, config) || !exists);
    if is_harness { (Some(first.clone()), targets[1..].to_vec()) } else { (None, targets.to_vec()) }
}

fn validate_name(name: &str) -> Result<()> {
    let valid = name.len() >= 2
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && name != "default";
    if !valid {
        bail!(
            "invalid sandbox name '{name}': use at least two letters, numbers, hyphens or periods, starting with a letter or number"
        );
    }
    Ok(())
}

fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
        .unwrap_or(0);
    format!("{:06x}", (nanos ^ (u64::from(std::process::id()) << 12)) & 0xff_ffff)
}

/// What the command line asks for, before looking at any existing sandbox.
struct Request {
    profile: Profile,
    name: String,
    kind: Kind,
    mounts: MountSet,
    /// Whether mounts were spelled out (as opposed to defaulting to the current directory).
    explicit_mounts: bool,
    mcp: Vec<String>,
    template: Option<String>,
}

fn build_request(
    args: &RunArgs,
    dirs: &Dirs,
    config: &Config,
    harness: Option<String>,
    specs: Vec<String>,
) -> Result<Request> {
    let cwd = env::current_dir().context("determining the current directory")?;
    let harness = harness.unwrap_or_else(|| config.default_harness().to_string());
    let mut profile = Profile::resolve(&harness, config)?;
    let explicit_mounts = !specs.is_empty();
    let parse =
        |specs: &[String]| -> Result<Vec<Mount>> { specs.iter().map(|s| Mount::parse(s, &cwd, &dirs.home)).collect() };

    let (kind, mounts, default_name) = if args.dedicated_scratch {
        let mounts = MountSet { primary: None, extras: MountSet::from_list(parse(&specs)?).all().cloned().collect() };
        (Kind::Dedicated, mounts, format!("scratch-{}-{}", state::sanitize_name(&harness), unique_suffix()))
    } else if args.scratch {
        let scratch = dirs.scratch_dir();
        fs::create_dir_all(&scratch).with_context(|| format!("creating {}", scratch.display()))?;
        let scratch = dunce::canonicalize(&scratch).unwrap_or(scratch);
        let mut list = vec![Mount::rw(scratch)];
        list.extend(parse(&specs)?);
        (Kind::Scratch, MountSet::from_list(list), state::sanitize_name(&format!("scratch-{harness}")))
    } else {
        let specs = if specs.is_empty() { vec![".".to_string()] } else { specs };
        let mounts = MountSet::from_list(parse(&specs)?);
        let primary = mounts.primary.as_ref().expect("at least one mount").path.clone();
        let name = state::default_name(dirs, &state::sanitize_name(&harness), &primary)?;
        (Kind::Project, mounts, name)
    };
    let name = match &args.name {
        Some(name) => {
            validate_name(name)?;
            name.clone()
        }
        None => default_name,
    };
    profile.wire_vertex(&name);
    Ok(Request {
        template: args.template.clone().or_else(|| profile.template.clone()),
        mcp: mcp::normalize(&args.mcp)?,
        profile,
        name,
        kind,
        mounts,
        explicit_mounts,
    })
}

enum Decision {
    Create,
    /// Use the existing sandbox, applying `plan` and loading `load_mcp`.
    Reuse {
        plan: Plan,
        load_mcp: Vec<String>,
    },
    Abort,
}

fn ask(
    question: &str,
    items: &[(ConflictChoice, String)],
    preset: Option<ConflictChoice>,
    acp: bool,
) -> Result<ConflictChoice> {
    if let Some(choice) = preset {
        log::info(format!("--on-conflict {choice:?}: not asking").to_lowercase());
        return Ok(choice);
    }
    if acp {
        log::info("ACP mode cannot ask; merging (existing mounts are kept, missing ones are added)");
        return Ok(ConflictChoice::Merge);
    }
    let labels: Vec<&str> = items.iter().map(|(_, label)| label.as_str()).collect();
    if !native::active() && (!std::io::stdin().is_terminal() || !std::io::stderr().is_terminal()) {
        bail!(
            "{question}\nThis needs a decision but there is no terminal to ask on; pass --on-conflict replace|merge|abort."
        );
    }
    Ok(select(question, &labels)?.map_or(ConflictChoice::Abort, |i| items[i].0))
}

/// Asks the person to pick one of `labels`, on the native surface when one
/// shows the session, else on the terminal; `None` when they abort.
fn select(question: &str, labels: &[&str]) -> Result<Option<usize>> {
    if let Some(answer) = native::ask(question, labels) {
        return Ok(answer);
    }
    Ok(Select::new().with_prompt(question).items(labels).default(0).interact_on_opt(&Term::stderr())?)
}

/// Offers to replace a daemon of an older build, which would serve this
/// session without what changed since. The session goes on either way.
fn offer_daemon_restart(dirs: &Dirs) -> Result<()> {
    let Ok(Some(old)) = daemon::older(dirs) else { return Ok(()) };
    let what = format!("sand's daemon is an older build ({}) than this sand ({})", old.version, daemon::VERSION);
    if !native::active() && (!std::io::stdin().is_terminal() || !std::io::stderr().is_terminal()) {
        log::warn(format!("{what}; `sand daemon restart` switches to this one"));
        return Ok(());
    }
    let labels = ["Restart it — open sessions reconnect by themselves", "Not now"];
    if select(&what, &labels)? != Some(0) {
        log::info("keeping the older daemon; `sand daemon restart` replaces it later");
        return Ok(());
    }
    match daemon::restart(dirs, "replaced by a newer build") {
        Ok(status) => log::ok(format!("sandd {} runs now", status.version)),
        Err(err) => log::warn(format!("could not restart sand's daemon: {err:#}; try `sand daemon restart`")),
    }
    Ok(())
}

fn show_set(title: &str, set: &MountSet) {
    log::info(format!("{title}:"));
    for line in set.describe() {
        log::info(format!("  {line}"));
    }
}

/// Compares an existing sand-managed sandbox with the request and decides what to do.
fn reconcile(req: &Request, current: &SandboxState, args: &RunArgs) -> Result<Decision> {
    if current.harness != req.profile.name {
        bail!(
            "sandbox '{}' was created for harness '{}', not '{}'. Use --recreate to rebuild it or --name for a separate sandbox.",
            req.name,
            current.harness,
            req.profile.name
        );
    }
    let new_mcp: Vec<String> = req.mcp.iter().filter(|m| !current.mcp.contains(m)).cloned().collect();
    let dropped_mcp: Vec<&String> = current.mcp.iter().filter(|m| !req.mcp.contains(m)).collect();
    let mounts_differ = !current.mounts.same_as(&req.mounts);
    let template_differs = args.template.is_some() && current.template != args.template;

    if !mounts_differ && dropped_mcp.is_empty() && !template_differs {
        log::ok("existing sandbox matches the requested setup");
        return Ok(Decision::Reuse {
            plan: mounts::plan(&current.mounts, &req.mounts, Strategy::Merge),
            load_mcp: new_mcp,
        });
    }

    log::step(format!("Sandbox '{}' exists with a different setup", req.name));
    if mounts_differ {
        show_set("current mounts", &current.mounts);
        show_set("requested mounts", &req.mounts);
    }
    if !dropped_mcp.is_empty() || !new_mcp.is_empty() {
        let show = |list: &[String]| if list.is_empty() { "none".to_string() } else { list.join(", ") };
        log::info(format!("MCP servers: current [{}], requested [{}]", show(&current.mcp), show(&req.mcp)));
    }
    if template_differs {
        let show = |t: &Option<String>| t.clone().unwrap_or_else(|| "default".into());
        log::info(format!("template: current {}, requested {}", show(&current.template), show(&args.template)));
    }

    let replace = mounts::plan(&current.mounts, &req.mounts, Strategy::Replace);
    let mut recreate_reasons: Vec<String> = replace.recreate.iter().cloned().collect();
    if !dropped_mcp.is_empty() {
        let names = dropped_mcp.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
        recreate_reasons.push(format!("sbx cannot detach MCP servers from an existing sandbox ({names})"));
    }
    if template_differs {
        recreate_reasons.push("the template is fixed when a sandbox is created".to_string());
    }
    for reason in &recreate_reasons {
        log::info(format!("note: matching the request exactly needs a recreate because {reason}"));
    }

    let replace_label = if recreate_reasons.is_empty() {
        "Replace — change the sandbox to exactly what this command asks for".to_string()
    } else {
        "Replace — recreate the sandbox to match this command exactly (history is preserved)".to_string()
    };
    let items = [
        (ConflictChoice::Replace, replace_label),
        (ConflictChoice::Merge, "Merge — keep what the sandbox has and add what is missing".to_string()),
        (ConflictChoice::Abort, "Abort — leave everything as it is".to_string()),
    ];
    match ask("How do you want to continue?", &items, args.on_conflict, args.acp)? {
        ConflictChoice::Abort => Ok(Decision::Abort),
        ConflictChoice::Replace if recreate_reasons.is_empty() => {
            Ok(Decision::Reuse { plan: replace, load_mcp: new_mcp })
        }
        ConflictChoice::Replace => Ok(Decision::Create),
        ConflictChoice::Merge => {
            let plan = mounts::plan(&current.mounts, &req.mounts, Strategy::Merge);
            if !dropped_mcp.is_empty() {
                log::info("keeping the MCP servers that are already attached");
            }
            if template_differs {
                log::info("keeping the sandbox's current template");
            }
            Ok(Decision::Reuse { plan, load_mcp: new_mcp })
        }
    }
}

/// Whether this sand was restarted to switch the sandbox to a newer nightly
/// image the last session downloaded; the person chose it there, so nothing
/// is asked. Launching never asks the registry: sessions look in the background.
fn nightly_switch(req: &Request, dirs: &Dirs, current: &SandboxState) -> bool {
    let Some(wanted) = update::switch_requested() else { return false };
    if !req.profile.nightly || req.template.is_some() {
        return false;
    }
    let Some(image) = harness::nightly_image(&req.profile.agent) else { return false };
    if current.template.as_ref().is_some_and(|t| *t != image) {
        return false;
    }
    if current.template.as_deref() == Some(image.as_str()) && current.image_digest.as_deref() == Some(wanted.as_str()) {
        return false;
    }
    if image::loaded(dirs, &image).as_deref() != Some(wanted.as_str()) {
        log::warn(format!("the new build of {image} is not loaded any more; keeping the sandbox"));
        return false;
    }
    log::step(format!("Switching sandbox '{}' to the new nightly image ({})", req.name, registry::short(&wanted)));
    true
}

/// A sandbox with this name exists but sand has no record of it.
fn reconcile_unmanaged(req: &Request, args: &RunArgs) -> Result<Decision> {
    log::step(format!("Sandbox '{}' exists but was not created by sand", req.name));
    log::info("sand does not know which directories it has mounted.");
    let items = [
        (ConflictChoice::Merge, "Adopt — keep the sandbox and add the requested mounts (merge)".to_string()),
        (ConflictChoice::Replace, "Recreate — remove it and create a fresh sandbox (replace)".to_string()),
        (ConflictChoice::Abort, "Abort — leave everything as it is".to_string()),
    ];
    match ask("How do you want to continue?", &items, args.on_conflict, args.acp)? {
        ConflictChoice::Abort => Ok(Decision::Abort),
        ConflictChoice::Replace => Ok(Decision::Create),
        ConflictChoice::Merge => {
            // `sbx mount` is idempotent, so mounting everything requested is safe.
            let assumed = MountSet { primary: req.mounts.primary.clone(), extras: Vec::new() };
            Ok(Decision::Reuse {
                plan: mounts::plan(&assumed, &req.mounts, Strategy::Merge),
                load_mcp: req.mcp.clone(),
            })
        }
    }
}

/// What `--recreate` can carry over to the new sandbox, beyond the command line.
#[derive(Debug, PartialEq)]
enum Keep {
    History,
    /// Extra mounts the sandbox has and the command line does not name.
    Mounts(Vec<Mount>),
    /// MCP servers the sandbox has and the command line does not name.
    Mcp(Vec<String>),
}

impl Keep {
    fn label(&self) -> String {
        match self {
            Keep::History => "conversation history".to_string(),
            Keep::Mounts(mounts) => {
                format!("mounts: {}", mounts.iter().map(Mount::to_string).collect::<Vec<_>>().join(", "))
            }
            Keep::Mcp(servers) => format!("MCP servers: {}", servers.join(", ")),
        }
    }
}

/// What there is to keep when recreating `current` for `req`; only what the
/// command line does not already ask for.
fn keepable(req: &Request, current: Option<&SandboxState>, has_history: bool) -> Vec<Keep> {
    let mut offered = Vec::new();
    if has_history {
        offered.push(Keep::History);
    }
    let Some(state) = current else { return offered };
    let mounts: Vec<Mount> =
        state.mounts.extras.iter().filter(|m| req.mounts.all().all(|r| r.path != m.path)).cloned().collect();
    if !mounts.is_empty() {
        offered.push(Keep::Mounts(mounts));
    }
    let servers: Vec<String> = state.mcp.iter().filter(|m| !req.mcp.contains(m)).cloned().collect();
    if !servers.is_empty() {
        offered.push(Keep::Mcp(servers));
    }
    offered
}

/// Asks which of `offered` to keep, all of it by default; `None` when the person aborts.
fn choose_kept(name: &str, offered: Vec<Keep>, acp: bool) -> Result<Option<Vec<Keep>>> {
    if offered.is_empty() {
        return Ok(Some(offered));
    }
    let labels: Vec<String> = offered.iter().map(Keep::label).collect();
    let picked: Vec<bool> = if native::active() {
        // The surface asks one question at a time.
        let mut picked = Vec::new();
        for label in &labels {
            match select(&format!("Recreating '{name}': keep its {label}?"), &["Keep", "Drop"])? {
                Some(answer) => picked.push(answer == 0),
                None => return Ok(None),
            }
        }
        picked
    } else if acp || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        bail!(
            "--recreate asks what to keep of '{name}' ({}), but there is no terminal to ask on; \
             pass --force-recreate to recreate it from the command line alone",
            labels.join("; ")
        );
    } else {
        let Some(chosen) = MultiSelect::new()
            .with_prompt(format!("Recreating '{name}': keep (space toggles, enter confirms)"))
            .items(&labels)
            .defaults(&vec![true; labels.len()])
            .interact_on_opt(&Term::stderr())?
        else {
            return Ok(None);
        };
        (0..labels.len()).map(|i| chosen.contains(&i)).collect()
    };
    let mut kept = Vec::new();
    for (keep, keep_it) in offered.into_iter().zip(picked) {
        log::info(format!("{} {}", if keep_it { "keeping" } else { "dropping" }, keep.label()));
        if keep_it {
            kept.push(keep);
        }
    }
    Ok(Some(kept))
}

/// Whether there is any file below `dir`.
fn has_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| match e.file_type() {
        Ok(t) if t.is_dir() => has_files(&e.path()),
        Ok(_) => true,
        Err(_) => false,
    })
}

fn remove_sandbox(sbx: &Sbx, dirs: &Dirs, name: &str, keep_history: bool) -> Result<()> {
    log::step(format!("Removing sandbox '{name}'"));
    sbx.run(args!["rm", "--force", name])?;
    clean_up_worktrees(dirs, name);
    state::forget(dirs, name, keep_history)?;
    if keep_history {
        log::ok("removed; conversation history is preserved for the new sandbox");
    } else {
        log::ok("removed, including its conversation history");
    }
    Ok(())
}

/// Removes the sandbox's session worktrees that hold nothing; the others stay,
/// and a sandbox made again with the same name finds them.
fn clean_up_worktrees(dirs: &Dirs, name: &str) {
    if !dirs.worktrees_dir(name).exists() {
        return;
    }
    let Some(primary) = state::load(dirs, name).ok().flatten().and_then(|s| s.mounts.primary) else { return };
    for kept in worktree::clean_up(dirs, name, &primary.path) {
        log::info(format!(
            "worktree '{}' is kept: it holds {} ({}; `sand worktree rm {}` removes it)",
            kept.name,
            kept.work.describe(),
            kept.path.display(),
            kept.name
        ));
    }
}

/// The `--dedicated-scratch` sandbox of this run, while it still has to be removed.
static DISPOSABLE: Mutex<Option<Disposable>> = Mutex::new(None);

struct Disposable {
    sbx: Sbx,
    dirs: Dirs,
    name: String,
}

/// Removes the dedicated scratch sandbox when dropped, however the run ends:
/// after the session, or early with an error.
struct DisposeGuard;

impl DisposeGuard {
    /// Armed before the sandbox is created, so that a create cut short is cleaned up too.
    fn arm(sbx: &Sbx, dirs: &Dirs, name: &str) -> Self {
        let disposable = Disposable { sbx: sbx.clone(), dirs: dirs.clone(), name: name.to_string() };
        *DISPOSABLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(disposable);
        Self
    }
}

impl Drop for DisposeGuard {
    fn drop(&mut self) {
        dispose();
    }
}

/// Removes the dedicated scratch sandbox of this run, if there is one. Also
/// called on Ctrl-C, where the process exits without running destructors. The
/// lock is held while removing, so that the other caller waits for it.
pub fn dispose() {
    let mut pending = DISPOSABLE.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(Disposable { sbx, dirs, name }) = pending.take() else { return };
    // sbx may not have got as far as creating it.
    if !sbx.exists(&name).unwrap_or(true) {
        let _ = state::forget(&dirs, &name, false);
        return;
    }
    let attached = lock::sessions(&dirs, &name);
    if !attached.is_empty() {
        log::info(format!(
            "this was a dedicated scratch sandbox, but {} other session(s) still use it; `sbx rm {name}` removes it",
            attached.len()
        ));
        return;
    }
    log::info("this was a dedicated scratch sandbox; cleaning it up");
    if let Err(err) = remove_sandbox(&sbx, &dirs, &name, false) {
        log::warn(format!("could not remove it: {err:#}. Remove it with `sbx rm {name}`."));
    }
}

/// Registers the Vertex AI access token as a custom secret of the sandbox. sbx
/// runs the token command on the host and keeps the token fresh; the sandbox
/// only ever holds the placeholder.
/// Registers the token secret unless `registered` shows sbx already has this
/// one; returns what to record as registered.
fn register_vertex_secret(
    sbx: &Sbx,
    profile: &Profile,
    name: &str,
    registered: Option<&str>,
) -> Result<Option<String>> {
    let Some(vertex) = &profile.vertex else { return Ok(None) };
    let args = vertex.secret_args(name, profile.vertex_token_env.as_deref());
    let fingerprint = args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ");
    if registered == Some(fingerprint.as_str()) {
        log::ok("Vertex AI access token already registered with sbx");
        return Ok(Some(fingerprint));
    }
    log::step("Registering the Vertex AI access token with sbx");
    log::info(format!("project {}, region {}", vertex.project, vertex.region));
    log::info(format!(
        "token: `{}` on the host, refresh {}, sent to {}",
        vertex.token_command,
        vertex.refresh,
        vertex.hosts.join(", ")
    ));
    sbx.run(args).with_context(|| {
        format!(
            "registering the token secret (does `{}` print a token on the host? \
             `sbx secret set-custom --show-error` shows why sbx rejected it)",
            vertex.token_command
        )
    })?;
    log::ok("the sandbox proxy adds the token to Vertex AI requests; it never enters the sandbox");
    Ok(Some(fingerprint))
}

/// `NAME=placeholder` for the agent's environment when the token is read from one.
fn vertex_env(profile: &Profile, name: &str) -> Option<String> {
    let env = profile.vertex.as_ref().and(profile.vertex_token_env.as_deref())?;
    Some(format!("{env}={}", vertex::placeholder(name)))
}

/// Makes sure the latest build of a nightly image is in the sandbox runtime,
/// downloading it with progress when it is not, and answers that build and
/// how `sbx create` gets the image: from the runtime (`never`) or, when sand
/// could not download it, by pulling it itself (`always`).
fn prepare_nightly(sbx: &Sbx, dirs: &Dirs, image: &str) -> (Option<String>, template::Pull) {
    use template::Pull;
    let loaded = image::loaded(dirs, image);
    // Restarted onto a build the last session downloaded: no need to ask the registry.
    if let Some(wanted) = update::switch_requested()
        && loaded.as_deref() == Some(wanted.as_str())
    {
        return (loaded, Pull::Never);
    }
    let latest = match registry::digest(image) {
        Ok(digest) => digest,
        Err(err) => {
            if let Some(loaded) = loaded {
                log::warn(format!(
                    "cannot ask the registry about {image} ({err:#}); using the build sand downloaded ({})",
                    registry::short(&loaded)
                ));
                return (Some(loaded), Pull::Never);
            }
            log::warn(format!("cannot tell which build of {image} this is: {err:#}"));
            return (None, Pull::Always);
        }
    };
    if loaded.as_deref() == Some(latest.as_str()) {
        log::ok(format!("{image} ({}) is already downloaded", registry::short(&latest)));
        return (Some(latest), Pull::Never);
    }
    image::clean(dirs);
    let mut total = 0;
    let downloaded = {
        let mut bar = log::progress(format!("downloading {image}"));
        image::download(dirs, image, &mut |done, all| {
            total = all;
            bar.set(done, all);
        })
    };
    let archive = match downloaded {
        Ok(archive) => archive,
        Err(err) => {
            log::warn(format!("sand could not download {image} ({err:#}); sbx pulls it instead"));
            return (Some(latest), Pull::Always);
        }
    };
    log::ok(format!("downloaded {image} ({}, {})", registry::short(&archive.digest), image::bytes(total)));
    let loading = log::spinner("loading the image into the sandbox runtime");
    let result = image::load(sbx, dirs, &archive);
    drop(loading);
    match result {
        Ok(()) => (Some(archive.digest.clone()), Pull::Never),
        Err(err) => {
            log::warn(format!("sbx could not load the downloaded image ({err:#}); sbx pulls it instead"));
            (Some(latest), Pull::Always)
        }
    }
}

/// Whether `sbx create` pulls the image itself.
fn pulled_by_sbx(cmd: &[OsString]) -> bool {
    !cmd.windows(2).any(|w| w[0] == "--pull" && w[1] == "never")
}

fn create_sandbox(sbx: &Sbx, dirs: &Dirs, config: &Config, req: &Request) -> Result<SandboxState> {
    log::step(format!("Creating sandbox '{}' for {}", req.name, req.profile.name));
    for line in req.mounts.describe() {
        log::info(line);
    }
    let mut cmd = args!["create", "--name", &req.name];
    let mut template = req.template.clone();
    let mut image_digest = None;
    if let Some(name) = &req.template {
        let resolved = template::resolve(sbx, dirs, config, name)?;
        log::info(format!("template: {name} ({})", resolved.image));
        if req.profile.nightly {
            log::info("nightly: not used, the template decides the image");
        }
        cmd.extend(resolved.create_args());
    } else if req.profile.nightly {
        match harness::nightly_image(&req.profile.agent) {
            Some(image) => {
                let (digest, pull) = prepare_nightly(sbx, dirs, &image);
                image_digest = digest;
                let build = image_digest.as_deref().map(|d| format!(" ({})", registry::short(d))).unwrap_or_default();
                log::info(format!("nightly image: {image}{build}"));
                cmd.extend(template::Resolved { image: image.clone(), pull }.create_args());
                template = Some(image);
            }
            None => {
                log::warn(format!("no nightly image is known for agent '{}'; using the sbx default", req.profile.agent))
            }
        }
    }
    if !req.mcp.is_empty() {
        cmd.extend(args!["--static-mcp", req.mcp.join(",")]);
    }
    cmd.push(OsString::from(&req.profile.agent));
    // A sandbox without a primary workspace is created mountless; its extra
    // mounts are attached afterwards because the first path would become primary.
    let mut mounts = MountSet { primary: req.mounts.primary.clone(), extras: Vec::new() };
    if let Some(primary) = &req.mounts.primary {
        cmd.push(primary.create_arg());
        cmd.extend(req.mounts.extras.iter().map(Mount::create_arg));
        mounts.extras = req.mounts.extras.clone();
    }
    let waiting = if pulled_by_sbx(&cmd) {
        "waiting for sbx (downloading a new image can take a few minutes)"
    } else {
        "waiting for sbx"
    };
    sbx.run_slow(cmd, waiting)?;
    let state = SandboxState {
        name: req.name.clone(),
        harness: req.profile.name.clone(),
        agent: req.profile.agent.clone(),
        kind: req.kind,
        mounts,
        mcp: req.mcp.clone(),
        template,
        image_digest,
        declined_digest: None,
        internal_mounts: Vec::new(),
        vertex_secret: None,
        created_at: state::now(),
        host_actions: None,
    };
    state::save(dirs, &state)?;
    log::ok("sandbox created");
    Ok(state)
}

/// Warns about mounts that reach sand's per-sandbox directories: through them
/// the agent could read other sandboxes' history and, read-write, change it and
/// file network prompts in another sandbox's name.
fn warn_exposing<'a>(dirs: &Dirs, mounts: impl Iterator<Item = &'a Mount>) {
    let sandboxes = dirs.sandboxes_dir();
    for mount in mounts.filter(|m| mounts::exposes(&m.path, &sandboxes)) {
        let what = match mount.mode {
            Mode::Ro => "read the history of every sandbox sand manages",
            Mode::Rw => {
                "read and change the history of every sandbox sand manages and file network prompts in their name"
            }
        };
        log::warn(format!(
            "{} contains sand's per-sandbox data ({}): the agent can {what}; mount a narrower directory",
            mount.path.display(),
            sandboxes.display()
        ));
    }
}

/// Makes `change` to the sandbox's record and to `state`, which also picks up
/// what other sessions of the sandbox recorded meanwhile.
fn record(dirs: &Dirs, state: &mut SandboxState, change: impl Fn(&mut SandboxState)) -> Result<()> {
    match state::update(dirs, &state.name, &change)? {
        Some(saved) => *state = saved,
        None => {
            change(state);
            state::save(dirs, state)?;
        }
    }
    Ok(())
}

fn apply_plan(sbx: &Sbx, dirs: &Dirs, state: &mut SandboxState, plan: Plan) -> Result<()> {
    for note in &plan.notes {
        log::warn(note);
    }
    if plan.is_noop() {
        return Ok(());
    }
    log::step("Updating mounts");
    for mount in &plan.umount {
        log::info(format!("unmounting {mount}"));
        sbx.run(args!["umount", &state.name, mount.umount_spec()])?;
        record(dirs, state, |s| s.mounts.extras.retain(|m| m.path != mount.path))?;
    }
    for mount in &plan.mount {
        log::info(format!("mounting {mount}"));
        sbx.run(args!["mount", &state.name, mount.mount_spec()])?;
        record(dirs, state, |s| {
            s.mounts.extras.retain(|m| m.path != mount.path);
            s.mounts.extras.push(mount.clone());
        })?;
    }
    // The extras are what the steps above left, with what other sessions mounted meanwhile.
    record(dirs, state, |s| s.mounts.primary = plan.result.primary.clone())?;
    log::ok("mounts updated");
    Ok(())
}

/// Mounts sand's own directories: the runtime dir (status line, staged config),
/// the network-prompt bridge and, unless the sandbox is disposable, host-backed
/// history directories.
/// With `worktrees`, also the directory of the session worktrees, at the same
/// path as on the host. The bridge is mounted once something in the session
/// files requests for sand through a UI mod or the MCP server.
fn ensure_internal_mounts(
    sbx: &Sbx,
    dirs: &Dirs,
    config: &Config,
    profile: &Profile,
    state: &mut SandboxState,
    worktrees: bool,
    acp: bool,
) -> Result<()> {
    let home = config.sandbox_home();
    let runtime = dirs.runtime_dir(&state.name);
    let mut wanted = vec![(runtime, format!("{home}/{RUNTIME_DIR_NAME}"), Mode::Ro)];
    let worktrees_dir = dirs.worktrees_dir(&state.name);
    if worktrees || state.internal_mounts.iter().any(|m| Path::new(&m.host) == worktrees_dir) {
        let target = container_path(&worktrees_dir.to_string_lossy());
        wanted.push((worktrees_dir, target, Mode::Rw));
    }
    if profile.bridged(acp) {
        wanted.push((dirs.policy_dir(&state.name), format!("{home}/{POLICY_DIR_NAME}"), Mode::Ro));
        wanted.push((dirs.requests_dir(&state.name), format!("{home}/{REQUESTS_DIR_NAME}"), Mode::Rw));
    }
    if state.kind != Kind::Dedicated {
        for rel in &profile.history {
            let host = dirs.history_dir(&state.name).join(rel.replace('/', "_"));
            wanted.push((host, format!("{home}/{}", rel.trim_matches('/')), Mode::Rw));
        }
    }
    // sbx restores saved mounts when a sandbox starts and fails if a host
    // directory is gone, so these must exist on every launch.
    for (host, _, _) in &wanted {
        fs::create_dir_all(host).with_context(|| format!("creating {}", host.display()))?;
    }
    let missing: Vec<InternalMount> = wanted
        .into_iter()
        .map(|(host, target, mode)| InternalMount { host: host.to_string_lossy().into_owned(), target, mode })
        .filter(|m| !state.internal_mounts.contains(m))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    log::step("Mounting sand's own directories");
    let worktrees_dir = dirs.worktrees_dir(&state.name);
    let (outside, home): (Vec<&InternalMount>, Vec<&InternalMount>) =
        missing.iter().partition(|m| Path::new(&m.host) == worktrees_dir);
    let quoted =
        |mounts: &[&InternalMount]| mounts.iter().map(|m| shell_quote(&m.target)).collect::<Vec<_>>().join(" ");
    if !home.is_empty() {
        sbx.exec_sh(&state.name, &format!("mkdir -p {}", quoted(&home)))?;
    }
    // The worktrees' path is outside the sandbox user's home, where it may not create it.
    if !outside.is_empty() {
        let targets = quoted(&outside);
        sbx.exec_sh(
            &state.name,
            &format!("mkdir -p {targets} 2>/dev/null || {{ sudo -n mkdir -p {targets} && sudo -n chown \"$(id -u):$(id -g)\" {targets}; }}"),
        )?;
    }
    for mount in missing {
        let what = if mount.target.ends_with(POLICY_DIR_NAME) || mount.target.ends_with(REQUESTS_DIR_NAME) {
            "network prompts"
        } else if Path::new(&mount.host) == worktrees_dir {
            "worktrees"
        } else if mount.mode == Mode::Ro {
            "status"
        } else {
            "history"
        };
        log::info(format!("{what}: {} → {}", mount.host, mount.target));
        let mut spec = OsString::from(&mount.host);
        spec.push(format!(":{}:{}", mount.target, mount.mode));
        sbx.run(args!["mount", &state.name, spec])?;
        record(dirs, state, |s| {
            if !s.internal_mounts.contains(&mount) {
                s.internal_mounts.push(mount.clone());
            }
        })?;
    }
    log::ok("mounted");
    Ok(())
}

/// Refreshes sbx's shared skills store from the host. sbx mounts the store
/// where the agent reads skills each time the sandbox starts.
fn import_skills(sbx: &Sbx) -> Result<()> {
    log::step("Importing host skills into sbx's shared skills store");
    if sbx.status(args!["skills", "import", "--force"])?.success() {
        log::ok("skills imported");
    } else {
        log::warn("`sbx skills import` failed; host skills are not shared with the sandbox (is sbx up to date?)");
    }
    Ok(())
}

fn sync_config(
    sbx: &Sbx,
    dirs: &Dirs,
    config: &Config,
    profile: &Profile,
    name: &str,
    workspace: Option<&Path>,
) -> Result<()> {
    if profile.sandbox_config_dir.is_none() {
        log::info(format!("'{}' has no configuration profile; nothing is copied from the host", profile.name));
        return Ok(());
    }
    let home = config.sandbox_home();
    let host_dir = sync::host_config_dir(profile, &dirs.home);
    match &host_dir {
        Some(dir) if dir.is_dir() => {
            log::step(format!("Copying {} configuration from {}", profile.name, dir.display()))
        }
        _ => log::step(format!("Applying sand's {} settings (no host configuration found)", profile.name)),
    }
    let runtime = dirs.runtime_dir(name);
    let read = |rel: &str| sbx.read_file(name, &format!("{home}/{rel}"));
    let settings = sync::plan_settings(profile, &dirs.home, home, &dirs.sandbox_dir(name).join("base"), &read)?;
    if let Some(settings) = &settings {
        log::info(format!(
            "settings: sandbox defaults + host settings + bypass-permissions overlay → ~/{}",
            settings.rel
        ));
        if !settings.withheld.is_empty() {
            log::warn(format!(
                "not copying credential-like entries from the host settings: {} (use `sbx secret set` instead)",
                settings.withheld.join(", ")
            ));
        }
    }
    let generated = network::mod_files(profile);
    let staged = sync::stage(profile, &dirs.home, home, &runtime.join("sync"), settings, &generated)?;
    // sbx writes its instructions into the parent of the primary workspace.
    let instructions = workspace.and_then(Path::parent).map(|parent| {
        let parent = container_path(&parent.to_string_lossy());
        format!("{}/CLAUDE.md", parent.trim_end_matches('/'))
    });
    fs::write(runtime.join(sync::SANDBOX_INSTRUCTIONS_FILE), sync::SANDBOX_INSTRUCTIONS)?;
    fs::write(runtime.join("apply.sh"), sync::apply_script(home, instructions.as_deref()))?;
    log::info(format!(
        "{} file(s) staged, {} changed since the last launch; credentials are never copied",
        staged.total, staged.updated
    ));
    sbx.run(args!["exec", name, "sh", format!("{home}/{RUNTIME_DIR_NAME}/apply.sh")])?;
    log::ok("configuration applied");
    Ok(())
}

/// Variables by which a terminal makes itself known. The agent picks how to
/// raise a desktop notification (the escape sequence its terminal turns into
/// one, under the terminal's own notification permission) by them, and inside
/// the sandbox it cannot see the host terminal's.
const TERMINAL_ENV: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "ITERM_SESSION_ID",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
];

/// `NAME=value` for each terminal variable `lookup` finds set. Where only
/// `TERM` names the terminal (Ghostty or kitty reached over SSH, which forwards
/// nothing else), `TERM_PROGRAM` is derived from it; `TERM` itself stays the
/// sandbox's, whose terminfo may not know the host terminal's.
fn terminal_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let get = |name: &str| lookup(name).filter(|v| !v.is_empty());
    let mut pairs: Vec<String> =
        TERMINAL_ENV.iter().filter_map(|name| get(name).map(|v| format!("{name}={v}"))).collect();
    if get("TERM_PROGRAM").is_none() {
        let program = match get("TERM").as_deref() {
            Some("xterm-ghostty") => Some("ghostty"),
            Some("xterm-kitty") => Some("kitty"),
            _ => None,
        };
        pairs.extend(program.map(|p| format!("TERM_PROGRAM={p}")));
    }
    pairs
}

struct TernHandoff {
    /// Tern's executable.
    tern: String,
    /// The id of the custom agent running `sand <harness> --acp`.
    agent: String,
}

/// In a Tern pane that opens agent CLIs as ACP chats, with sand registered
/// there (`--install-acp tern`), the session opens in Tern's chat instead of
/// the agent's terminal UI. Tern starts `sand <harness> --acp` in the current
/// directory, so only a session that picks the same sandbox is handed over.
/// Questions are asked and changes the command line asks for are made here
/// first; the ACP session keeps the sandbox's mounts and MCP servers.
/// The session `--from` names, found before anything is set up so that a
/// wrong name fails early.
fn carried_session(
    args: &RunArgs,
    req: &Request,
    dirs: &Dirs,
    config: &Config,
    native: bool,
) -> Result<Option<transcript::Session>> {
    let Some(spec) = &args.from else { return Ok(None) };
    let profile = &req.profile;
    if !native && profile.prompt_args.is_none() {
        bail!(
            "{} takes no first prompt on its command line, which --from needs; run it natively in Tern, \
             or set harness.{}.prompt_args in config.toml",
            profile.name,
            profile.name
        );
    }
    let workspace = req.mounts.primary.as_ref().map(|m| container_path(&m.path.to_string_lossy()));
    let sessions = transcript::discover(dirs, config);
    let session = transcript::pick(&sessions, spec, workspace.as_deref())?.clone();
    log::info(format!(
        "continuing {} session {} from {}: “{}”",
        crate::tern::product_name(session.kind.harness()),
        session.id,
        session.sandbox.as_deref().map_or("the host".to_string(), |name| format!("sandbox '{name}'")),
        session.title.as_deref().unwrap_or("")
    ));
    Ok(Some(session))
}

fn tern_handoff(
    args: &RunArgs,
    req: &Request,
    dirs: &Dirs,
    config: &Config,
    cwd: &Path,
    native: bool,
) -> Option<TernHandoff> {
    let tern = crate::tern::acp_executable(|name| env::var(name).ok())?;
    if args.acp || args.no_attach || req.profile.acp_command.is_empty() {
        return None;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    let settings = crate::tern::settings_path(dirs).ok().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    let default_harness = req.profile.name == config.default_harness();
    let Some(agent) = crate::tern::find_agent(&settings, &req.profile.name, default_harness) else {
        if !native && !crate::tern::has_sand_agent(&settings) {
            log::info(format!(
                "in Tern, `sand {} --install-acp tern` opens sessions in Tern's chat instead",
                req.profile.name
            ));
        }
        return None;
    };

    let here = Mount::parse(".", cwd, &dirs.home).ok().map(|m| m.path);
    let reason = if req.kind != Kind::Project {
        Some("a scratch sandbox")
    } else if args.worktree.is_some() {
        Some("--worktree")
    } else if args.name.is_some() {
        Some("--name")
    } else if req.mounts.primary.as_ref().map(|m| &m.path) != here.as_ref() {
        Some("a primary workspace other than this directory")
    } else if !args.agent_args.is_empty() {
        Some("agent arguments")
    } else {
        None
    };
    if let Some(reason) = reason {
        log::info(format!(
            "opening the terminal UI: Tern's chat (agent '{agent}') starts in this directory and cannot take {reason}"
        ));
        return None;
    }
    Some(TernHandoff { tern, agent })
}

/// Runs `tern acp <agent>`, which opens the chat in this pane and starts
/// `sand <harness> --acp`; that session attaches itself. Called once the
/// sandbox is fully set up, which keeps it running until the chat ends; the
/// handoff lock held meanwhile tells the ACP session to skip the setup.
fn open_in_tern(
    handoff: TernHandoff,
    dirs: &Dirs,
    profile: &Profile,
    state: &SandboxState,
    setup: lock::Setup,
    keep_alive: KeepAlive,
) -> Result<i32> {
    let TernHandoff { tern, agent } = handoff;
    // Taken before the setup lock is let go, so that the ACP session sees it.
    let handed_over = lock::hand_over(dirs, &state.name)?;
    drop(setup);
    log::step(format!("Opening {} in Tern's chat (agent '{agent}')", profile.name));
    log::command(format!("{tern} acp {agent}"));
    IN_SESSION.store(true, Ordering::SeqCst);
    let status = std::process::Command::new(&tern).args(["acp", &agent]).status();
    IN_SESSION.store(false, Ordering::SeqCst);
    drop(handed_over);
    drop(keep_alive);
    let status = status.with_context(|| format!("starting {tern}"))?;
    log::step(format!("Session ended ({status})"));
    Ok(status.code().unwrap_or(1))
}

/// Bypass-permissions flags are part of sbx's default agent command, but a
/// bare first argument replaces those defaults, so they are put back.
fn agent_args(profile: &Profile, user: &[String]) -> Vec<String> {
    match user.first() {
        None => Vec::new(),
        Some(first) if first.starts_with('-') => user.to_vec(),
        Some(_) => {
            let mut out = profile.bypass_args.clone();
            out.extend(user.iter().cloned());
            out
        }
    }
}

pub fn run(args: RunArgs, dirs: &Dirs, config: &Config) -> Result<i32> {
    run_inner(args, dirs, config, None, None)
}

/// Resolve the whole conversation, including any provider switches. Only the
/// host's saved sandbox record supplies paths for the new process.
pub fn open(id: Option<&str>, dirs: &Dirs, config: &Config) -> Result<i32> {
    let sessions = transcript::discover(dirs, config);
    let (found, args) = match id {
        Some(id) if !id.trim().is_empty() => {
            let found = transcript::pick(&sessions, id, None)?;
            (found, reopen_target(found, dirs)?)
        }
        Some(_) => bail!("give a conversation id from `sand sessions`"),
        None => {
            let here = dunce::canonicalize(env::current_dir()?)?;
            let here = container_path(&here.to_string_lossy());
            // A sandbox removed outside sand can still have a saved record.
            // If sbx needs sign-in, let normal setup handle it.
            let live = Sbx::prepared(false).list().ok();
            latest_reopen(&sessions, &here, dirs, live.as_deref())
                .context("no conversation to reopen in this directory. Use --from to continue from saved history")?
        }
    };
    run_inner(args, dirs, config, None, Some(found.clone()))
}

fn latest_reopen<'a>(
    sessions: &'a [transcript::Session],
    cwd: &str,
    dirs: &Dirs,
    live: Option<&[String]>,
) -> Option<(&'a transcript::Session, RunArgs)> {
    sessions.iter().find_map(|s| {
        let sandbox = s.sandbox.as_ref()?;
        if s.cwd.as_deref() != Some(cwd) || live.is_some_and(|names| !names.contains(sandbox)) {
            return None;
        }
        Some((s, reopen_target(s, dirs).ok()?))
    })
}

fn reopen_target(found: &transcript::Session, dirs: &Dirs) -> Result<RunArgs> {
    let name = found
        .sandbox
        .as_deref()
        .context("that conversation lives on the host. Use --from to continue it in a sandbox")?;
    validate_name(name)?;
    let saved = state::load(dirs, name)?
        .with_context(|| format!("no sandbox record for '{name}'. Use --from to continue from its history"))?;
    reopen_args(found, &saved)
}

pub(crate) fn reopen_args(found: &transcript::Session, saved: &SandboxState) -> Result<RunArgs> {
    if found.origin.is_some() {
        bail!("this conversation used a terminal or legacy handoff. Use --from to continue from its history");
    }
    let primary = saved.mounts.primary.as_ref().context("the sandbox has no primary workspace")?;
    let cwd = container_path(&primary.path.to_string_lossy());
    if found.sandbox.as_ref() != Some(&saved.name)
        || saved.harness != found.kind.harness()
        || found.cwd.as_deref() != Some(&cwd)
    {
        bail!(
            "the saved conversation does not match the sandbox's harness and primary workspace. Use --from to continue from its history"
        );
    }
    Ok(RunArgs {
        targets: vec![saved.harness.clone(), format!("{}:{}", primary.path.display(), primary.mode)],
        name: Some(saved.name.clone()),
        native: true,
        resume: true,
        ..Default::default()
    })
}

/// Use normal setup and locking for a composer switch. The caller still owns
/// the old agent until the candidate confirms the requested model.
pub fn prepare_native(
    harness: &str,
    workspace: &Path,
    name: Option<String>,
    mode: Mode,
    existing_only: bool,
) -> Result<(native::Info, native::ChatSpec)> {
    let dirs = Dirs::discover()?;
    let config = Config::load(&dirs)?;
    let args = RunArgs {
        targets: vec![harness.to_string(), format!("{}:{mode}", workspace.display())],
        name,
        acp: true,
        resume: existing_only,
        on_conflict: Some(ConflictChoice::Merge),
        ..Default::default()
    };
    let mut prepared = None;
    run_inner(args, &dirs, &config, Some(&mut prepared), None)?;
    prepared.context("sandbox setup was cancelled")
}

fn run_inner(
    args: RunArgs,
    dirs: &Dirs,
    config: &Config,
    target: Option<&mut Option<(native::Info, native::ChatSpec)>>,
    reopen: Option<transcript::Session>,
) -> Result<i32> {
    let cwd = env::current_dir().context("determining the current directory")?;
    let (harness, specs) = split_targets(&args.targets, config, &cwd, &dirs.home);

    if let Some(client) = args.install_acp {
        crate::editor::install(client, dirs, harness.as_deref())?;
        return Ok(0);
    }

    let mut req = build_request(&args, dirs, config, harness, specs)?;
    warn_exposing(dirs, req.mounts.all());
    let shell = opens_shell(&args, config, &req.profile.name);
    let native = native_eligible(&args, &req.profile, config, shell);
    let exact = reopen.is_some();
    if exact && !native {
        bail!("sand open needs an interactive Tern pane and an ACP adapter");
    }
    let carried = match reopen {
        Some(found) => Some(found),
        None => carried_session(&args, &req, dirs, config, native)?,
    };
    // Tern's own chat cannot restore Sand's cross-provider history.
    let handoff = if shell || carried.is_some() { None } else { tern_handoff(&args, &req, dirs, config, &cwd, native) };
    let profile = &req.profile;

    // Before sbx lists the sandboxes, so that what it lists stays true.
    let description = match &req.mounts.primary {
        Some(primary) => format!("{} on {}", profile.name, primary.path.display()),
        None => format!("{} scratch session", profile.name),
    };
    // Fails early, before anything changes, when there can be no worktree.
    if args.worktree.is_some() {
        let Some(primary) = &req.mounts.primary else { bail!("--worktree needs a project directory") };
        worktree::repo_of(&primary.path)?;
    }
    let setup = lock::setup(dirs, &req.name)?;

    // Tern's chat, opened by a session that has just set this sandbox up.
    if target.is_none()
        && args.acp
        && lock::handed_over(dirs, &req.name)
        && let Some(state) = state::load(dirs, &req.name)?
    {
        return attach_prepared(&args, dirs, profile, &state, setup, &description);
    }

    let (sbx, listed) = Sbx::connect_listing(!args.acp)?;
    // From here on, a Tern pane shows setup natively; sbx no longer gets the terminal then.
    let sbx = if target.is_some() || (native && native::start(native_info(&req, dirs))) { sbx.quiet() } else { sbx };
    if exact && !native::active() {
        bail!("sand open needs a native Tern pane and an ACP adapter");
    }
    if args.native && !native::active() {
        log::warn("--native: this terminal does not speak the Tern Surface Protocol; opening the terminal UI");
    }
    log::step(format!("sand: {} in sandbox '{}'", profile.name, req.name));
    if profile.is_basic() {
        log::info(format!(
            "'{}' is not a harness sand has a profile for; running it without config copy, history or status line",
            profile.name
        ));
    }
    // In ACP mode nobody reads it before the agent starts.
    if !args.acp {
        log::info(format!("using {}", sbx.version()?));
        if target.is_none() {
            offer_daemon_restart(dirs)?;
        }
    }
    let attached = lock::sessions(dirs, &req.name);
    if !attached.is_empty() {
        log::info(format!(
            "{} other session(s) attached to this sandbox; this one joins {}",
            attached.len(),
            if attached.len() == 1 { "it" } else { "them" }
        ));
    }

    // --- find out what exists -------------------------------------------------
    log::step("Looking for an existing sandbox");
    let mut exists = match listed {
        Some(names) => names.contains(&req.name),
        None => sbx.exists(&req.name)?,
    };
    let mut current = state::load(dirs, &req.name)?;
    if exact && !exists {
        bail!("sandbox '{}' no longer exists. Use --from to continue from its history", req.name);
    }
    if target.is_some() && args.resume && !exists {
        bail!("sandbox '{}' no longer exists. Retry to set it up", req.name);
    }
    if !exists && current.is_some() {
        log::info("sand has a record of this sandbox but sbx does not; it was removed outside sand (history is kept)");
        state::forget(dirs, &req.name, true)?;
        current = None;
    }
    log::info(if exists { format!("found '{}'", req.name) } else { format!("no sandbox named '{}'", req.name) });

    if (exact || target.is_some()) && exists {
        let saved = current.as_ref().context("the target sandbox is not managed by sand")?;
        if saved.harness != profile.name || saved.mounts.primary != req.mounts.primary {
            bail!("sandbox '{}' has a different harness or workspace", req.name);
        }
    }
    if req.kind == Kind::Dedicated && exists {
        bail!("a sandbox named '{}' already exists; --dedicated-scratch always creates a new one", req.name);
    }
    if args.resume && !exists {
        let hint = if args.name.is_some() {
            ""
        } else if req.explicit_mounts {
            ", or pass --name to pick another sandbox. The first directory picks the sandbox; \
             `sand mount DIR` adds a directory to the current directory's sandbox"
        } else {
            ", or pass --name to pick another sandbox"
        };
        bail!("nothing to resume: there is no sandbox named '{}'. Run without --resume to create it{hint}.", req.name);
    }
    if args.force_recreate || args.recreate {
        let kept = if args.recreate {
            let offered = keepable(&req, current.as_ref(), has_files(&dirs.history_dir(&req.name)));
            let Some(kept) = choose_kept(&req.name, offered, args.acp)? else {
                log::info("aborted; nothing was changed");
                return Ok(1);
            };
            kept
        } else {
            Vec::new()
        };
        let mut keep_history = false;
        for keep in kept {
            match keep {
                Keep::History => keep_history = true,
                Keep::Mounts(extras) => req.mounts.extras.extend(extras),
                Keep::Mcp(servers) => req.mcp.extend(servers),
            }
        }
        if exists {
            lock::ensure_alone(dirs, &req.name, "recreate it")?;
            remove_sandbox(&sbx, dirs, &req.name, keep_history)?;
        } else if !keep_history {
            state::forget(dirs, &req.name, false)?;
        }
        exists = false;
        current = None;
    }

    // A newer nightly image is looked for while the session runs (see `update`);
    // this is the restart onto one the person chose there.
    if let (true, Some(state)) = (exists, current.as_ref())
        && target.is_none()
        && nightly_switch(&req, dirs, state)
        && alone_for_switch(dirs, &req.name)
    {
        // Only the image changes: the new sandbox keeps the mounts and MCP
        // servers of the old one, plus anything this command adds.
        req.mounts = mounts::plan(&state.mounts, &req.mounts, Strategy::Merge).result;
        for server in &state.mcp {
            if !req.mcp.contains(server) {
                req.mcp.push(server.clone());
            }
        }
        remove_sandbox(&sbx, dirs, &req.name, true)?;
        exists = false;
        current = None;
    }

    // Before the sandbox is created, which is when sbx gives the agent its credential.
    // ACP mode has no one to ask.
    if !args.acp
        && signin::ensure(&sbx, profile, exists.then_some(req.name.as_str()), select)? == signin::Outcome::Recreate
    {
        if lock::sessions(dirs, &req.name).is_empty() {
            log::step(format!("Recreating '{}' to pick up the sign-in", req.name));
            if let Some(state) = current.as_ref() {
                req.mounts = mounts::plan(&state.mounts, &req.mounts, Strategy::Merge).result;
                for server in &state.mcp {
                    if !req.mcp.contains(server) {
                        req.mcp.push(server.clone());
                    }
                }
            }
            remove_sandbox(&sbx, dirs, &req.name, true)?;
            exists = false;
            current = None;
        } else {
            log::warn(format!(
                "other sessions use '{}', so it is kept; `sand {} --recreate` creates it again once they end",
                req.name, profile.name
            ));
        }
    }

    mcp::ensure_registered(&sbx, config, &req.mcp)?;

    // --- decide ---------------------------------------------------------------
    let decision = if !exists {
        Decision::Create
    } else if args.resume {
        let load_mcp = match &current {
            Some(state) => req.mcp.iter().filter(|m| !state.mcp.contains(m)).cloned().collect(),
            None => req.mcp.clone(),
        };
        // Like MCP servers, mounts on the command line are added to what the sandbox has.
        // Without any, the current directory is only what picked the sandbox.
        let plan = match &current {
            Some(state) if req.explicit_mounts => mounts::plan(&state.mounts, &req.mounts, Strategy::Merge),
            Some(state) => mounts::plan(&state.mounts, &state.mounts, Strategy::Merge),
            None => {
                if req.explicit_mounts {
                    log::warn(format!(
                        "'{}' was not created by sand, so its mounts are unknown; the mounts on the command line are ignored",
                        req.name
                    ));
                }
                Plan::default()
            }
        };
        Decision::Reuse { plan, load_mcp }
    } else {
        match &current {
            Some(state) => reconcile(&req, state, &args)?,
            None => reconcile_unmanaged(&req, &args)?,
        }
    };

    // Before the sandbox is created or started, so that its gateway finds the credentials.
    let used_mcp: Vec<String> = match &decision {
        Decision::Abort => Vec::new(),
        Decision::Create => req.mcp.clone(),
        Decision::Reuse { load_mcp, .. } => current.iter().flat_map(|s| &s.mcp).chain(load_mcp).cloned().collect(),
    };
    // ACP mode has no terminal to authorize on.
    if !args.acp {
        let can_prompt = std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !native::active();
        mcp::ensure_authorized(&sbx, &used_mcp, can_prompt)?;
    }

    let mut disposal = None;
    let (mut state, plan, load_mcp) = match decision {
        Decision::Abort => {
            log::info("aborted; nothing was changed");
            return Ok(1);
        }
        Decision::Create => {
            if exists {
                lock::ensure_alone(dirs, &req.name, "recreate it")?;
                remove_sandbox(&sbx, dirs, &req.name, true)?;
            }
            if req.kind == Kind::Dedicated {
                disposal = Some(DisposeGuard::arm(&sbx, dirs, &req.name));
            }
            // Before the sandbox exists, so that sbx sets the token variable in it.
            let secret = register_vertex_secret(&sbx, profile, &req.name, None)?;
            let mut state = create_sandbox(&sbx, dirs, config, &req)?;
            state.vertex_secret = secret;
            // Extra mounts of a mountless sandbox still have to be attached.
            let pending = mounts::plan(&state.mounts, &req.mounts, Strategy::Merge);
            (state, pending, Vec::new())
        }
        Decision::Reuse { plan, load_mcp } => {
            let mut state = current.unwrap_or_else(|| SandboxState {
                name: req.name.clone(),
                harness: profile.name.clone(),
                agent: profile.agent.clone(),
                kind: req.kind,
                mounts: if args.resume {
                    MountSet::default()
                } else {
                    MountSet { primary: req.mounts.primary.clone(), extras: Vec::new() }
                },
                mcp: Vec::new(),
                template: None,
                image_digest: None,
                declined_digest: None,
                internal_mounts: Vec::new(),
                vertex_secret: None,
                created_at: state::now(),
                host_actions: None,
            });
            log::step(format!("Using existing sandbox '{}'", req.name));
            state.vertex_secret = register_vertex_secret(&sbx, profile, &req.name, state.vertex_secret.as_deref())?;
            (state, plan, load_mcp)
        }
    };
    state::save(dirs, &state)?;

    // --- bring the sandbox up to the requested setup ----------------------------
    // The host directories behind saved mounts must exist before sbx starts the sandbox.
    for mount in &state.internal_mounts {
        let _ = fs::create_dir_all(&mount.host);
    }
    if profile.import_skills {
        import_skills(&sbx)?;
    }
    log::step("Starting the sandbox");
    let keep_alive = sbx.keep_alive(&state.name)?;
    sbx.wait_ready(&state.name, READY_TIMEOUT)?;
    log::ok("sandbox is running");

    apply_plan(&sbx, dirs, &mut state, plan)?;
    let acp = args.acp || native::active();
    ensure_internal_mounts(&sbx, dirs, config, profile, &mut state, args.worktree.is_some(), acp)?;

    if !load_mcp.is_empty() {
        log::step(format!("Attaching MCP servers: {}", load_mcp.join(", ")));
        for server in load_mcp {
            mcp::load(&sbx, &state.name, &server)?;
            record(dirs, &mut state, |s| {
                if !s.mcp.contains(&server) {
                    s.mcp.push(server.clone());
                }
            })?;
        }
        log::ok("MCP servers attached");
    }

    // Extra mounts are working directories of Claude Code, so that `@` suggests their files.
    let mut synced = profile.clone();
    let claude_mod = profile.shipped_mod() == Some(AgentMod::Claude);
    if let Some(extra) = network::working_directories(&state.mounts).filter(|_| claude_mod) {
        sync::deep_merge(&mut synced.overlay, extra);
    }
    let runtime_dir = dirs.runtime_dir(&state.name);
    runtime::write_info(&runtime_dir, &state.name, profile)?;
    // The checks run while the configuration is copied; a native surface does
    // not wait for them at all, its status fills in when they are done.
    let checks = target.is_none().then(|| Checks::start(&sbx, &state, profile, args.acp, &runtime_dir));
    let workspace = state.mounts.primary.as_ref().map(|m| m.path.as_path());
    sync_config(&sbx, dirs, config, &synced, &state.name, workspace)?;

    if let Some(checks) = checks {
        if native::active() {
            native::update(native::Update::Mounts(state.mounts.describe()));
            if let Some(send) = native::updates() {
                checks.deliver(send);
            }
        } else {
            log::step("Checking agent API and MCP servers");
            let (api, mcp_status) = checks.wait();
            runtime::banner(&state.name, profile, &state.mounts, api, &mcp_status);
        }
    }
    if args.no_attach {
        log::ok(format!("sandbox '{}' is ready; `sand {} --resume` attaches to it", state.name, profile.name));
        return Ok(0);
    }
    if profile.statusline != StatuslineKind::Claude && !args.acp && !shell && !native::active() {
        let shows = match profile.statusline {
            StatuslineKind::Codex => "status line shows model, branch, context and limits, but not the sandbox",
            _ => "cannot run a custom status line",
        };
        log::info(format!(
            "{} {shows}; run `sand status --name {}` in another terminal to see this again",
            profile.name, state.name
        ));
    }

    // --- hand over to the agent -------------------------------------------------
    if let Some(handoff) = handoff.filter(|_| !shell && !native::active()) {
        return open_in_tern(handoff, dirs, profile, &state, setup, keep_alive);
    }
    let worktree = match args.worktree() {
        Some(requested) => Some(open_worktree(dirs, &state, requested)?),
        None => None,
    };
    let description = match &worktree {
        Some(wt) => format!("{description}, in worktree {}", wt.name),
        None => description,
    };
    let session = lock::attach(dirs, &state.name, &description)?;
    // Others may set the sandbox up again from here on: it is ready.
    drop(setup);
    let workdir = worktree.as_ref().map(|wt| wt.path.as_path());
    if let Some(target) = target {
        let mut info = native_info(&req, dirs);
        info.mounts = state.mounts.describe();
        let spec = native_spec(&sbx, dirs, config, profile, &state, workdir, keep_alive, session, &description, None);
        *target = Some((info, spec));
        return Ok(0);
    }
    let mut session = Some(session);
    let code = if shell {
        attach_shell(&sbx, profile, &state, workdir, keep_alive).map(|s| s.code().unwrap_or(1))
    } else if native::active() {
        let mut spec = native_spec(
            &sbx,
            dirs,
            config,
            profile,
            &state,
            workdir,
            keep_alive,
            session.take().unwrap(),
            &description,
            carried,
        );
        spec.exact = exact;
        IN_SESSION.store(true, Ordering::SeqCst);
        let result = native::chat(spec).unwrap_or_else(|| Err(anyhow::anyhow!("the native session is gone")));
        IN_SESSION.store(false, Ordering::SeqCst);
        result
    } else {
        attach(
            &sbx,
            dirs,
            Some(config),
            &args,
            profile,
            &state,
            workdir,
            Some(keep_alive),
            &description,
            carried.as_ref(),
        )
        .map(|s| s.code().unwrap_or(1))
    };
    if let Some(wt) = worktree {
        close_worktree(wt, &profile.name);
    }
    let code = code?;
    // Before the disposal, which looks for other sessions.
    drop(session);
    let disposed = disposal.is_some();
    drop(disposal);
    // A native chat can end in another harness's sandbox than it started in.
    match native::moved_to().filter(|place| place.sandbox != state.name) {
        Some(place) => log::info(kept(&place.sandbox, &place.harness, !is_default(dirs, &place, workspace))),
        None if !disposed => log::info(kept(&state.name, &profile.name, false)),
        None => {}
    }
    Ok(code)
}

/// Whether `sand <harness>` in `workspace` finds the sandbox of `place` without its name.
fn is_default(dirs: &Dirs, place: &native::Place, workspace: Option<&Path>) -> bool {
    workspace.is_some_and(|w| state::default_name(dirs, &place.harness, w).is_ok_and(|name| name == place.sandbox))
}

/// How to get back to a sandbox that outlives its session.
fn kept(sandbox: &str, harness: &str, by_name: bool) -> String {
    let name = if by_name { format!(" --name {sandbox}") } else { String::new() };
    format!("sandbox '{sandbox}' is kept; `sand {harness} --resume{name}` attaches to it again")
}

/// The agent API and MCP checks, under way in the background. The API probe
/// is the slow one (over a second for Vertex AI); the two run side by side.
struct Checks(thread::JoinHandle<(ApiState, Vec<mcp::McpStatus>)>);

impl Checks {
    fn start(sbx: &Sbx, state: &SandboxState, profile: &Profile, acp: bool, runtime_dir: &Path) -> Self {
        let (sbx, name, servers, profile, runtime_dir) =
            (sbx.clone(), state.name.clone(), state.mcp.clone(), profile.clone(), runtime_dir.to_path_buf());
        Self(thread::spawn(move || {
            thread::scope(|scope| {
                let api =
                    scope.spawn(|| if acp { ApiState::Skipped } else { runtime::check_api(&sbx, &name, &profile) });
                let mcp_status = mcp::status(&sbx, &servers);
                if let Err(err) = runtime::write_mcp_status(&runtime_dir, &mcp_status) {
                    log::warn(format!("could not write the MCP status for the status line: {err:#}"));
                }
                (api.join().unwrap_or(ApiState::Unreachable), mcp_status)
            })
        }))
    }

    fn wait(self) -> (ApiState, Vec<mcp::McpStatus>) {
        self.0.join().unwrap_or((ApiState::Unreachable, Vec::new()))
    }

    /// Hands the results to `send` once they are in, without waiting for them.
    fn deliver(self, send: impl Fn(native::Update) -> bool + Send + 'static) {
        thread::spawn(move || {
            let (api, mcp_status) = self.wait();
            if send(native::Update::Mcp(mcp_status)) {
                send(native::Update::Api(api));
            }
        });
    }
}

/// Whether the session may be drawn natively in Tern, should the terminal
/// turn out to speak the Tern Surface Protocol.
fn native_eligible(args: &RunArgs, profile: &Profile, config: &Config, shell: bool) -> bool {
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let forced = args.forced_native();
    let configured = config.tern_native.unwrap_or(true);
    let no_agent = args.no_attach || shell;
    let eligible = tty && native::eligible(args.acp, no_agent, profile, &args.agent_args, forced, configured);
    if forced == Some(true) && !eligible {
        log::warn("--native: not drawing natively (it needs a terminal and an agent with an ACP command)");
    }
    if tty && !eligible && !args.agent_args.is_empty() && env::var("TERM_PROGRAM").is_ok_and(|t| t == "tern") {
        log::info("opening the terminal UI: Tern draws sessions natively only without agent arguments");
    }
    eligible
}

/// Whether the session opens a shell in the sandbox instead of the agent:
/// `--shell`, else the `attach` config key. Anything on the command line that
/// asks for the agent (`--no-shell`, `--native`, `--acp`, agent arguments)
/// wins over the config; so does `--no-attach`, which opens nothing.
fn opens_shell(args: &RunArgs, config: &Config, harness: &str) -> bool {
    if args.shell {
        return true;
    }
    if args.no_shell || args.native || args.acp || args.no_attach || args.from.is_some() || !args.agent_args.is_empty()
    {
        return false;
    }
    config.attach(harness) == Attach::Shell
}

/// Whose quotas the session's agent spends, when it signs in with a subscription.
fn usage_source(profile: &Profile, config: &Config) -> Option<crate::usage::Source> {
    if profile.vertex.is_some() || !config.usage_limits.unwrap_or(true) {
        return None;
    }
    crate::usage::Source::of(&profile.agent)
}

/// What the native surface shows about the session before the sandbox is set up.
fn native_info(req: &Request, dirs: &Dirs) -> native::Info {
    let profile = &req.profile;
    let (mut model, mut effort) = sync::host_model(profile, &dirs.home);
    // The default the person set in the model picker comes before the host's settings.
    let preferences = native::models::Preferences::load(dirs).unwrap_or_default();
    if let Some(default) = preferences.default.filter(|d| d.model.harness == profile.name) {
        model = Some(default.model.name);
        effort = default.effort.map(|(_, name)| name).or(effort);
    }
    let api_host = profile.api_check_url.as_deref().map(|url| {
        let rest = url.split("//").nth(1).unwrap_or(url);
        rest.split('/').next().unwrap_or(rest).to_string()
    });
    native::Info {
        harness: profile.name.clone(),
        product: crate::tern::product_name(&profile.name).to_string(),
        sandbox: req.name.clone(),
        workspace: req.mounts.primary.as_ref().map(|m| tilde(&m.path, &dirs.home)),
        workspace_dir: req.mounts.primary.as_ref().map(|m| m.path.clone()),
        mounts: req.mounts.describe(),
        mcp: req.mcp.iter().map(|name| mcp::McpStatus { name: name.clone(), state: mcp::McpState::Unknown }).collect(),
        agent_mcp: Vec::new(),
        mcp_awaited: false,
        api: None,
        api_host,
        vertex: profile.vertex.is_some(),
        git: None,
        model,
        effort,
        image: None,
        tern_review: None,
        tern_chips: false,
        tern_tray: false,
        checkout_shown: false,
        agent: None,
        verbose: crate::log::verbose(),
        prompts: Some(dirs.history_dir(&req.name).join(native::prompts::FILE)),
        dirs: Some(dirs.clone()),
    }
}

fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// What to look for newer builds of while the agent runs: the sandbox's
/// nightly image, when it runs one (or sbx's default image, with `nightly` on).
fn updater_watch(
    sbx: &Sbx,
    dirs: &Dirs,
    config: &Config,
    profile: &Profile,
    state: &SandboxState,
) -> Option<update::Watch> {
    if !profile.nightly {
        return None;
    }
    let image = harness::nightly_image(&profile.agent)?;
    if state.template.as_ref().is_some_and(|t| *t != image) {
        return None;
    }
    let watch = update::Watch {
        dirs: dirs.clone(),
        sbx: sbx.quiet(),
        sandbox: state.name.clone(),
        image,
        product: crate::tern::product_name(&profile.name).to_string(),
        mode: config.nightly_updates.unwrap_or_default(),
    };
    Some(watch)
}

/// Links this session with `sandd`, which hands it its agent's requests
/// (when it answers them: `bridge`), tells it whether it is the sandbox's
/// primary, and keeps the status line's MCP servers (`statusline_mcp`) fresh.
fn link(dirs: &Dirs, state: &SandboxState, description: &str, bridge: bool, statusline_mcp: Vec<String>) -> Link {
    Link::start(
        dirs,
        SessionInfo {
            sandbox: state.name.clone(),
            session: attention::session_id(),
            started: state::now(),
            description: description.to_string(),
            pane: panes::own_pane(),
            bridge,
            statusline_mcp,
        },
    )
}

pub struct Services {
    pub usage_poke: Option<Box<dyn Fn() + Send>>,
    pub activity_ask: Option<Box<dyn Fn() + Send>>,
    /// Ends the session's services (the updater, the bridge, its Allow all),
    /// logging what it allowed: quick, and in order with what starts next.
    pub(crate) finish: Option<Box<dyn FnOnce() + Send>>,
    /// Lets go of the sandbox (the session lock, the keep-alive): after
    /// `finish`, and it can take a second while sbx stops.
    pub(crate) release: Option<Box<dyn FnOnce() + Send>>,
}

impl Services {
    /// Ends the services now and lets go of the sandbox in the background:
    /// for a chat that goes on with another provider.
    pub fn retire(mut self) {
        if let Some(finish) = self.finish.take() {
            finish();
        }
        if let Some(release) = self.release.take() {
            std::thread::spawn(release);
        }
    }
}

impl Drop for Services {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            finish();
        }
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Keep setup, adapter startup and activation separate. A model preview
/// never registers a second approval handler or changes the current policy.
#[allow(clippy::too_many_arguments)]
fn native_spec(
    sbx: &Sbx,
    dirs: &Dirs,
    config: &Config,
    profile: &Profile,
    state: &SandboxState,
    workdir: Option<&Path>,
    keep_alive: KeepAlive,
    session: lock::SessionLock,
    description: &str,
    from: Option<transcript::Session>,
) -> native::ChatSpec {
    let source = usage_source(profile, config);
    let limits = config.usage_limits.unwrap_or(true);
    let watch = updater_watch(sbx, dirs, config, profile, state);
    let workspace = workdir.map(Path::to_path_buf).or_else(|| state.mounts.primary.as_ref().map(|m| m.path.clone()));
    native::ChatSpec {
        sbx: sbx.clone(),
        launch: acp_launch(profile, state, workdir),
        context: context_launch(profile, state, workdir),
        shell: shell_launch(state, workdir, shell_env(profile, state)),
        log: dirs.runtime_dir(&state.name).join("acp-agent.log"),
        paths: acp::PathMap::new(&state.mounts),
        cwd: workspace
            .as_ref()
            .map(|p| container_path(&p.to_string_lossy()))
            .unwrap_or_else(|| config.sandbox_home().to_string()),
        profile: profile.clone(),
        sandbox: state.name.clone(),
        mcp: state.mcp.clone(),
        servers: if profile.acp_tools {
            serde_json::json!([network::mcp_server(config.sandbox_home())])
        } else {
            serde_json::json!([])
        },
        workspace,
        mode: state.mounts.primary.as_ref().map_or(Mode::Rw, |m| m.mode),
        mounts: {
            let (dirs, name) = (dirs.clone(), state.name.clone());
            Arc::new(move || {
                let state = state::load(&dirs, &name).ok().flatten();
                state.map(|s| s.mounts.all().map(|m| m.path.clone()).collect()).unwrap_or_default()
            })
        },
        from,
        exact: false,
        others: Some(native::Others {
            finder: transcript::Finder::new(dirs, config),
            runtime: dirs.runtime_dir(&state.name),
            sandbox_home: config.sandbox_home().to_string(),
        }),
        activate: {
            let (sbx, dirs, state, profile, description) =
                (sbx.clone(), dirs.clone(), state.clone(), profile.clone(), description.to_owned());
            Box::new(move || {
                let (sbx, dirs, state, profile, description) = (&sbx, &dirs, &state, &profile, description.as_str());
                log::step(format!("Starting {}", crate::tern::product_name(&profile.name)));
                // Mounts and hosts the agent asks for, and sbx's network approvals, show in the pane;
                // without it sand asks about the approvals on the host, unless network prompts are off.
                network::remember_auto_approve(dirs, &state.name);
                let hooks = native::bridge_hooks();
                let (prompts, bridged) = (profile.network_prompts, profile.bridged(true));
                let answers = hooks.is_some() || bridged || prompts;
                let link = link(dirs, state, description, answers, Vec::new());

                if let (Some(source), Some(send)) = (source.clone(), native::updates()) {
                    link.watch_limits(source, move |limits| {
                        send(native::Update::Limits(limits.into()));
                    });
                }
                if let Some(send) = native::updates() {
                    link.on_activity(move |activity| {
                        send(native::Update::Activity(activity));
                    });
                }
                if let Some(send) = native::updates() {
                    link.on_accounts(move |accounts| {
                        send(native::Update::Accounts(accounts));
                    });
                }
                // While this session is the sandbox's primary, it looks for newer images.
                // Its UI is made when it first looks, and again until the surface takes it.
                let updater = Primary::start(&link, move || {
                    watch.clone().and_then(|watch| update::start_with(watch, Box::new(native::update_ui)))
                });
                // The requests of this session's agent, which the daemon hands it, asked about in this pane.
                let bridge = answers.then(|| {
                    Bridge::start_with(sbx.clone(), dirs.clone(), state.name.clone(), link.handle(), hooks, prompts)
                });

                Services {
                    usage_poke: source.is_some().then(|| {
                        let handle = link.handle();
                        Box::new(move || handle.poke_limits()) as Box<dyn Fn() + Send>
                    }),
                    activity_ask: Some({
                        let handle = link.handle();
                        Box::new(move || {
                            handle.ask_activity();
                            if limits {
                                handle.ask_accounts();
                            }
                        })
                    }),
                    finish: Some(Box::new(move || {
                        drop(updater.finish());
                        let summary = bridge.map(Bridge::finish).unwrap_or_default();
                        // This session's Allow all ends with it.
                        panes::AutoToggle::end();
                        network::end_auto_approve();
                        drop(link);
                        log_summary(&summary);
                    })),
                    release: Some(Box::new(move || {
                        drop(session);
                        drop(keep_alive);
                    })),
                }
            })
        },
    }
}

/// Where a session starts: `workdir` (its worktree) when given, else the primary workspace.
fn start_dir(state: &SandboxState, workdir: Option<&Path>) -> Option<String> {
    let dir = workdir.or_else(|| state.mounts.primary.as_ref().map(|m| m.path.as_path()))?;
    Some(container_path(&dir.to_string_lossy()))
}

/// `sbx exec` of the harness's ACP server, in `workdir` or the primary workspace.
fn acp_launch(profile: &Profile, state: &SandboxState, workdir: Option<&Path>) -> Vec<OsString> {
    let command = profile.acp_command.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ");
    let mut cmd = args!["exec", "-i"];
    if let Some(dir) = start_dir(state, workdir) {
        cmd.extend(args!["--workdir", dir]);
    }
    let env: String = acp_env(profile, &state.name).iter().map(|pair| format!("{} ", shell_quote(pair))).collect();
    cmd.extend(args![&state.name, "bash", "-lc", format!("{}{env}exec {command}", npm_prefix_guard(profile))]);
    cmd
}

/// `sbx exec` of what reads a session's context usage, for Claude Code: the
/// session's id goes last. It reports no status, as it is not the agent.
fn context_launch(profile: &Profile, state: &SandboxState, workdir: Option<&Path>) -> Option<Vec<OsString>> {
    if profile.name != "claude" {
        return None;
    }
    let mut cmd = args!["exec"];
    if let Some(dir) = start_dir(state, workdir) {
        cmd.extend(args!["--workdir", dir]);
    }
    cmd.extend(args![&state.name, "env", format!("{}=0", attention::REPORT_ENV)]);
    cmd.extend(vertex_env(profile, &state.name).map(OsString::from));
    cmd.extend(args!["bash", "-lc", native::context::SCRIPT, "sand"]);
    Some(cmd)
}

/// The ACP agent's environment. The mod loads over ACP too and its host tools
/// name the session from `SAND_SESSION`. Without it their requests would go to
/// the sandbox's primary session, behind that session's questions and asked in
/// its pane. The native chat shows what the agent does itself: no status reports.
fn acp_env(profile: &Profile, name: &str) -> Vec<String> {
    let mut env: Vec<String> = vertex_env(profile, name).into_iter().collect();
    if profile.shipped_mod().is_some() {
        env.push(format!("{}={}", attention::SESSION_ENV, attention::session_id()));
        env.push(format!("{}=0", attention::REPORT_ENV));
    }
    env
}

/// For an ACP command run through npx: creates `$NPM_CONFIG_PREFIX/lib`
/// first. The codex template's prefix holds only `bin/`, and its npm 9 then
/// fails every npx with `ENOENT: lstat '<prefix>/lib'`.
fn npm_prefix_guard(profile: &Profile) -> &'static str {
    match profile.acp_command.first().map(String::as_str) {
        Some("npx") => r#"[ -n "$NPM_CONFIG_PREFIX" ] && mkdir -p "$NPM_CONFIG_PREFIX/lib" 2>/dev/null; "#,
        _ => "",
    }
}

fn log_summary(summary: &network::Summary) {
    if !summary.allowed.is_empty() {
        log::info(format!("allowed during the session, for this sandbox: {}", summary.allowed.join(", ")));
    }
    if !summary.mounted.is_empty() {
        log::info(format!("mounted during the session: {}", summary.mounted.join(", ")));
    }
}

/// `sbx exec` of an interactive login shell, in `workdir` or the primary
/// workspace, with the environment the agent would get (`env` pairs).
fn shell_launch(state: &SandboxState, workdir: Option<&Path>, env: Vec<String>) -> Vec<OsString> {
    let mut cmd = args!["exec", "-it"];
    if let Some(dir) = start_dir(state, workdir) {
        cmd.extend(args!["--workdir", dir]);
    }
    cmd.push(OsString::from(&state.name));
    if !env.is_empty() {
        cmd.push(OsString::from("env"));
        cmd.extend(env.into_iter().map(OsString::from));
    }
    cmd.extend(args!["bash", "-l"]);
    cmd
}

/// What an interactive shell gets of the agent's environment, and of this terminal's.
fn shell_env(profile: &Profile, state: &SandboxState) -> Vec<String> {
    let mut env: Vec<String> = vertex_env(profile, &state.name).into_iter().collect();
    env.extend(terminal_env(|name| env::var(name).ok()));
    env
}

/// Opens a shell in the sandbox instead of the agent and waits for it to
/// exit. `keep_alive` is let go once it does.
fn attach_shell(
    sbx: &Sbx,
    profile: &Profile,
    state: &SandboxState,
    workdir: Option<&Path>,
    keep_alive: KeepAlive,
) -> Result<ExitStatus> {
    log::step(format!("Opening a shell in sandbox '{}'", state.name));
    log::info(format!(
        "the agent is not started; exit the shell to end the session, or `sand {} --resume --no-shell` to open the agent",
        profile.name
    ));
    let env = shell_env(profile, state);
    IN_SESSION.store(true, Ordering::SeqCst);
    let status = sbx.attach(shell_launch(state, workdir, env));
    IN_SESSION.store(false, Ordering::SeqCst);
    drop(keep_alive);
    let status = status?;
    log::step(format!("Session ended ({status})"));
    Ok(status)
}

fn continuation_args(
    dirs: &Dirs,
    config: &Config,
    profile: &Profile,
    state: &SandboxState,
    session: &transcript::Session,
) -> Result<Vec<String>> {
    let runtime = dirs.runtime_dir(&state.name);
    let context = transcript::stage(session, &runtime, config.sandbox_home())?;
    let finder = transcript::Finder::new(dirs, config);
    // Session-specific flags keep context out of the user's first message and
    // out of shared settings, including when two panes share this sandbox.
    let token = tempfile::Builder::new().rand_bytes(32).prefix("").tempfile_in(&runtime)?;
    let token = token.path().file_name().unwrap().to_string_lossy().to_string();
    match profile.agent.as_str() {
        "claude" => {
            use sha2::{Digest, Sha256};
            let hex: String = Sha256::digest(token).iter().map(|b| format!("{b:02x}")).collect();
            let id = format!("{}-{}-4{}-8{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..32]);
            finder.link(&state.name, &format!("claude:{id}"), session)?;
            Ok(vec!["--session-id".into(), id, "--append-system-prompt".into(), context])
        }
        "codex" => {
            let key = format!("terminal-{token}");
            finder.link(&state.name, &key, session)?;
            let settings = fs::read_to_string(runtime.join("sync/home/.codex/config.toml"))
                .ok()
                .and_then(|s| s.parse::<toml::Table>().ok());
            let original = settings
                .as_ref()
                .and_then(|s| s.get("developer_instructions"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            let text = format!("{original}\n{context}\nSand conversation reference: {key}");
            Ok(vec!["-c".into(), format!("developer_instructions={}", serde_json::to_string(&text)?)])
        }
        _ => {
            let mut words =
                profile.prompt_args.clone().context("this harness needs prompt_args to continue a conversation")?;
            words.push(context);
            Ok(words)
        }
    }
}

/// Starts the agent (its terminal UI, or its ACP server in ACP mode) in
/// `workdir` or the primary workspace and waits for it. `keep_alive` is let
/// go once the agent ends.
#[allow(clippy::too_many_arguments)]
fn attach(
    sbx: &Sbx,
    dirs: &Dirs,
    config: Option<&Config>,
    args: &RunArgs,
    profile: &Profile,
    state: &SandboxState,
    workdir: Option<&Path>,
    keep_alive: Option<KeepAlive>,
    description: &str,
    carried: Option<&transcript::Session>,
) -> Result<ExitStatus> {
    let launch = if args.acp {
        if profile.acp_command.is_empty() {
            bail!(
                "harness '{}' has no ACP command; set harness.{}.acp_command in config.toml",
                profile.name,
                profile.name
            );
        }
        let command = profile.acp_command.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ");
        log::step(format!("Starting ACP agent: {command}"));
        acp_launch(profile, state, workdir)
    } else {
        log::step(format!("Starting {} (bypass permissions)", profile.name));
        let mut cmd = args!["run", "--name", &state.name];
        if let Some(dir) = workdir {
            cmd.extend(args!["--workdir", container_path(&dir.to_string_lossy())]);
        }
        // sbx only sets the variable itself in sandboxes created after the secret.
        if let Some(pair) = vertex_env(profile, &state.name) {
            cmd.extend(args!["-e", pair]);
        }
        for pair in terminal_env(|name| env::var(name).ok()) {
            cmd.extend(args!["-e", pair]);
        }
        // The mod files its requests under this name, so that their questions are
        // asked in this session's pane (`relay`), and in Tern reports what the agent
        // does under it (`attention`).
        if let Some(agent_mod) = profile.shipped_mod() {
            cmd.extend(args!["-e", format!("{}={}", attention::SESSION_ENV, attention::session_id())]);
            if !attention::wanted() {
                cmd.extend(args!["-e", format!("{}=0", attention::REPORT_ENV)]);
            }
            // Claude Code's mod reads it from its settings' `env`.
            if agent_mod == AgentMod::OpenCode && panes::asks_in_tern() {
                cmd.extend(args!["-e", "SAND_ASK_ON_HOST=1"]);
            }
        }
        let words = match carried {
            Some(session) => {
                continuation_args(dirs, config.context("missing sandbox configuration")?, profile, state, session)?
            }
            None => args.agent_args.clone(),
        };
        let extra = if profile.codex_tools() {
            // Leading flags keep sbx's default bypass flags even with a bare prompt.
            let home = config.context("missing Codex sandbox configuration")?.sandbox_home();
            let mut flags = vec!["-c".to_owned(), network::codex_server(home)?];
            flags.extend(words);
            flags
        } else {
            agent_args(profile, &words)
        };
        if !extra.is_empty() {
            if profile.bypass_args.is_empty() && !extra[0].starts_with('-') {
                log::warn(
                    "agent arguments that start with a bare word replace sbx's default flags; sand does not know this harness's bypass flag",
                );
            }
            cmd.push(OsString::from("--"));
            cmd.extend(extra.into_iter().map(OsString::from));
        }
        cmd
    };

    // A restart onto a newer image ends the agent's UI from here.
    let end = Arc::new(AtomicBool::new(false));
    // The mod running in the agent's UI; over ACP the UI is the editor's.
    let ui_mod = profile.shipped_mod().filter(|_| !args.acp);
    let (prompts, bridged) = (profile.network_prompts, profile.bridged(args.acp));
    // Claude Code's mod asks sand's questions that are not about access in the agent's UI, outside Tern,
    // and offers sbx's network approvals there; for any other agent sand asks about those itself,
    // unless network prompts are off. The bridge also answers what the mod or the MCP server files.
    let claude_ui = ui_mod == Some(AgentMod::Claude);
    let ask_pending = prompts && !claude_ui;
    let answers = bridged || ask_pending;
    // The status line in the agent's UI shows the MCP servers, which the daemon keeps fresh.
    let statusline_mcp = if args.acp { Vec::new() } else { state.mcp.clone() };
    let link = link(dirs, state, description, answers, statusline_mcp);
    let inline = claude_ui.then(|| network::Inline::new(link.handle()));
    // The requests of this session's agent, which the daemon hands it, asked about here.
    let bridge = answers.then(|| {
        Bridge::start(sbx.clone(), dirs.clone(), state.name.clone(), link.handle(), inline.clone(), ask_pending)
    });
    // While this session is the sandbox's primary, it looks for newer images.
    let updater = {
        let watch = config.filter(|_| !args.acp).and_then(|config| updater_watch(sbx, dirs, config, profile, state));
        let (end, inline) = (Arc::clone(&end), inline.clone());
        Primary::start(&link, move || {
            watch.clone().and_then(|watch| update::start(watch, update::terminal_ui(end.clone(), inline.clone())))
        })
    };
    // Host actions as the person left them in this sandbox's last session, with
    // the toggle that turns that off again, where sand asks about them in Tern.
    if !args.acp && bridged && network::remember_auto_approve(dirs, &state.name) {
        panes::AutoToggle::show();
    }
    if !args.acp {
        attention::begin(&profile.name);
        link.on_agent_status(|report| attention::report(&report));
    }
    IN_SESSION.store(true, Ordering::SeqCst);
    let status = match acp::PathMap::new(&state.mounts).filter(|_| args.acp) {
        Some(paths) => {
            let back = paths.clone();
            sbx.attach_filtered(launch, move |line| paths.to_sandbox(line), move |line| back.to_host(line))
        }
        None => sbx.attach_until(launch, &end),
    };
    IN_SESSION.store(false, Ordering::SeqCst);
    // This session's Allow all ends with it.
    panes::AutoToggle::end();
    network::end_auto_approve();
    attention::end();
    drop(updater.finish());
    let summary = bridge.map(Bridge::finish).unwrap_or_default();
    drop(link);
    drop(keep_alive);
    let status = status?;
    log_summary(&summary);
    log::step(format!("Session ended ({status})"));
    Ok(status)
}

/// The ACP session Tern starts for a session that handed its sandbox over
/// (`open_in_tern`): that one has just set the sandbox up and keeps it running
/// until the chat ends, so the agent is started right away.
fn attach_prepared(
    args: &RunArgs,
    dirs: &Dirs,
    profile: &Profile,
    state: &SandboxState,
    setup: lock::Setup,
    description: &str,
) -> Result<i32> {
    log::step(format!("sand: {} in sandbox '{}'", profile.name, state.name));
    log::ok("the session that opened this chat has set the sandbox up; starting the agent");
    let _session = lock::attach(dirs, &state.name, description)?;
    drop(setup);
    let sbx = Sbx::prepared(false);
    let status = attach(&sbx, dirs, None, args, profile, state, None, None, description, None)?;
    Ok(status.code().unwrap_or(1))
}

/// Resolves `[HARNESS] [DIR]`, `--name` or `--scratch` to an existing sandbox
/// and the harness that was named or defaulted to.
pub fn find_sandbox(
    sbx: &Sbx,
    targets: &[String],
    name: Option<&str>,
    scratch: bool,
    dirs: &Dirs,
    config: &Config,
) -> Result<(String, String)> {
    let cwd = env::current_dir().context("determining the current directory")?;
    let (harness, specs) = split_targets(targets, config, &cwd, &dirs.home);
    let harness = harness.unwrap_or_else(|| config.default_harness().to_string());
    let name = match name {
        Some(name) => name.to_string(),
        None if scratch => state::sanitize_name(&format!("scratch-{harness}")),
        None => {
            let dir = specs.first().map(String::as_str).unwrap_or(".");
            let primary: PathBuf = Mount::parse(dir, &cwd, &dirs.home)?.path;
            state::default_name(dirs, &state::sanitize_name(&harness), &primary)?
        }
    };
    if !sbx.exists(&name)? {
        bail!("there is no sandbox named '{name}' (see `sbx ls`)");
    }
    Ok((name, harness))
}

/// Adds `mount` to a sandbox while its session runs, as `sand mount` does but
/// without a word on the terminal, which the agent owns. Answers whether
/// anything changed.
pub fn mount_in_session(sbx: &Sbx, dirs: &Dirs, name: &str, mount: &Mount) -> Result<bool> {
    let Some(mut state) = state::load(dirs, name)? else {
        bail!("'{name}' was not created by sand, so its mounts are unknown");
    };
    let requested = MountSet { primary: None, extras: vec![mount.clone()] };
    let plan = mounts::plan(&state.mounts, &requested, Strategy::Merge);
    if plan.is_noop() {
        // A note here is a change that cannot be made in place, such as the primary workspace's mode.
        if let Some(note) = plan.notes.first() {
            bail!("{note}");
        }
        return Ok(false);
    }
    for old in &plan.umount {
        sbx.run_quiet(args!["umount", name, old.umount_spec()])?;
    }
    for new in &plan.mount {
        sbx.run_quiet(args!["mount", name, new.mount_spec()])?;
    }
    // Another session of the sandbox may have recorded a change meanwhile.
    record(dirs, &mut state, |s| {
        for old in &plan.umount {
            s.mounts.extras.retain(|m| m.path != old.path);
        }
        for new in &plan.mount {
            s.mounts.extras.retain(|m| m.path != new.path);
            s.mounts.extras.push(new.clone());
        }
    })?;
    Ok(true)
}

/// `sand mount` / `sand umount`: changes the extra mounts of an existing
/// sandbox in place. It takes no session lock, so it also works while an agent
/// runs in the sandbox, which sees the change right away.
pub fn change_mounts(args: MountArgs, add: bool, dirs: &Dirs, config: &Config) -> Result<i32> {
    let cwd = env::current_dir().context("determining the current directory")?;
    let (harness, specs) = split_targets(&args.targets, config, &cwd, &dirs.home);
    let verb = if add { "mount" } else { "unmount" };
    if specs.is_empty() {
        bail!("name at least one directory to {verb}");
    }
    let sbx = Sbx::connect(true)?;
    let harness: Vec<String> = harness.into_iter().collect();
    let (name, _) = find_sandbox(&sbx, &harness, args.name.as_deref(), args.scratch, dirs, config)?;
    let Some(mut state) = state::load(dirs, &name)? else {
        bail!("'{name}' was not created by sand, so its mounts are unknown; use `sbx {verb}` on it directly");
    };

    let plan = if add {
        let list = MountSet::from_list(specs.iter().map(|s| Mount::parse(s, &cwd, &dirs.home)).collect::<Result<_>>()?);
        let requested = MountSet { primary: None, extras: list.all().cloned().collect() };
        warn_exposing(dirs, requested.all());
        mounts::plan(&state.mounts, &requested, Strategy::Merge)
    } else {
        let paths: Vec<PathBuf> = specs.iter().map(|s| Mount::resolve_path(s, &cwd, &dirs.home)).collect();
        mounts::plan_umount(&state.mounts, &paths)?
    };
    if plan.is_noop() {
        for note in &plan.notes {
            log::warn(note);
        }
        log::ok(format!("nothing to {verb} in sandbox '{name}'"));
        return Ok(0);
    }

    // The host directories behind saved mounts must exist before sbx starts the sandbox.
    for mount in &state.internal_mounts {
        let _ = fs::create_dir_all(&mount.host);
    }
    let keep_alive = sbx.keep_alive(&name)?;
    sbx.wait_ready(&name, READY_TIMEOUT)?;
    apply_plan(&sbx, dirs, &mut state, plan)?;
    drop(keep_alive);
    show_set(&format!("mounts of '{name}'"), &state.mounts);
    match lock::sessions(dirs, &name).as_slice() {
        [] => {}
        [one] => log::info(format!("the running session ({one}) sees the change right away")),
        many => log::info(format!("the {} running sessions see the change right away", many.len())),
    }
    Ok(0)
}

/// A switch to a newer nightly image recreates the sandbox, which waits until
/// no other session uses it.
fn alone_for_switch(dirs: &Dirs, name: &str) -> bool {
    let attached = lock::sessions(dirs, name);
    if !attached.is_empty() {
        log::warn(format!(
            "{} other session(s) use this sandbox; it switches to the new nightly image once they end",
            attached.len()
        ));
    }
    attached.is_empty()
}

/// Opens this session's worktree of the primary workspace (`--worktree`).
fn open_worktree(dirs: &Dirs, state: &SandboxState, requested: Option<&str>) -> Result<Worktree> {
    let Some(primary) = &state.mounts.primary else { bail!("--worktree needs a project directory") };
    let repo = worktree::repo_of(&primary.path)?;
    let wt = worktree::open(dirs, &state.name, &repo, requested)?;
    log::ok(format!("worktree {} on branch {}", wt.path.display(), wt.branch));
    Ok(wt)
}

/// Ends the session's use of its worktree, saying what became of it.
fn close_worktree(wt: Worktree, harness: &str) {
    let (name, path, branch) = (wt.name.clone(), wt.path.clone(), wt.branch.clone());
    match wt.close() {
        Ok(worktree::Closed::Removed) => log::info(format!("worktree {name} held nothing and was removed")),
        Ok(worktree::Closed::Kept(work)) => log::info(format!(
            "worktree kept: {} (branch {branch}, {}); `sand {harness} --worktree={name}` carries on in it, \
             `sand worktree rm {name}` removes it",
            path.display(),
            work.describe()
        )),
        Err(err) => log::warn(format!("could not tidy worktree {}: {err:#}", path.display())),
    }
}

/// `sand worktree ls` / `sand worktree rm`.
pub fn worktrees(action: WorktreeCommand, dirs: &Dirs, config: &Config) -> Result<i32> {
    let target = match &action {
        WorktreeCommand::Ls(target) | WorktreeCommand::Rm { sandbox: target, .. } => target,
    };
    let sbx = Sbx::connect(true)?;
    let (name, _) = find_sandbox(&sbx, &target.targets, target.name.as_deref(), false, dirs, config)?;
    let Some(primary) = state::load(dirs, &name)?.and_then(|s| s.mounts.primary) else {
        bail!("sandbox '{name}' has no project directory, so no worktrees");
    };
    match action {
        WorktreeCommand::Ls(_) => {
            let entries = worktree::list(dirs, &name, &primary.path)?;
            if entries.is_empty() {
                log::info(format!("sandbox '{name}' has no worktrees"));
            }
            for e in entries {
                let branch = e.branch.as_deref().unwrap_or("(detached)");
                let used = if e.in_use { ", in use" } else { "" };
                println!("{}  {branch}  {}{used}  {}", e.name, e.work.describe(), e.path.display());
            }
        }
        WorktreeCommand::Rm { worktree: wanted, force, .. } => {
            let removed = worktree::remove(dirs, &name, &primary.path, &wanted, force)?;
            if !removed.work.is_empty() {
                log::warn(format!("lost: {}", removed.work.describe()));
            }
            log::ok(format!("removed worktree {}", removed.name));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_binds_the_agent_sandbox_and_workspace_to_the_host_record() {
        let saved: SandboxState = serde_json::from_value(serde_json::json!({
            "name":"project-one", "harness":"codex","agent":"codex","kind":"project",
            "mounts":{"primary":{"path":"/project one","mode":"ro"},"extras":[]}
        }))
        .unwrap();
        let mut found = transcript::Session {
            kind: transcript::Kind::Codex,
            id: "0199abcd".into(),
            branch: None,
            cwd: Some("/project one".into()),
            sandbox: Some("project-one".into()),
            model: None,
            effort: None,
            title: None,
            updated: 0,
            path: PathBuf::new(),
            origin: None,
            answered: true,
            earlier: vec![],
        };
        let args = reopen_args(&found, &saved).unwrap();
        assert_eq!(args.targets, ["codex", "/project one:ro"]);
        assert!(args.native && args.resume);
        assert_eq!(args.name.as_deref(), Some("project-one"));
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { data: tmp.path().into(), home: tmp.path().into(), config_file: tmp.path().join("c.toml") };
        state::save(&dirs, &saved).unwrap();
        let mut stale = found.clone();
        stale.sandbox = Some("deleted".into());
        let mut handoff = found.clone();
        handoff.origin = Some("terminal-handoff".into());
        assert!(reopen_args(&handoff, &saved).unwrap_err().to_string().contains("--from"));
        let sessions = [stale, handoff, found.clone()];
        let (last, _) = latest_reopen(&sessions, "/project one", &dirs, None).unwrap();
        assert_eq!(last, &found);
        assert!(latest_reopen(&sessions, "/project one", &dirs, Some(&[])).is_none());
        assert!(latest_reopen(&sessions, "/elsewhere", &dirs, None).is_none());
        found.cwd = Some("/another".into());
        assert!(reopen_args(&found, &saved).is_err());
        found.cwd = Some("/project one".into());
        found.kind = transcript::Kind::Claude;
        assert!(reopen_args(&found, &saved).is_err());
        found.kind = transcript::Kind::Codex;
        found.sandbox = None;
        assert!(reopen_args(&found, &saved).is_err());
    }

    #[test]
    fn the_farewell_names_the_sandbox_the_chat_ended_in() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { data: tmp.path().into(), home: tmp.path().into(), config_file: tmp.path().join("c.toml") };
        let place = |sandbox: &str| native::Place {
            harness: "codex".into(),
            sandbox: sandbox.into(),
            session: None,
            workspace: None,
        };
        let here = Some(Path::new("/dev/app"));
        assert!(is_default(&dirs, &place("codex-app"), here));
        assert!(!is_default(&dirs, &place("feature-x"), here) && !is_default(&dirs, &place("codex-app"), None));
        assert_eq!(
            kept("codex-app", "codex", false),
            "sandbox 'codex-app' is kept; `sand codex --resume` attaches to it again"
        );
        assert!(kept("feature-x", "codex", true).contains("`sand codex --resume --name feature-x`"));
    }

    #[test]
    fn first_word_is_a_harness_unless_it_is_a_path() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        fs::create_dir(cwd.join("src")).unwrap();
        fs::create_dir(cwd.join("codex")).unwrap();
        let config = Config::default();
        let split = |words: &[&str]| {
            let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            split_targets(&words, &config, cwd, cwd)
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(split(&[]), (None, vec![]));
        assert_eq!(split(&["codex"]), (Some("codex".into()), vec![]));
        assert_eq!(split(&["codex", ".", "../x:ro"]), (Some("codex".into()), s(&[".", "../x:ro"])));
        assert_eq!(split(&["."]), (None, s(&["."])));
        assert_eq!(split(&["src", "other"]), (None, s(&["src", "other"])));
        assert_eq!(split(&["src:ro"]), (None, s(&["src:ro"])));
        assert_eq!(split(&["./codex"]), (None, s(&["./codex"])));
        assert_eq!(split(&["my-kit", "."]), (Some("my-kit".into()), s(&["."])));
        assert_eq!(split(&["../missing"]), (None, s(&["../missing"])));
    }

    #[test]
    fn recreate_offers_only_what_the_command_line_leaves_out() {
        let mount = |path: &str, mode| Mount { path: path.into(), mode };
        let req = Request {
            profile: Profile::resolve("codex", &Config::default()).unwrap(),
            name: "codex-proj".into(),
            kind: Kind::Project,
            mounts: MountSet { primary: Some(mount("/p", Mode::Rw)), extras: vec![mount("/lib", Mode::Rw)] },
            explicit_mounts: true,
            mcp: vec!["gitlab".into()],
            template: None,
        };
        let mut state = SandboxState {
            name: "codex-proj".into(),
            harness: "codex".into(),
            agent: "codex".into(),
            kind: Kind::Project,
            mounts: MountSet {
                primary: Some(mount("/p", Mode::Rw)),
                extras: vec![mount("/lib", Mode::Ro), mount("/docs", Mode::Ro)],
            },
            mcp: vec!["gitlab".into(), "atlassian".into()],
            template: None,
            image_digest: None,
            declined_digest: None,
            internal_mounts: vec![],
            vertex_secret: None,
            created_at: 0,
            host_actions: None,
        };
        assert_eq!(
            keepable(&req, Some(&state), true),
            [Keep::History, Keep::Mounts(vec![mount("/docs", Mode::Ro)]), Keep::Mcp(vec!["atlassian".into()])]
        );
        assert_eq!(Keep::Mounts(vec![mount("/docs", Mode::Ro)]).label(), "mounts: /docs (ro)");
        // A sandbox sand did not create has only its history to keep.
        assert_eq!(keepable(&req, None, true), [Keep::History]);
        state.mounts.extras.truncate(1);
        state.mcp.truncate(1);
        assert!(keepable(&req, Some(&state), false).is_empty());
    }

    #[test]
    fn history_counts_when_it_holds_a_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        assert!(!has_files(dir.path()));
        fs::write(dir.path().join("a/b/s.jsonl"), "").unwrap();
        assert!(has_files(dir.path()));
        assert!(!has_files(&dir.path().join("missing")));
    }

    #[test]
    fn sandbox_names_are_validated() {
        for good in ["ab", "my-project", "a.b", "Proj2"] {
            validate_name(good).unwrap();
        }
        for bad in ["a", "-ab", "a b", "a/b", "default", ""] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_host_terminal_is_made_known_to_the_agent() {
        let host = |name: &str| match name {
            "TERM_PROGRAM" => Some("ghostty".to_string()),
            "KITTY_WINDOW_ID" => Some(String::new()),
            "HOME" => Some("/Users/me".to_string()),
            _ => None,
        };
        assert_eq!(terminal_env(host), vec!["TERM_PROGRAM=ghostty"]);
        let over_ssh = |name: &str| (name == "TERM").then(|| "xterm-ghostty".to_string());
        assert_eq!(terminal_env(over_ssh), vec!["TERM_PROGRAM=ghostty"]);
        let kitty = |name: &str| (name == "TERM").then(|| "xterm-kitty".to_string());
        assert_eq!(terminal_env(kitty), vec!["TERM_PROGRAM=kitty"]);
        let plain = |name: &str| (name == "TERM").then(|| "xterm-256color".to_string());
        assert!(terminal_env(plain).is_empty());
    }

    #[test]
    fn bypass_flags_survive_bare_word_arguments() {
        let claude = Profile::resolve("claude", &Config::default()).unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(agent_args(&claude, &[]).is_empty());
        assert_eq!(agent_args(&claude, &s(&["--continue"])), s(&["--continue"]));
        assert_eq!(
            agent_args(&claude, &s(&["fix the build"])),
            s(&["--dangerously-skip-permissions", "fix the build"])
        );
    }

    #[test]
    fn an_acp_agent_names_its_session_for_the_mods_host_tools() {
        let claude = Profile::resolve("claude", &Config::default()).unwrap();
        assert!(claude.shipped_mod().is_some(), "claude ships its mod");
        let env = acp_env(&claude, "claude-proj");
        let session = format!("{}={}", attention::SESSION_ENV, attention::session_id());
        assert!(env.contains(&session), "{env:?}");
        assert!(env.contains(&format!("{}=0", attention::REPORT_ENV)), "{env:?}");
    }
}
