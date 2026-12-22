//! Command-line interface.

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::editor::AcpClient;

const EXAMPLES: &str = "\
Examples:
  sand codex                                 Codex in the current directory
  sand codex . ../lib:ro ../docs:rw          extra mounts, read-only or read-write
  sand claude --mcp atlassian,gitlab         with MCP servers from `sbx mcp ls`
  sand claude --resume                       attach to the existing sandbox as it is
  sand claude --resume . ../lib:ro           attach, adding ../lib to the sandbox
  sand mount ../lib:ro                       add ../lib to this directory's sandbox, even mid-session
  sand umount ../lib                         remove it again
  sand claude --recreate                     rebuild the sandbox, asking what to keep
  sand claude --force-recreate               rebuild it from the command line alone
  sand codex --no-attach                     set the sandbox up without opening the agent
  sand claude --shell                        set the sandbox up and open a shell in it
  sand claude --from codex                   continue this directory's last Codex session in Claude Code
  sand sessions                              sessions of this directory that --from can continue
  sand open 0199a3f2                         reopen a conversation in its sandbox in Tern
  sand claude --worktree                     another session, in its own git worktree
  sand claude --worktree=fix-login           …on branch fix-login, or carrying on in its worktree
  sand worktree ls                           worktrees of this directory's sandbox
  sand codex --scratch                       shared scratch space, no project
  sand --acp                                 ACP agent on stdio (for editors)
  sand codex --install-acp zed               register `sand codex --acp` in Zed
  sand claude --install-acp tern             register `sand claude --acp` in Tern
  sand --open-config                         edit sand's config file
  sand daemon status                         the host daemon and the sessions attached to it
  sand daemon restart                        switch the daemon to this sand, e.g. after an upgrade
  sand claude -- --continue                  pass arguments to the agent";

#[derive(Debug, Parser)]
#[command(
    name = "sand",
    version = env!("SAND_VERSION"),
    about = "Run AI coding agents in Docker Sandboxes with one command",
    after_help = EXAMPLES,
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub run: RunArgs,

    /// Echo every sbx command sand runs and show its output
    #[arg(short, long, global = true)]
    pub verbose: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Preview native notifications in Tern without an agent (number keys switch scenes, Esc exits)
    Demo {
        /// Show simulated startup questions and errors (1–7 switch scenes)
        #[arg(long)]
        startup: bool,
    },
    /// Build, snapshot and list custom templates
    Template {
        #[command(subcommand)]
        action: TemplateCommand,
    },
    /// Show a sandbox: what sand recorded about it, whether it is running, and agent API and MCP server status
    #[command(alias = "describe")]
    Status(StatusArgs),
    /// List the sessions of a directory, of any harness, that `--from` can continue
    Sessions(SessionsArgs),
    /// Reopen a saved conversation in its original sandbox in Tern
    Open {
        /// ID or HARNESS:ID from sand sessions (a unique prefix works)
        #[arg(required_unless_present = "last")]
        id: Option<String>,
        /// The latest sandbox conversation in the current project
        #[arg(long, conflicts_with = "id")]
        last: bool,
    },
    /// Allow a sandbox network access to hosts its policy blocked
    Allow(AllowArgs),
    /// Mount directories into an existing sandbox, also while a session runs
    Mount(MountArgs),
    /// Unmount directories from an existing sandbox, also while a session runs
    Umount(MountArgs),
    /// List or remove the git worktrees sessions started with --worktree
    Worktree {
        #[command(subcommand)]
        action: WorktreeCommand,
    },
    /// Look at, start, stop or restart sandd, the host daemon sessions share
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Whether sandd runs, its version, and the sessions attached to it
    Status {
        /// Print it as JSON
        #[arg(long)]
        json: bool,
    },
    /// Start sandd if it does not run (sessions start it themselves when they need it)
    Start,
    /// Stop sandd; attached sessions start it again when they next need it
    Stop,
    /// Stop sandd and start this sand's, e.g. after an upgrade; sessions carry on
    Restart,
    /// Run sandd in this process (what sessions start, detached)
    #[command(hide = true)]
    Run {
        /// Wait for the daemon running now to end first (an upgrade hands over)
        #[arg(long)]
        takeover: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorktreeCommand {
    /// List the sandbox's worktrees and what each holds
    #[command(alias = "list")]
    Ls(WorktreeArgs),
    /// Remove a worktree, with the branch made for it
    Rm {
        /// Worktree (its name or branch, from `sand worktree ls`)
        worktree: String,

        /// Remove it even if it holds changes or commits no other branch has, losing them
        #[arg(long)]
        force: bool,

        #[command(flatten)]
        sandbox: WorktreeArgs,
    },
}

#[derive(Debug, Args)]
pub struct WorktreeArgs {
    /// Harness and project directory identifying the sandbox (default: current directory)
    #[arg(value_name = "HARNESS] [DIR")]
    pub targets: Vec<String>,

    /// Sandbox name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum TemplateCommand {
    /// Build a Dockerfile template from config.toml and load it into the sandbox runtime
    Build { name: String },
    /// Snapshot an existing sandbox as a reusable template
    Save { sandbox: String, name: String },
    /// List templates
    #[command(alias = "list")]
    Ls,
    /// Remove a built or saved template
    Rm { name: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ConflictChoice {
    /// Make the sandbox match the command line exactly (recreates it if needed)
    Replace,
    /// Keep the sandbox's current mounts and MCP servers and add the new ones
    Merge,
    /// Stop without changing anything
    Abort,
}

#[derive(Debug, Default, Args)]
pub struct RunArgs {
    /// Harness (claude, codex, opencode, …) followed by directories to mount.
    /// Append :ro or :rw to a directory (default :rw). The first directory is
    /// the primary workspace; with none given the current directory is used.
    #[arg(value_name = "HARNESS] [MOUNT")]
    pub targets: Vec<String>,

    /// Arguments passed to the agent
    #[arg(last = true, value_name = "AGENT_ARGS")]
    pub agent_args: Vec<String>,

    /// MCP servers to expose, comma-separated (names from `sbx mcp ls`)
    #[arg(long, value_name = "SERVERS", value_delimiter = ',')]
    pub mcp: Vec<String>,

    /// Attach to the existing sandbox, adding any mounts and MCP servers given; fail if there is none
    #[arg(long, conflicts_with_all = ["recreate", "force_recreate", "dedicated_scratch"])]
    pub resume: bool,

    /// Recreate the sandbox, asking whether to keep its history, mounts and MCP servers
    #[arg(long, conflicts_with = "force_recreate")]
    pub recreate: bool,

    /// Recreate the sandbox without asking: history, mounts and MCP servers not on the command line are dropped
    #[arg(long)]
    pub force_recreate: bool,

    /// Use the shared, persistent scratch workspace instead of a project
    #[arg(long, conflicts_with = "dedicated_scratch")]
    pub scratch: bool,

    /// Use a throwaway sandbox with its own scratch space, removed on exit
    #[arg(long)]
    pub dedicated_scratch: bool,

    /// Speak ACP on stdio instead of opening the agent's terminal UI
    #[arg(long)]
    pub acp: bool,

    /// Draw the session natively in Tern, whatever `tern_native` and SAND_TERN_NATIVE say
    #[arg(long, conflicts_with_all = ["no_native", "acp", "no_attach", "agent_args"])]
    pub native: bool,

    /// Open the agent's terminal UI, even in Tern with `tern_native` on
    #[arg(long)]
    pub no_native: bool,

    /// Create or update the sandbox and start it, but do not open the agent
    #[arg(long, conflicts_with_all = ["acp", "dedicated_scratch", "agent_args"])]
    pub no_attach: bool,

    /// Continue a session of another harness (or another sandbox): HARNESS for the workspace's latest,
    /// HARNESS:ID or ID (the start of an id is enough; see `sand sessions`)
    #[arg(long, value_name = "SESSION", conflicts_with_all = ["acp", "no_attach", "shell", "agent_args"])]
    pub from: Option<String>,

    /// Open a login shell in the sandbox instead of the agent, whatever `attach` says
    #[arg(long, conflicts_with_all = ["no_shell", "acp", "native", "no_attach", "agent_args"])]
    pub shell: bool,

    /// Open the agent, even with `attach = "shell"` in the config
    #[arg(long)]
    pub no_shell: bool,

    /// Sandbox name (default: <harness>-<directory>)
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Run in a git worktree of its own, so that sessions sharing the sandbox do not edit each other's
    /// files: a new one on a new branch, or with NAME the one for that branch, made if missing
    #[arg(
        long,
        value_name = "NAME",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        conflicts_with_all = ["scratch", "dedicated_scratch", "no_attach", "acp"]
    )]
    pub worktree: Option<String>,

    /// Register sand as an ACP agent in an editor or terminal, then exit
    #[arg(long, value_enum, value_name = "CLIENT")]
    pub install_acp: Option<AcpClient>,

    /// Open the config file in $VISUAL or $EDITOR (created if missing), then exit
    #[arg(long)]
    pub open_config: bool,

    /// Template to create the sandbox from (name from config.toml or `sand template ls`, or an image)
    #[arg(long, value_name = "TEMPLATE")]
    pub template: Option<String>,

    /// Answer for "the sandbox exists with a different setup" instead of asking
    #[arg(long, value_enum, value_name = "CHOICE")]
    pub on_conflict: Option<ConflictChoice>,
}

impl RunArgs {
    /// `--native` or `--no-native`: wins over the environment and the config.
    /// `--worktree` with the name given, if one was.
    pub fn worktree(&self) -> Option<Option<&str>> {
        self.worktree.as_deref().map(|name| Some(name).filter(|n| !n.is_empty()))
    }

    pub fn forced_native(&self) -> Option<bool> {
        if self.native {
            Some(true)
        } else if self.no_native {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    /// Harness whose sessions to list (claude, codex; default: both) and directory (default: the current one)
    #[arg(value_name = "HARNESS] [DIR")]
    pub targets: Vec<String>,

    /// List the sessions of every directory
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Harness and project directory identifying the sandbox (default: current directory)
    #[arg(value_name = "HARNESS] [DIR")]
    pub targets: Vec<String>,

    /// Sandbox name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Look at the shared scratch sandbox
    #[arg(long)]
    pub scratch: bool,

    /// Print the status as JSON on stdout
    #[arg(long)]
    pub json: bool,

    /// Skip the live checks (agent API from inside the sandbox, MCP gateway); report only what is recorded
    #[arg(long)]
    pub no_probe: bool,
}

#[derive(Debug, Args)]
pub struct MountArgs {
    /// Harness followed by the directories to mount or unmount (:ro or :rw, default :rw).
    /// The sandbox is the current directory's, unless --name or --scratch picks another.
    #[arg(value_name = "HARNESS] [DIR", required = true)]
    pub targets: Vec<String>,

    /// Sandbox name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Use the shared scratch sandbox
    #[arg(long)]
    pub scratch: bool,
}

#[derive(Debug, Args)]
pub struct AllowArgs {
    /// Harness and project directory identifying the sandbox (default: current directory)
    #[arg(value_name = "HARNESS] [DIR")]
    pub targets: Vec<String>,

    /// Hosts to allow without asking, comma-separated (example.com, example.com:443, *.example.com)
    #[arg(long, value_name = "HOSTS", value_delimiter = ',')]
    pub host: Vec<String>,

    /// Only print the blocked hosts
    #[arg(long, conflicts_with_all = ["host", "global"])]
    pub list: bool,

    /// Allow the hosts for every sandbox instead of only this one
    #[arg(long)]
    pub global: bool,

    /// Sandbox name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Look at the shared scratch sandbox
    #[arg(long)]
    pub scratch: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn run(args: &[&str]) -> RunArgs {
        let cli = Cli::try_parse_from(std::iter::once("sand").chain(args.iter().copied())).unwrap();
        assert!(cli.command.is_none());
        cli.run
    }

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn verbose_is_accepted_everywhere() {
        let parse = |args: &[&str]| Cli::try_parse_from(args.iter().copied()).unwrap().verbose;
        assert!(parse(&["sand", "-v", "codex"]) && parse(&["sand", "codex", "--verbose"]));
        assert!(parse(&["sand", "status", "-v"]) && parse(&["sand", "template", "ls", "--verbose"]));
        assert!(!parse(&["sand", "codex"]) && !parse(&["sand", "codex", "--", "-v"]));
    }

    #[test]
    fn harness_mounts_and_flags() {
        let a = run(&["codex", ".", "../other:ro", "--mcp", "atlassian,gitlab", "--name", "x"]);
        assert_eq!(a.targets, ["codex", ".", "../other:ro"]);
        assert_eq!(a.mcp, ["atlassian", "gitlab"]);
        assert_eq!(a.name.as_deref(), Some("x"));
        assert!(run(&["--acp"]).acp && run(&["--acp"]).targets.is_empty());
        assert_eq!(run(&["codex", "--install-acp", "zed"]).install_acp, Some(AcpClient::Zed));
        assert_eq!(run(&["--install-acp", "jetbrains"]).install_acp, Some(AcpClient::Jetbrains));
        assert_eq!(run(&["claude", "--install-acp", "tern"]).install_acp, Some(AcpClient::Tern));
        assert!(run(&["--open-config"]).open_config && !run(&["codex"]).open_config);
        assert!(run(&["codex", "--native"]).native && run(&["codex", "--no-native"]).no_native);
        assert!(run(&["codex", "--shell"]).shell && run(&["codex", "--no-shell"]).no_shell);
        assert_eq!(run(&["codex"]).worktree(), None);
        assert_eq!(run(&["codex", "--worktree"]).worktree(), Some(None));
        assert_eq!(run(&["codex", "--worktree=fix/x"]).worktree(), Some(Some("fix/x")));
        // Without `=` the next word stays a mount.
        let a = run(&["codex", "--worktree", "."]);
        assert_eq!(a.worktree(), Some(None));
        assert_eq!(a.targets, ["codex", "."]);
    }

    #[test]
    fn agent_args_follow_a_double_dash() {
        let a = run(&["claude", ".", "--", "--continue", "fix it"]);
        assert_eq!(a.targets, ["claude", "."]);
        assert_eq!(a.agent_args, ["--continue", "fix it"]);
        assert!(Cli::try_parse_from(["sand", "open"]).is_err());
        assert!(Cli::try_parse_from(["sand", "open", "--last", "abc"]).is_err());
        assert!(Cli::try_parse_from(["sand", "open", "--last"]).is_ok());
        assert!(Cli::try_parse_from(["sand", "open", "claude:abc"]).is_ok());
        let a = run(&["claude", "--from", "codex:0199ab", "--native"]);
        assert_eq!(a.from.as_deref(), Some("codex:0199ab"));
        let cli = Cli::try_parse_from(["sand", "sessions", "codex", "--all"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Sessions(ref s)) if s.targets == ["codex"] && s.all));
    }

    #[test]
    fn incompatible_flags_are_rejected() {
        let bad: &[&[&str]] = &[
            &["codex", "--resume", "--recreate"],
            &["codex", "--scratch", "--dedicated-scratch"],
            &["codex", "--no-preserve-history"],
            &["codex", "--recreate", "--force-recreate"],
            &["codex", "--resume", "--force-recreate"],
            &["codex", "--install-acp", "vim"],
            &["codex", "--install-editor", "zed"],
            &["codex", "--resume", "--dedicated-scratch"],
            &["codex", "--no-attach", "--acp"],
            &["codex", "--no-attach", "--dedicated-scratch"],
            &["codex", "--no-attach", "--", "--continue"],
            &["codex", "--native", "--no-native"],
            &["codex", "--native", "--acp"],
            &["codex", "--native", "--", "--continue"],
            &["codex", "--shell", "--no-shell"],
            &["codex", "--shell", "--acp"],
            &["codex", "--shell", "--native"],
            &["codex", "--shell", "--no-attach"],
            &["codex", "--shell", "--", "--continue"],
            &["codex", "--worktree", "--scratch"],
            &["codex", "--worktree", "--dedicated-scratch"],
            &["codex", "--worktree", "--no-attach"],
            &["codex", "--worktree", "--acp"],
            &["claude", "--from", "codex", "--acp"],
            &["claude", "--from", "codex", "--shell"],
            &["claude", "--from", "codex", "--no-attach"],
            &["claude", "--from", "codex", "--", "fix it"],
        ];
        for args in bad {
            assert!(Cli::try_parse_from(std::iter::once("sand").chain(args.iter().copied())).is_err(), "{args:?}");
        }
        assert!(run(&["codex", "--force-recreate"]).force_recreate);
    }

    #[test]
    fn subcommands_parse() {
        let cli = Cli::try_parse_from(["sand", "template", "build", "rust"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Template { action: TemplateCommand::Build { ref name } }) if name == "rust")
        );
        let cli = Cli::try_parse_from(["sand", "status", "codex", "--name", "x"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Status(ref s)) if s.targets == ["codex"] && s.name.as_deref() == Some("x"))
        );
        let cli = Cli::try_parse_from(["sand", "describe", "claude", "--json", "--no-probe"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Status(ref s)) if s.targets == ["claude"] && s.json && s.no_probe));
        let cli = Cli::try_parse_from(["sand", "allow", "codex", "--host", "a.com,b.com:443", "--global"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Allow(ref a)) if a.targets == ["codex"] && a.host == ["a.com", "b.com:443"] && a.global)
        );
        assert!(Cli::try_parse_from(["sand", "allow", "--list", "--host", "a.com"]).is_err());
        let cli = Cli::try_parse_from(["sand", "mount", "claude", "../lib:ro", "--name", "x"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Mount(ref m)) if m.targets == ["claude", "../lib:ro"] && m.name.as_deref() == Some("x"))
        );
        assert!(matches!(Cli::try_parse_from(["sand", "umount", "../lib"]).unwrap().command, Some(Command::Umount(_))));
        assert!(Cli::try_parse_from(["sand", "mount"]).is_err());
        let cli = Cli::try_parse_from(["sand", "worktree", "rm", "fix-x", "claude", "--force", "--name", "s"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Worktree { action: WorktreeCommand::Rm { ref worktree, force: true, ref sandbox } })
                if worktree == "fix-x" && sandbox.targets == ["claude"] && sandbox.name.as_deref() == Some("s")
        ));
        let cli = Cli::try_parse_from(["sand", "worktree", "ls", "codex"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Worktree { action: WorktreeCommand::Ls(ref a) }) if a.targets == ["codex"])
        );
    }
}
