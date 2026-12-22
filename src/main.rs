//! sand — a wrapper around Docker Sandboxes (`sbx`) for day-to-day agent work.

mod accounts;
mod acp;
mod activity;
mod attention;
mod cli;
mod config;
mod daemon;
mod editor;
mod harness;
mod image;
mod lock;
mod log;
mod mcp;
mod mounts;
mod native;
mod network;
mod panes;
mod paths;
mod policy;
mod registry;
mod runtime;
mod sbx;
mod session;
mod signin;
mod state;
mod status;
mod sync;
mod template;
mod tern;
mod transcript;
mod update;
mod usage;
mod vertex;
mod worktree;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::atomic::Ordering;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command, TemplateCommand};
use config::Config;
use paths::Dirs;
use sbx::Sbx;

fn dispatch(cli: Cli, native_default: &mut bool) -> Result<i32> {
    if let Some(Command::Demo { startup }) = cli.command {
        return native::demo::run(startup);
    }
    let dirs = Dirs::discover()?;
    // The daemon reads no config: a broken one must not keep sessions from it.
    if let Some(Command::Daemon { action }) = cli.command {
        return daemon::command(action, &dirs);
    }
    // Before the config is loaded, so that a broken one can still be fixed.
    if cli.command.is_none() && cli.run.open_config {
        config::open_in_editor(&dirs)?;
        return Ok(0);
    }
    let config = Config::load(&dirs)?;
    *native_default = config.tern_native.unwrap_or(true);
    match cli.command {
        None | Some(Command::Open { .. }) => {
            let code = if let Some(Command::Open { id, .. }) = cli.command {
                session::open(id.as_deref(), &dirs, &config)?
            } else {
                session::run(cli.run, &dirs, &config)?
            };
            // The person chose to restart on a newer nightly image the session downloaded.
            match update::restart_requested() {
                Some(digest) => update::restart(&digest, native::moved_to()),
                None => Ok(code),
            }
        }
        Some(Command::Status(args)) => status::status(args, &dirs, &config),
        Some(Command::Sessions(args)) => transcript::list(args, &dirs, &config),
        Some(Command::Allow(args)) => policy::allow(args, &dirs, &config),
        Some(Command::Mount(args)) => session::change_mounts(args, true, &dirs, &config),
        Some(Command::Umount(args)) => session::change_mounts(args, false, &dirs, &config),
        Some(Command::Worktree { action }) => session::worktrees(action, &dirs, &config),
        Some(Command::Daemon { .. } | Command::Demo { .. }) => unreachable!("handled above"),
        Some(Command::Template { action }) => {
            // `template ls` reads sand's own records and needs no sbx.
            let sbx = || Sbx::connect(true);
            match action {
                TemplateCommand::Build { name } => template::build(&sbx()?, &dirs, &config, &name)?,
                TemplateCommand::Save { sandbox, name } => template::save(&sbx()?, &dirs, &config, &sandbox, &name)?,
                TemplateCommand::Ls => template::list(&dirs, &config)?,
                TemplateCommand::Rm { name } => template::remove(&sbx()?, &dirs, &name)?,
            }
            Ok(0)
        }
    }
}

fn interactive_tern(forced: bool) -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && (forced || std::env::var("TERM_PROGRAM").is_ok_and(|s| s == "tern"))
}

// Clap normally exits before dispatch. Keep its help, version, noninteractive
// diagnostics and exit codes, but allow a Tern user to dismiss a usage error.
fn usage_error(err: clap::Error) -> ExitCode {
    let has = |flag: &str| std::env::args_os().skip(1).take_while(|a| a != "--").any(|a| a == flag);
    let forced = has("--native");
    if err.use_stderr()
        && interactive_tern(forced)
        && !["--no-native", "--acp", "--json", "--no-attach", "--shell"].iter().any(|flag| has(flag))
    {
        let configured = Dirs::discover()
            .and_then(|dirs| Config::load(&dirs))
            .ok()
            .and_then(|config| config.tern_native)
            .unwrap_or(true);
        if native::enabled(forced.then_some(true), configured)
            && native::early_error(err.to_string().trim_start_matches("error: ").trim()).unwrap_or(false)
        {
            return ExitCode::from(err.exit_code() as u8);
        }
    }
    err.exit()
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => return usage_error(err),
    };
    log::set_verbose(cli.verbose);
    // While the agent owns the terminal, Ctrl-C is the agent's to handle and
    // sand has to outlive it to release the sandbox cleanly.
    let _ = ctrlc::set_handler(|| {
        if !session::IN_SESSION.load(Ordering::SeqCst) {
            eprintln!();
            log::error("interrupted");
            session::dispose();
            std::process::exit(130);
        }
    });
    // A standalone dialog is only appropriate on an interactive Tern
    // terminal. Never exchange TSP frames on ACP or machine-readable stdout.
    let standalone = !cli.run.acp
        && !cli.run.no_attach
        && !cli.run.shell
        && cli.run.agent_args.is_empty()
        && !matches!(&cli.command, Some(Command::Daemon { .. } | Command::Demo { .. }))
        && !matches!(&cli.command, Some(Command::Status(args)) if args.json)
        && interactive_tern(cli.run.native);
    let forced = cli.run.forced_native();
    let mut native_default = true;
    match dispatch(cli, &mut native_default) {
        Ok(code) => {
            native::shutdown(None);
            ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
        }
        Err(err) => {
            let text = format!("{err:#}");
            let early = !native::active() && standalone && native::enabled(forced, native_default);
            if !native::shutdown(Some(&text)) && !(early && native::early_error(&text).unwrap_or(false)) {
                log::error(text);
            }
            ExitCode::FAILURE
        }
    }
}
