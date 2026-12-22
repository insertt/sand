# sand

One command to run an AI coding agent inside a [Docker Sandbox](https://docs.docker.com/ai/sandboxes/).
`sand` wraps `sbx`: it finds or creates the sandbox, reconciles mounts and MCP
servers, copies your harness configuration in, keeps conversation history
across rebuilds, and logs every step and every `sbx` command it runs.

```console
$ sand claude . ../shared-lib:ro ../docs:rw
```

![sand starting an agent in a sandbox](demo.webp)

What it gives you on top of `sbx run`:

- one command per project: the sandbox is found or created, and extra mounts
  and MCP servers are reconciled with what you ask for;
- your harness configuration (settings, instructions, commands, agents,
  plugins, hooks, skills) follows you into the sandbox on every launch;
- conversation history survives rebuilds and `sbx rm`;
- a status line with the sandbox, git branch, API and MCP state, and your
  subscription limits;
- blocked network access and mounts can be granted while the agent works,
  from a second terminal, a host dialog for Codex, a prompt inside Claude Code or OpenCode, or from
  [Tern](#tern);
- in Tern, the agent can read the other panes of your window (a server log, a
  build) once you allow it, and run commands the sandbox lacks in a pane of
  their own once you approve each, see [Reading Tern panes](#reading-tern-panes);
- ACP for [editors](#editors) (Zed, JetBrains, Tern), with Google Vertex AI as
  an [authentication](#authentication) option.

## Project status

`sand` is pre-1.0 and under active development;
flags, config keys and on-disk state can still change between releases.

| Area | State |
| --- | --- |
| Platforms | Linux (x86-64, arm64), macOS (Apple silicon) and Windows (x86-64). CI builds and tests on all three. |
| Harnesses | `claude`, `codex` and `opencode` are built in, with config copy, history and status. Every other `sbx` agent (`copilot`, `cursor`, `devin`, `docker-agent`, `droid`, `gemini`, `kiro`, `shell`) runs without those, and you can [define your own](#configuration). |
| Terminal UI | The default: `sand <harness>` opens the agent's own UI in your terminal. |
| Vertex AI | Built-in wiring for Claude Code and OpenCode; other harnesses describe theirs with `vertex_overlay`. |
| ACP for editors | `--install-acp` registers Zed, JetBrains and Tern. The first start of a new sandbox can be slow enough for an editor to time out. |
| Tern native surface | The whole session drawn in a [Tern](#tern) pane. It is the newest part and changes the most; `--no-native` opts out per run. |

`sand` needs `sbx` installed and signed in; it does not install or update `sbx`
itself.

## Install

Requires the `sbx` CLI (signed in with `sbx login`; when the login is missing or
expired, `sand` runs `sbx login` for you if it has a terminal).

If an `sbx` update requires a daemon restart, `sand` asks before running
`sbx daemon restart`, then continues your command. Restarting stops **all
running sandboxes**. For noninteractive sessions, run `sbx daemon restart`
in a terminal when ready, then retry `sand`.

Prebuilt executables for Linux, macOS and Windows are attached to every
[release](https://github.com/insertt/sand/releases). The install scripts
download the one for your platform and verify its checksum.

Linux and macOS (installs to `~/.local/bin`):

```console
$ curl -fsSL https://raw.githubusercontent.com/insertt/sand/main/install.sh | sh
```

Windows (installs to `%LOCALAPPDATA%\Programs\sand` and adds it to your `PATH`):

```console
PS> irm https://raw.githubusercontent.com/insertt/sand/main/install.ps1 | iex
```

Set `SAND_VERSION` (for example `v0.1.0`) to install a specific release instead
of the latest, and `SAND_INSTALL_DIR` to install somewhere else. Run the script
again to upgrade.

To build from source instead, with a recent stable Rust:

```console
$ cargo install --locked --path .
```

## Usage

```text
sand [HARNESS] [MOUNT...] [FLAGS] [-- AGENT_ARGS...]
```

`HARNESS` is `claude`, `codex`, `opencode`, any other sbx agent, or one you
define in the config file. Without it, `default_harness` is used (`claude`
unless configured). Each `MOUNT` is a directory with an optional `:ro` or `:rw`
suffix (read-write by default). The first one is the primary workspace; with no
mounts, the current directory is used, so `sand codex` and `sand codex .` are
the same.

| Flag | Effect |
| --- | --- |
| `--mcp a,b` | Expose these MCP servers (names from `sbx mcp ls`). |
| `--resume` | Attach to the existing sandbox without the "different setup" question: mounts and MCP servers on the command line are added, nothing is removed. Fails if there is none. |
| `--no-attach` | Create or update the sandbox and start it, then exit without opening the agent. `sand [HARNESS] --resume` attaches later. |
| `--shell`, `--no-shell` | Set the sandbox up as usual, then open a login shell in it (in the primary workspace) instead of the agent; exiting the shell ends the session. `--no-shell` opens the agent even with `attach = "shell"` in the config. |
| `--recreate` | Remove the sandbox and create it again, asking what to keep of its conversation history, mounts and MCP servers (see [Recreating a sandbox](#recreating-a-sandbox)). |
| `--force-recreate` | Remove the sandbox and create it again from the command line alone, without asking: its history, and mounts and MCP servers the command line does not name, are dropped. |
| `--from SESSION` | Continue a session of another harness: `codex` (this directory's latest Codex session), `codex:ID` or `ID` (see [Continuing a session in another harness](#continuing-a-session-in-another-harness)). |
| `--worktree[=NAME]` | Run in a git worktree of its own, so that sessions sharing the sandbox do not edit each other's files: a new one on a new branch, or with `NAME` the one for branch `NAME`, made if missing (see [Several sessions per sandbox](#several-sessions-per-sandbox)). |
| `--scratch` | No project: use the shared scratch directory, which persists and is shared by all harnesses. |
| `--dedicated-scratch` | No project: a throwaway mountless sandbox, removed when the agent exits. |
| `--name NAME` | Sandbox name. The default is `<harness>-<directory>`. |
| `--template T` | Create the sandbox from a template (see [Templates](#templates)). |
| `--acp` | Speak ACP on stdio instead of opening the terminal UI (see [Editors](#editors)). |
| `--native`, `--no-native` | Draw the session natively in [Tern](#tern), or open the agent's terminal UI, for this run. Both win over `tern_native` and `SAND_TERN_NATIVE`. |
| `--install-acp zed\|jetbrains\|tern` | Register `sand [HARNESS] --acp` in the editor or terminal, then exit. |
| `--open-config` | Open the [config file](#configuration) in your editor, then exit. |
| `--on-conflict replace\|merge\|abort` | Answer the "sandbox exists with a different setup" question up front. |
| `-v`, `--verbose` | Echo every `sbx` command sand runs and show its output (otherwise shown only when a command fails). Works with the subcommands too. |

Other commands:

| Command | Effect |
| --- | --- |
| `sand status [HARNESS] [DIR]` | Everything sand recorded about a sandbox, and live checks (below). `sand describe` is an alias. |
| `sand allow [HARNESS] [DIR]` | Allow hosts the sandbox was blocked from reaching (see [Blocked network access](#blocked-network-access)). |
| `sand mount [HARNESS] DIR[:ro\|:rw]...` | Add extra mounts to an existing sandbox, also while an agent runs (see [Adding mounts later](#adding-mounts-later)). |
| `sand umount [HARNESS] DIR...` | Remove them again. |
| `sand sessions [HARNESS] [DIR]` | List the Claude Code and Codex sessions of a directory (`--all`: of every directory) that `--from` can continue. |
| `sand worktree ls [HARNESS] [DIR]` | List the sandbox's worktrees: branch, what each holds, whether a session uses it. |
| `sand worktree rm NAME [HARNESS] [DIR]` | Remove a worktree, with the branch made for it. One holding changes or commits no other branch has needs `--force`. |
| `sand template build\|save\|ls\|rm` | Manage [templates](#templates). |
| `sand daemon status\|start\|stop\|restart` | Look at or control [sandd](#host-daemon), the host daemon sessions share. |

`sand status` prints the harness, kind, creation time, template, nightly image,
mounts (sand's own included), MCP servers and data directory, whether `sbx`
reports the sandbox running and which `sand` sessions are attached, and checks
whether the agent API is reachable from inside it and how the MCP servers are
doing. The live checks run only while the sandbox is running, so `sand status`
never starts one; `--no-probe` skips them and runs nothing inside the sandbox,
and `--json` prints the same on stdout for scripts.

### When the sandbox already exists

If the requested mounts, MCP servers or template differ from what the sandbox
has, `sand` shows both and asks:

- **Replace** makes the sandbox match the command exactly. Extra mounts are
  changed in place with `sbx mount` and `sbx umount`. A different primary
  workspace, a removed MCP server or a different template cannot be changed in
  place, so the sandbox is recreated (history is kept).
- **Merge** keeps what is there and adds what is missing.
- **Abort** changes nothing.

Adding MCP servers is never a conflict; they are attached live with
`sbx mcp load`. Without a terminal, pass `--on-conflict`. In `--acp` mode,
`sand` merges.

### Recreating a sandbox

`--recreate` removes the sandbox and creates it again from the command line.
Before it does, it lists what the command line would lose and asks what to keep,
everything ticked:

- the conversation history, when there is any;
- mounts the sandbox has and the command line does not name;
- MCP servers the sandbox has and the command line does not name.

So `sand claude --recreate` rebuilds the sandbox with its history, mounts and
MCP servers, and unticking an item leaves it out. When there is nothing to keep,
it does not ask. It needs a terminal (or Tern's native surface, which asks one
item at a time); without one it fails before removing anything. `--force-recreate` asks nothing and keeps
nothing the command line does not name, history included:

```console
$ sand claude --recreate            # rebuild, choosing what to keep
$ sand claude --force-recreate      # rebuild from the command line alone
```

### Adding mounts later

To add a directory to the sandbox of the current directory, also while an agent
is running in it:

```console
$ sand mount ../shared-lib:ro      # the agent sees it right away
$ sand umount ../shared-lib
```

The sandbox is picked like for `sand status`: the current directory and the
default harness, or `sand mount codex ...`, `--name` or `--scratch`. Mounting a
directory again with another mode remounts it; the primary workspace cannot be
changed this way.

When starting a session, `--resume` adds mounts without asking. The first
directory still picks the sandbox, so repeat the primary workspace:

```console
$ sand claude --resume . ../shared-lib:ro
```

In Codex, ask “mount ~/notes read-only” or “mount ../shared-lib:rw”.
The `request_mount` tool asks you to confirm the path and access mode on the
host. Codex receives the result directly and can use the directory immediately.

In Claude Code you can also just ask the agent: "mount ~/notes read-only", or
in the command line's syntax, "mount ~/notes:ro" or "mount ../shared-lib:rw",
or type `/mount ../shared-lib:ro`, a command the mod adds that has the agent
pass the path on as written. In OpenCode the same works through sand's
[OpenCode plugin](#prompts-in-opencode): its `/mount` files the request itself,
and the agent's `request_mount` asks in the host dialog straight away.
The `sand` mod gives it a `request_mount` tool; the request shows up above the
prompt with **Mount read-write**, **Mount read-only** and **Dismiss**, and
choosing a mount has `sand` confirm it in a dialog on the host (see
[Prompts in Claude Code](#prompts-in-claude-code)), naming the resolved
directory and mode, before it mounts it as `sand mount` would. `~` is your home
on the host and relative paths start at the primary workspace. The agent cannot
ask for a directory inside a read-write mount of its sandbox (it could swap it
for a link while you read the dialog); use `sand mount`, or `/mount` in
[Tern](#tern), for that.
The directory appears at the same path inside the sandbox, the agent is told
once it is there, and it stays mounted like one `sand mount` added. On the next
launch it is also a working directory of Claude Code, as every extra mount is
(`permissions.additionalDirectories` in the sandbox's settings). sand's own data
directory is never mounted this way.

### Several sessions per sandbox

Several `sand` sessions can run in one sandbox at once, in terminals or from
editors. A session joining a running sandbox waits while another one is setting
it up, then starts its agent beside the others. They coordinate through
[sandd](#host-daemon), sand's host daemon: each request an agent files (a
mount, a host, a command to run, a pane to read) goes to the session whose
agent filed it, which asks in its own pane and is told how it went; a request
naming no session, or one that has ended, goes to the sandbox's oldest
session, its primary, which also looks for newer nightly images. When the
primary ends, the next oldest takes over. A request names its session, but
agents sharing a sandbox can see each other, so this only routes questions: it
is not a boundary between them. **Allow all** chosen in one session applies to
requests that name that session, and any agent in the sandbox can name it.
sbx's own network approvals are not tied to a session: every session of the
sandbox lists them and can answer them, and only one whose agent is at work
raises a notification for them. The subscription limits are read once for all
sessions. What would remove the sandbox from under the
others waits: `--recreate` and `--force-recreate` fail while another session is
attached, a switch to a newer nightly image happens once the session is alone,
and a `--dedicated-scratch` sandbox still in use is left in place. Those use
OS file locks in sand's data directory, released if `sand` crashes, so they
hold even while the daemon restarts.
Sessions started with plain `sbx run` are not detected. `sand mount`,
`sand umount`, `sand status` and `sand allow` work while sessions run.

By default the sessions share the checkout, so their agents see, and can
overwrite, each other's edits. With `--worktree` a session gets a git worktree
of the primary workspace and its agent starts there:

```console
$ sand claude                          # first session, in the checkout
$ sand claude --worktree               # second one, on a new branch such as brave-otter
$ sand claude --worktree=fix/login     # on branch fix/login, made at HEAD if missing
```

The branch has a plain name, and sand adds nothing to the repository's
configuration. Worktrees live in sand's directory for the sandbox
(`sandboxes/<sandbox>/worktrees/` in its data directory), not inside or next
to the repository, so tools that do not read `.gitignore` never see a second
copy of the project. That directory is mounted at the same path inside the
sandbox, so `git worktree list`, and the editors and git tools that use it, show
the worktree on both sides, and you can open it on the host. When the session
ends, a worktree with no changes and no commits that another branch, remote
branch or tag lacks is removed, together with its branch if sand created it.
Otherwise it is kept: `sand claude --worktree=NAME` carries on in it, and
`sand worktree rm NAME` removes it. Recreating the sandbox keeps the worktrees
that hold work. The repository's git directory has to be inside the primary
workspace, so open the sandbox on the repository's top directory.
`--worktree` opens the terminal UI (or the native one in Tern) rather than
Tern's chat, and does not go with `--acp`, where the editor names the working
directory.

### Continuing a session in another harness

A session started in one harness can be continued in another, say a Codex
session in Claude Code:

```console
$ sand sessions                      # this directory's sessions, of every harness
claude 1ec6ca16  2026-12-21 11:22 UTC  Shared transcripts across harnesses  [sandbox claude-sand]
codex  0199a3f2  2026-12-21 10:05 UTC  Fix the login flow  [sandbox codex-sand]
$ sand claude --from codex           # the latest Codex session of this directory
$ sand claude --from codex:0199a3f2  # that one (the start of its id is enough)
$ sand codex --from 1ec6ca16         # and the other way round
```

sand shows a conversation once, under its original title and short ID.
The model, provider icon and activity time in the session picker change
when the new agent responds. You can still use an earlier provider session
ID with `--from` or `/resume`. sand also recognizes older handoffs when the
generated message identifies a session in the same directory.

In Tern's native interface, choose a model from the composer's model menu
to switch between Claude Code and Codex in place. If the other sandbox
hasn't been set up yet, choose **Load Claude Code models…** or **Load Codex
models…** in that menu first. During a response, the switch waits until the
turn ends and takes effect before the next queued message. Your draft,
attachments and conversation stay in the pane. Each agent works in the
same project with its own sandbox, tools, extra mounts and network approvals.

sand reads the transcripts it keeps for each sandbox and those in
`~/.claude/projects` and `~/.codex/sessions` on the host. A directory's
sessions include those in its subdirectories. The native interface replays
the conversation and resumes the agent's own session when possible.
To carry history between agents, sand gives the new agent a background
reference to a read-only Markdown file in `~/.sand/transcripts/`. The agent
waits for your next message and may read the file as part of answering it.
The file includes messages and shortened tool inputs and outputs, and omits
private reasoning. Each provider keeps its own original transcripts, so its
own session list can still show individual sessions.

`--from` works in the terminal UI and on Tern's native surface. It does
not go with `--acp`, `--no-attach`, `--shell` or agent arguments. For a
custom terminal harness, set `prompt_args` to tell sand how to pass the
history reference as a prompt (for example `["--prompt"]` or `[]` for a
positional prompt).

## What sand sets up

**Bypass permissions.** Every session runs in the harness's bypass mode. `sbx`
adds the flag by default; `sand` also enforces it in the copied settings and
re-adds the flag when your agent arguments would replace sbx's defaults.

**Host configuration.** On every launch, `sand` copies your user-level harness
configuration into the sandbox: settings, global instructions, commands,
agents, plugins, hooks. Settings are merged in this order: what the
sandbox was created with, then your host settings, then sand's overrides.
Absolute paths that point into the copied directories (plugin install paths,
for example) are rewritten to their sandbox location. Files you delete on the
host are removed from the sandbox on the next launch.

`sbx` writes a long `CLAUDE.md` into the parent directory of the workspace,
which the agent re-reads on every turn. On each launch `sand` replaces it with
a much shorter version of the same notes
([`assets/sandbox-instructions.md`](assets/sandbox-instructions.md)). It only
does this while the file is still `sbx`'s or `sand`'s own, never one you wrote.

For Codex, sand also copies custom agent definitions from `$CODEX_HOME/agents/*.toml`
(normally `~/.codex/agents/*.toml`). It filters host MCP servers and credential
settings from these files just as it does for `config.toml`.

Skills are not copied: `sbx` shares them through its own
[skills store](https://docs.docker.com/ai/sandboxes/workflows/agent-skills/),
mounted read-only in the sandbox. For Claude Code and Codex, `sand` runs
`sbx skills import --force` on every launch so the store matches the skills on
your host (set `import_skills = false` under `[harness.<name>]` to manage the
store yourself). A sandbox created before `sbx` had the store has to be
recreated (`--recreate`) to see it.

Not copied: credential files (`.credentials.json`, `auth.json`), `env` entries
in settings whose names look like credentials, keys and tokens in OpenCode's
provider settings (`apiKey`, `x-api-key`, `accessToken`, `Authorization`,
`password`, `clientSecret` and the like, at any depth, unless the value is only
an `{env:NAME}` reference; list more under `secret_keys` in
`[harness.<name>]`, which adds to these) (use `sbx secret set`, or see
[Authentication](#authentication)), and MCP servers defined in the host
configuration (use `--mcp`).

**History.** Conversation history directories are backed by host directories
under sand's data directory and bind-mounted into the sandbox, so they survive
`--recreate` (unless you choose not to keep them) and even a manual `sbx rm`;
`--force-recreate` discards them.

**Status.** For Claude Code, `sand` installs a status line with the sandbox,
the git branch, agent API and MCP server status, and below it the model, the
session cost so far, the context window in use and how much of the 5-hour and
weekly subscription limits is spent:

```text
📦 claude-myproject │ ⎇ main │ Subscription ✓ │ MCP atlassian ✓ gitlab ⚠ auth
🤖 Opus 5.5 │ $1.23 │ ctx ████░░░░░░ 42% │ 5h 23% │ 7d 41%
```

The API mark names how the agent signs in: `Subscription` when Claude Code
reports limits, `API` otherwise and `API (Vertex)` with Vertex AI.
Claude Code reports the limits only for Pro and Max subscriptions and only
after the first response of a session; until then that part is left out, as is
the branch outside a git repository.

Codex cannot run a status-line command, but it has a built-in status line, so
`sand` sets `tui.status_line` to show the model, git branch, context in use and
the 5-hour and weekly limits. To choose other items, set
`overlay = { tui = { status_line = [...] } }` under `[harness.codex]`. OpenCode
shows the model and context itself and has no limits to report.

The sandbox, API and MCP status cannot be added to the Codex or OpenCode
status line, so `sand` prints them as a banner before the agent starts, and
`sand status` shows them on demand.

| Harness | Config copied from | History kept | Status line | ACP command |
| --- | --- | --- | --- | --- |
| `claude` | `~/.claude` | `projects`, `todos`, `file-history` | yes | `npx -y @agentclientprotocol/claude-agent-acp` |
| `codex` | `~/.codex` | `sessions` | built-in + banner | `npx -y @agentclientprotocol/codex-acp` |
| `opencode` | `~/.config/opencode` | `~/.local/share/opencode` | banner | `opencode acp` |
| anything else | nothing | nothing | banner | set `acp_command` |

## Authentication

By default the agent uses whatever credentials `sbx` has for it (`sbx secret
set`, or the sign-in `sbx` offers). `auth` under `[harness.<name>]` selects
another way.

### Vertex AI

```toml
# config.toml
[vertex]
project = "my-gcp-project"
region = "global"                    # default

[harness.claude]
auth = "vertex"
```

Claude Code then runs against Vertex AI with a Google Cloud access token it
never sees. On every launch `sand`:

- registers the token as an `sbx` custom secret of that sandbox: `sbx secret
  set-custom --sandbox <name> --host <vertex hosts> --env ANTHROPIC_AUTH_TOKEN
  --command 'gcloud auth print-access-token' --refresh 45m`. The `sbx` daemon
  runs the command on the host and again once the cached token is 45 minutes
  old (Google's tokens last an hour), so sessions of any length keep working,
  including ones started with `--no-attach` or plain `sbx run`;
- sets `CLAUDE_CODE_USE_VERTEX=1`, `CLAUDE_CODE_SKIP_VERTEX_AUTH=1`,
  `ANTHROPIC_VERTEX_PROJECT_ID`, `CLOUD_ML_REGION` and `ANTHROPIC_AUTH_TOKEN` in
  the `env` of the sandbox's `settings.json`. `ANTHROPIC_AUTH_TOKEN` holds a
  placeholder (`sand-vertex-<sandbox>`); the sandbox proxy replaces it with the
  token on requests to the Vertex AI hosts;
- probes Vertex AI's prediction endpoint (an empty `POST` to `…:rawPredict`)
  instead of `api.anthropic.com` for the API status, so a policy that allows
  only prediction requests does not show the API as blocked.

`gcloud` has to be signed in on the host (`gcloud auth login`) and on the
`PATH` of the `sbx` daemon, and the Vertex AI host has to be allowed by the
sandbox's network policy (`sand allow claude --host aiplatform.googleapis.com:443`).
Other `env` entries, such as model overrides, go in
`overlay = { env = { ... } }`.

All `[vertex]` keys:

| Key | Default | |
| --- | --- | --- |
| `project` | required | Google Cloud project ID |
| `region` | `global` | Vertex AI region |
| `hosts` | from the region | hosts that receive the token: `<region>-aiplatform.googleapis.com` and `aiplatform.googleapis.com` |
| `token_command` | `gcloud auth print-access-token` | host command that prints a token; `sbx` runs it through the host shell from a temporary directory, so name helpers by absolute path |
| `refresh` | `45m` | how long `sbx` keeps a token: a duration, or `on-demand` to run the command for every request |

OpenCode (2.x) is wired too: with `auth = "vertex"` under `[harness.opencode]`,
`sand` sets `providers.google-vertex.settings` (`project`, `location` and the
placeholder as `accessToken`) in the sandbox's `opencode.json`; pick a Claude
model of the `google-vertex` provider in OpenCode.

Only Claude Code and OpenCode have built-in Vertex AI wiring. For another harness, describe
it with `vertex_overlay` (settings merged in when `auth = "vertex"`; in
strings, `{project}`, `{region}` and `{host}` come from `[vertex]` and
`{token}` is the placeholder) and `vertex_token_env` (an environment variable
the agent gets the placeholder in). This works for any agent that sends a
bearer token it reads from its settings or environment, for example Gemini
models through Vertex AI's OpenAI-compatible endpoint in OpenCode:

```toml
[harness.opencode]
auth = "vertex"

[harness.opencode.vertex_overlay.provider.vertex]
npm = "@ai-sdk/openai-compatible"
name = "Vertex AI"
options = { baseURL = "https://{host}/v1/projects/{project}/locations/{region}/endpoints/openapi", apiKey = "{token}" }
models = { "google/gemini-2.5-pro" = {} }
```

It does not work for agents that sign in to Google themselves (Gemini CLI,
OpenCode's `google-vertex` providers): they exchange a credential file for
tokens, and that would have to be in the sandbox.

## Blocked network access

The sandbox's network policy rejects hosts that are not on an allow list.
`sand allow`, run in another terminal while the agent works, lists the hosts
the sandbox was blocked from reaching and lets you tick the ones to allow:

```console
$ sand allow claude                      # choose from the blocked hosts
$ sand allow claude --list               # only print them
$ sand allow claude --host zed.dev:443   # allow a host without asking
```

It reads `sbx policy log` and adds the rules with `sbx policy allow network
--sandbox <name>`, so they apply to that sandbox only; `--global` allows the
hosts for every sandbox. Hosts are allowed exactly as they were logged,
including the port. Requests that were blocked have already failed, so ask the
agent to try again. Every block is listed, oldest first, and can be allowed.
A block with a reason other than default deny, such as an explicit deny rule,
shows that reason: deny rules take precedence, so an allow may not lift it.
A host the sandbox reached after it was last blocked is marked "reached
since" rather than hidden.

### Prompts in Claude Code

For Claude Code, `sand` also ships a small mod, `sand`, into the
sandbox. When a tool call runs into the network policy, it shows a toast and a
row above the prompt with the blocked host. When the sandbox daemon published
an approval for it, the row offers that approval's own options; otherwise it
offers to allow the host for this sandbox, or to dismiss it. The agent is told
the host is waiting for your answer, and when it is allowed, that it can retry.

So that a blocked agent is noticed while you are in another window, the mod
also raises a desktop notification as soon as a host is blocked, such as
"claude-myproject is blocked from reaching pypi.org. Answer in Claude Code."
Claude Code sends it the way it sends its own: as the escape sequence your
terminal turns into a notification (iTerm2, Ghostty, kitty), so it comes from
the terminal under the permission you already gave it, and follows your Claude
Code notification setting. Other terminals, like macOS Terminal, ring the bell
instead. So that the agent can tell which terminal it runs in, `sand` passes
the host's terminal variables (`TERM_PROGRAM` and the like) into the session,
and sets `TERM_PROGRAM` from `TERM` for Ghostty and kitty reached over SSH.

Choosing an option in Claude Code only files a request. `sand` answers it on
the host while the session runs: allowing anything first needs your
confirmation in a native dialog (in a [Tern](#tern) pane, a card at the top
of sand's pane; elsewhere `osascript` on macOS, `zenity` or `kdialog` on Linux, a
message box on Windows), which the agent cannot answer, and only
then does `sand` run `sbx policy approval respond` or
`sbx policy allow network --sandbox <name>`. Refusing an approval needs no
confirmation. Requests for wildcards, lists of hosts or approvals of other
sandboxes are refused without asking, a burst of retries for a host you just
declined does not ask again, and every request is recorded in
`network-prompts.log` in the sandbox's data directory. Where no dialog can be
shown (a host without a graphical session, or `zenity` and `kdialog` missing),
the request fails, and its row in Claude Code stays until dismissed, with the
command to run on the host instead (`sand allow --name <name> --host <host>`,
or `sand mount --name <name> <dir>`).

A host you refused before stays blocked by the deny rule that refusal left,
which wins over any allow. The mod offers to lift it, the dialog says so, and
`sand` removes that rule for this sandbox before allowing the host. A deny rule
that applies to every sandbox is not removed: the request fails with the
`sbx policy rm` command to remove it yourself.

Requests go through a directory of each sandbox's own, mounted read-write at
`~/.sand-requests` in that sandbox alone, and `sand` answers in another,
`~/.sand-policy`, which the sandbox can only read. `sand` never follows a link
the agent puts in the first. Since a request names its sandbox by where it
appears, keep sand's data directory out of your mounts: `sand` warns about a
mount that contains it. The two directories are mounted when the mod is
shipped, or for a session over ACP (Tern's native surface included) that gets
sand's MCP server, and stay mounted from then on. The mod is loaded through
`CLAUDE_CODE_PLUGIN_DIRS` in the sandbox's Claude Code settings. Set
`network_prompts = false` under `[harness.claude]` to leave it out; `sand` then
asks about nothing on its own. Sessions over ACP still get the MCP server and
its requests; `acp_tools = false` turns that off too.

A host is only allowed, from the mod or from sand's own UI, when `sbx policy
log` shows the sandbox was really blocked from reaching it, so the agent cannot
get a row for a host by printing a block message. It can still try to reach any
host to get one, so read the host before you allow it.

### Prompts in OpenCode

For OpenCode (2.x), `sand` ships a plugin, `sand`, into the plugins folder of
the sandbox's OpenCode configuration (`~/.config/opencode/plugins/sand.js`),
which OpenCode loads by itself. It has no row above the prompt to offer
choices in, so everything it files is asked about on the host at once, in the
same dialog or Tern card as above:

- when a command runs into the network policy, the plugin asks `sand` to allow
  the blocked host for this sandbox, after `sbx policy log` confirms the block,
  and tells the agent in the command's output that you are being asked;
- the agent gets `request_mount`, `host_run`, `host_capture`, `host_stop` and
  `tern_ls`, and is told about them in its system prompt, as in Claude Code;
- `/mount <dir>[:ro|:rw]` asks to mount a directory;
- in a Tern pane it reports whether the agent is working, waiting on a
  permission or a question, or done, for Tern's notifications.

How a mount or a host turned out comes back as a message in the session,
which the agent reads with its next step. sbx's own approvals (hosts the
daemon holds for your answer) are not offered in OpenCode: the session asks
about each in the host dialog, with the approval's option that allows it once
(else its first that allows; declining leaves it pending in sbx). The same goes
for Codex, which has no mod, and for sessions over ACP outside Tern's native
surface. OpenCode's background server is shared by the sessions of a sandbox,
so its questions are asked in the pane of the session that started it. Set
`network_prompts = false` under `[harness.opencode]` to leave the plugin out
and stop these host dialogs, or under `[harness.codex]` to stop them for Codex;
a harness of your own asks only with `network_prompts = true`.

### Prompts in Codex

The Codex CLI gets `request_mount`, `host_run`, `host_capture`, `host_stop` and
`tern_ls` through a local MCP server called `sand`. Each launch gets its own
server settings so that two sessions sharing a sandbox ask in their own panes.
The sandbox MCP gateway stays available. Sand asks for approval in a Tern card
or a system dialog. The CLI waits for a mount decision and receives the result
in the same tool call.

Set `network_prompts = false` under `[harness.codex]` to turn off the CLI tools
and network dialogs. Set `acp_tools = false` separately to turn off the tools
in Tern's native chat.

## MCP servers

`sbx` owns the MCP registry. Register a server once with `sbx mcp add`, or
describe it under `[mcp.<name>]` in the config file and `sand` registers it the
first time you ask for it. A sandbox created with `--mcp` gets exactly those
servers (sbx static mode). A sandbox created without it lets the agent discover
registered servers through the gateway.

Before a sandbox starts, `sand` checks the servers it uses and runs
`sbx mcp auth <name>` for each one whose credentials are missing or expired.
`sbx` refreshes the credential on its own when it can and asks you to sign in
only when that needs your consent. A server that cannot be authorized is
reported and the launch continues without it. Without a terminal nothing is
authorized and `sand` names the command to run instead; `--acp` mode skips
the check.

## Templates

A template is an image with your tooling already installed. Three ways to get one:

```toml
# config.toml
[templates.rust]
dockerfile = "~/sand/rust.Dockerfile"   # built with `sand template build rust`
context = "~/sand"                      # build context (default: the Dockerfile's directory)
build_args = { RUST_VERSION = "1.90" }

[templates.corp]
image = "ghcr.io/acme/agent-image:3"    # pulled by the sandbox runtime
```

```console
$ sand template build rust            # docker build, then load into the sandbox runtime
$ sand template save claude-proj tuned   # or snapshot a sandbox you set up by hand
$ sand claude --template rust
```

Base a Dockerfile on the harness's sbx image, for example
`FROM docker/sandbox-templates:claude-code`. A Dockerfile template that has not
been built yet is built on first use. Set `template = "rust"` under
`[harness.<name>]` to make it that harness's default.

### Nightly images

`sbx` creates a sandbox from an image it already has, so the agent CLI inside
can be weeks old. To start from the image that is rebuilt every night with the
latest release of the harness instead:

```toml
# config.toml
nightly = true          # every harness…

[harness.codex]
nightly = false         # …except this one
```

The image is `docker.io/sbx/<agent>-image:latest`
(`docker/sandbox-templates:<agent>-docker-nightly` for `gemini` and `shell`,
which have no such image). A template, from `--template` or the harness's
`template`, takes precedence.

`sand` downloads the image itself rather than leaving the pull to `sbx create`,
which shows nothing while it runs. It asks the registry for this machine's
build, streams the layers into an OCI archive under its data directory and
checks each layer's digest. A bar shows how far the download is, its speed and
the time left. The archive is then loaded with `sbx template load` and deleted,
and the sandbox is created with `--template <image> --pull never`. A build
that is already loaded is not downloaded again. If sand cannot download or
load the image (for example, a private registry that needs credentials), it
falls back to `--pull always` and sbx pulls the image as before.

The image is fixed when a sandbox is created. Launching never asks the
registry about newer builds: the session looks in the background while the
agent runs, 20 seconds after it starts and then every three hours. When a newer
build is out, `nightly_updates` decides what happens:

```toml
nightly_updates = "ask"    # the default: a card asks whether to download it
nightly_updates = "auto"   # download it in the background without asking
nightly_updates = "off"    # do not look
```

The download runs while you keep working; in a native Tern session the bell
at the right end of the status line lists its progress, and once the image is
ready it turns amber and pulses (click the notification to be asked again).
Once the image is loaded, a card asks whether to restart sand on it. **Restart now** stops the agent and runs sand again with
the same arguments, which recreates the sandbox from the new image. The mounts,
MCP servers and conversation history are kept; anything you installed in the
sandbox by hand is lost. **Later** leaves the session alone, and the next
session asks again (the image is already downloaded by then). **Skip this
build** on the download card is remembered until a newer build comes out.

The cards are the session's own: in a native Tern session they show in the
pane; with the agent's terminal UI they show at the top of sand's Tern pane.
In another terminal Claude Code asks them in a row above its prompt (the
answer can only update the image or not, so it needs no confirmation on the
host); other agents' terminal UIs, or `SAND_CONFIRM`, use the system dialog. `--acp`, `--no-attach` and shell
sessions do not look for newer images.

## Editors

```console
$ sand claude --install-acp zed
$ sand codex --install-acp jetbrains
$ sand claude --install-acp tern
```

This adds an agent server entry that runs `sand <harness> --acp` (the previous
file is kept as `<file>.sand-backup`). The editor starts it in the project
directory, which becomes the primary workspace. In ACP mode stdout carries only
the protocol; sand's log goes to stderr.

On Windows the editor works with paths like `C:\Users\me\proj` while the agent
sees `/c/Users/me/proj`, so `sand` translates paths in the protocol stream in
both directions.

The first start of a new sandbox takes a while. If the editor times out, run
`sand <harness>` once in that project from a terminal.

### Tern

In a [Tern](https://docs.stencil.so/tern/) pane, `sand <harness>` draws the
whole session natively, in the look of Tern's own agent chat. Right after the
sbx sign-in check, sand asks the terminal whether it speaks the Tern Surface
Protocol. If it does, setup shows as a live list of steps, and its questions
(a sandbox with a different setup, a newer image) come up as cards with a
button per answer (1–9 picks, Enter takes the first, Esc aborts). Once the
sandbox is ready, the steps fold into one line, and sand starts the harness's
ACP server in the sandbox and becomes its client:

- your messages are cards; each agent turn groups its replies (streamed
  Markdown), folded thoughts and tool cards (commands with their output and
  how they ended, edits as diffs with a +/− count), and ends with its time,
  tokens and cost;
- a call that needs permission asks in its card: Enter allows, Esc denies;
- when Claude Code, Codex or another ACP adapter reports subagents, a Task
  card shows each agent’s assignment, model when available, tool count and
  elapsed time. Click a row, a completion line or a card in Tern’s tray to
  read the transcript. Choose Back or press Esc to return. If the tray has
  focus, the first Esc leaves the tray. Messages go to the main conversation.
  The composer shows one permission request at a time and names the agent
  asking. Stop agent appears when the adapter supports cancellation;
- above the composer: the plan, and a working line with what the agent is
  doing and for how long;
- the composer stays at the bottom of the pane, with a context bar along its
  top edge (the share used, the window size and, for Claude Code, a mark where
  it compacts by itself). Hover over it for the figures, or click it to see
  what fills the context: the system prompt, tools, memory files, skills and
  messages. Codex only reports the total. The composer also shows what the
  status line shows: the model and its reasoning
  effort, the permission mode and the session's cost, all in one font with
  the editor; on a line under them the sandbox with its git branch, and on a
  second line the subscription's limits and, at its right end, a bell with
  sand's notifications (one waiting on you pulses until you open the bell).
  Click the sandbox's icon for its menu: whether the agent's API is reachable,
  the state of each MCP server and the mounts. The servers are those you named
  with `--mcp` and those the agent is connected to itself, such as the
  sandbox's gateway, sand's own and any from its settings or plugins. Claude
  Code reports its servers at the start of each turn, so they show after your
  first message. Codex reports only servers that failed to start and OpenCode
  reports none, so there you see sand's own server without a state. The icon
  turns to the warning color when a server failed or one from `--mcp` needs
  authorization.
  The model, effort and mode chips are pickers of the choices the agent offers
  (Shift+Tab also steps through the modes, and a mode other than the default
  shows in the warning color); until it says, they show your default model or
  what your harness settings pick.
  Branch, API and MCP are checked again while the session runs.

The model picker has a tab for your favourites and one for each model
provider (click them, or use ←/→). Typing searches every tab. The star on a
model (Ctrl+F for the highlighted one) adds it to your favourites or removes
it. **Set as default** (Ctrl+S) makes the model and reasoning effort in use
the default for new sessions, and their harness the one a plain `sand`
starts (`default_harness`). Sessions you resume keep their own model, and
the harness's terminal UI (`--no-native`) keeps its own settings. Both are
saved in `models.json` beside `config.toml`.

Typing `/` completes commands under the caret (↑↓ choose, Tab completes,
Enter runs, Esc hides): the agent's own (`/init`, `/review`, …), sent to it
as a prompt, and sand's, which ACP offers as methods rather than commands:
`/sessions` (or `/resume` without an id) lists the sessions for this
project in a picker, and resumes the one you choose, replaying its
conversation when the agent can; `/resume <id>` resumes one directly; `/new`
(or `/clear`) starts a new session; `/fork` goes on in a copy of the current
session; `/mount <dir>[:ro|:rw]` mounts a directory of your computer into the
sandbox, like `sand mount`, with no further question since you typed it; and
`/help` lists them all. Resuming and forking need an agent that supports ACP's
session listing, loading and forking.

The picker combines Claude Code and Codex conversations for the project.
The logo and Model column show the last model that responded. **Resume**
(Enter) opens the conversation with that model: one from the other harness
opens in that harness's sandbox, in the same pane. **Switch to Claude Code**
or **Switch to Codex** (Tab) continues it in the current one instead.
sand remembers each session's model and reasoning effort and goes back to
them when you open it again, whatever the harness's settings pick for new
sessions. To change agents while keeping the current conversation open, use
the composer's [model menu](#continuing-a-session-in-another-harness).

Click the gear in the composer or type `/settings` to change sand’s defaults
for future runs. Choose the default harness, start in a shell, toggle the
native interface and usage limits, or configure nightly images and updates.
Save with Ctrl+S or Cmd+S, or press Esc to discard changes. Harness-specific
overrides still take precedence. If you turn off native chat or choose a
shell, run `sand --native --no-shell` in Tern to get back to settings.

Typing `@` completes file names from the workspace, and `@../` reaches into the
other directories the sandbox has mounted.

The composer edits like a native text field (select with the mouse or
Shift+arrows, ⌘A, ⌘Z to undo, even a sent draft) and shows the rest of a
command being typed faintly after the caret. Messages written while the agent
works (or starts) wait above the composer, up to eight, each with a ✕ to take
it back, and go in order as each turn ends; after a stop or a failure the
queue pauses until you continue or discard it. A queued message's **Send
now** button, or Ctrl+Enter on the draft, sends it at once instead: ACP has
no way into a running turn, so the turn is stopped and the message goes as
soon as the agent confirms, with the rest of the queue after it. A new session's welcome offers
to continue the last conversation, shown with its model's logo, or to browse all sessions; with
Tern's floating chat style, the composer waits in the middle of the pane until then. While the
pane is hidden, what happens (a finished turn, a permission request, the agent
exiting) is noted above the composer for when you come back. Each turn ends
with its time, tokens and cost.

Pasting an image (or Ctrl+V) attaches the clipboard's image to the next
message, shown as a thumbnail above the composer with a × to remove it; up to
four images go with a message, even without text, to an agent that takes
images over ACP. Tern does not hand a program a pasted image's bytes, so sand
reads the clipboard of the machine it runs on (osascript on macOS, wl-paste or
xclip on Linux, PowerShell on Windows), which over ssh is not yours.

Agent replies can show images inline. For a screenshot in the sandbox, the
agent can write `![Screenshot](sandbox:/tmp/screenshot.png)`. Sand reads the
absolute path inside that sandbox and streams the image to Tern without
saving a separate file on the host. Click the image to enlarge it. Images
sent directly in ACP replies and tool results work too. Previews support
PNG, JPEG, GIF and WebP up to 16 MiB each.

Network access the sandbox was blocked from shows above the composer as a
card with sbx's own options (allow once, always, deny…), answered with a
click, for any harness. Claude Code, Codex and OpenCode get sand's mount and
host tools through the `sand-acp` MCP server in native chat. Set `acp_tools = false`
under the harness to leave it out. Mount requests ask in a card too. Sand
notes incoming requests when the pane is hidden.

In the composer, Ctrl+Left and Ctrl+Right move between word starts. Hold
Shift with the arrows to select text, or use Ctrl+A to select the whole
draft. Ctrl+Backspace and Ctrl+Delete remove a word in either direction.
On macOS, Option+Left and Option+Right move by word and Cmd+Left and
Cmd+Right jump to the beginning and end of the line.

You can type during setup; the first message is sent once the agent is ready.
Enter sends, Shift+Enter starts a new line and Esc stops a turn. As in
Claude Code, Ctrl+C stops a turn or clears the draft first, and otherwise
quits (or stops setup) only when pressed twice in a row; a toast asks for the
second press. Ctrl+D twice quits too. This needs no setup in Tern and works for
every kind of sandbox, but not with agent arguments, which open the terminal
UI.

Click the cost or gauge in the composer bar to see **Quotas**: a row for every
account your sandboxes can use, the one in use first. There is nothing to
register: sand lists the logins and API keys `sbx` has (`sbx secret ls`), and
Vertex AI when a harness is set up for it.

- **Claude Pro and Max, and ChatGPT for Codex**: how much of each quota is
  left, when it resets (`resets in 3h13m`), and the resets you have banked
  (`1 reset banked`; point at it to see when it expires). sand only shows banked
  resets, it never uses one. A login `sbx` keeps for one sandbox has its own row.
- **Vertex AI** has no such quotas: its row shows the project and what the last
  30 days would cost at list prices.
- **API keys and other services** are listed as connected.

[sandd](#host-daemon) asks for the quotas from inside a running sandbox of that
agent. For OAuth subscriptions listed by `sbx secret ls`, sandd sends the
provider's placeholder so the sandbox proxy supplies the configured login.
A sandbox-specific login takes precedence over the shared one, and sandd never
reads host CLI credentials. Claude's quotas are asked for as Claude Code does,
under its name, because Anthropic shows banked resets to no other client.

When no sandbox with a login runs, opening Quotas or clicking **Refresh**
starts a stopped one just to ask, without starting its agent, and leaves it for
`sbx` to stop. This can take a minute; the last reading and its age stay
visible meanwhile. Background checks never start a sandbox.

sandd checks the session's own login on first use and every five minutes, and
the others when the panel opens. **Refresh** rereads activity and requests a
quota check. The timer beside the button shows when activity was last read.
Quotas have their own timer because the provider check may be delayed.
Finishing a turn also requests an earlier check. Sessions using the same login
share one pending refresh and wait at least two minutes between checks. If the
provider rate limits requests, sandd backs off and respects longer
`Retry-After` delays given in seconds, even across daemon restarts.
A grey `~` marks figures that may be out of date. The sandbox menu shows
`Subscription` when quotas are available. Set `usage_limits = false` to
disable these requests.

The usage panel also shows what the agents in
every sandbox did over the past year: a grid of days, the last 30 days and the
busiest day. sandd reads it from the Claude Code transcripts and Codex
rollouts in the history sand keeps on the host for each sandbox (so terminal
sessions count too, and sandboxes removed with their history kept), counts
each API response once, and prices its tokens at the API's list prices:
Anthropic's for Claude, the cache and fast mode included, and OpenAI's
standard tier for Codex, long context and cache writes included. On a
subscription it is what the work would have cost, not what was paid.
Dedicated sandboxes keep no history on the host and are not counted. Only what
the transcripts gained is read again while sandd runs. If setup fails or is
aborted, its log is printed in the terminal as usual. The agent's stderr goes
to `acp-agent.log` in the sandbox's runtime directory. To keep the terminal
UI, set `tern_native = false` in the config, or `SAND_TERN_NATIVE=0` (or
`TERN_TSP=0`) for one run; `SAND_TERN_NATIVE=1` turns it back on over the
config. `--native` and `--no-native` do the same for one run and win over both
the config and `SAND_TERN_NATIVE`; `--native` still needs Tern and opens the
terminal UI (with a warning) elsewhere.

`--install-acp tern` adds a custom agent `sand-<harness>` to Tern's
`settings.json` (`$TERN_CONFIG_DIR` if set) and lists it in `own_tools`, so
the agent uses its own file and terminal tools, which run inside the sandbox,
rather than Tern's, which would run on the host.

When sand runs in a Tern pane but does not draw the session itself (the
terminal UI, or ACP), its questions (a host to allow, a directory to mount, a
pane to read) come up in Tern too: a card at the top of sand's own pane, over
the agent's UI, which stays in sight and usable around it. The card says what
is asked and by which sandbox, with any command as code and the agent's
reason; a long one folds to three lines with a button for the rest. Deny and
Allow answer it; minimize shrinks it to a pulsing icon at the pane's top
right, which brings it back. A session sand draws
natively asks in a card in its own transcript instead.

The card is a surface sand writes into its pane; sand never reads the pane's
input, which stays the agent's. Its buttons are links carrying a secret
token for that one question, which a small Tern plugin, `sand`, answers:
sand installs it into Tern's plugins folder (and updates it) the first time
it asks, and the plugin writes the answer beside sand's request, in a folder
of the host's own. In Claude Code's own UI the mod sends a blocked host or a
mount the agent asks for straight to the card, rather than offering it in a
row above the prompt first; sbx approvals with options of their own keep
their row. When the card cannot be drawn, the system dialog asks instead;
`SAND_TERN_DIALOG=0` always uses the system dialog.

#### Notifications in Tern

Tern sees only sand running in the pane, so sand tells it what the session
is doing with Tern's program status reports (OSC 7501). An open card, such as
a newer image to download, a host to allow or a directory to mount, reports
the pane as waiting for you. So does Claude Code (or OpenCode) waiting on a
permission prompt, a question or a dialog, which the `sand` mod reports from
inside the sandbox. A session at work shows as working, and a finished turn as done.
Waiting panes go to Tern's needs-attention inbox, and while Tern is in the
background they raise a system notification, as Settings › Agents ›
Notifications says (Needs attention, Turn finished). When several sessions
share a sandbox, each reports to its own pane. Once a pane reports, Tern
asks before closing it only while it is working or waiting, so closing an idle
session no longer asks. `SAND_PROGRAM_STATUS=0` turns the reports off. Other
terminals get Claude Code's own notifications, as sand passes it the
terminal's variables.

### Reading output and Tern panes

The agent gets `host_capture` (from the mod in Claude Code's or OpenCode's own UI and from
sand's MCP server in Codex or native chat) to read output from a background host command
started by `host_run` (e.g. `id: "run-1"`) or from a pane of your Tern window
(using its numeric id). When sand runs in Tern, `tern_ls` lists the panes of
that Tern window (id, title, session, program and directory), tab by tab as they
are laid out: each split (side by side or one above the other, and how it
divides), each pane's size in cells, which panes float over which, and which
ones `host_run` opened and can place new panes beside.
So that a long log does not fill the agent's context, only the lines it asks
for come back: `lines` of the last ones (200 by default for background runs and
Tern scrollback), ending `offset` lines before the last to page back, under a
note on which lines they are and how many there are (at most 256 KiB either
way). Neither `tern` nor Tern's socket is in the sandbox: the request goes
through the bridge directory, and sand runs `tern ls` or `tern capture` on the
host. Listing is not asked about, as it shows names and layout alone. Reading a
pane you opened yourself is asked about once per pane for the session; commands
and panes started by `host_run` are readable without a second question. A
declined pane is not asked about again for a moment, panes are named by id alone
(never a title or program, which could match another pane than the question
showed), and captured text is kept out of `network-prompts.log`. Outside Tern,
`tern_ls` and numeric pane captures say so while `host_capture` still reads
background host runs.

With native drawing turned off, in a Tern pane that opens agent commands as
ACP chats (Settings › Agents), `sand <harness>` then sets the sandbox up as usual and opens the session in
Tern's chat (`tern acp sand-<harness>`) instead of the agent's terminal UI.
Tern starts `sand <harness> --acp` in the current directory, which keeps the
sandbox's mounts and MCP servers; while the chat is open, the first `sand`
holds a handoff lock (`locks/<sandbox>.handoff` in sand's data directory), so
the ACP session skips the setup it has just done and starts the agent right
away. With `--name`, `--worktree`, `--scratch`,
`--dedicated-scratch`, a primary workspace other than the current directory,
or agent arguments, the terminal UI opens instead. To always get the terminal
UI, add the agent's id to `agents.keep_tui` in Tern's settings.


### Running commands on the host

`host_run` lets the agent propose a command that cannot run in the sandbox,
such as `docker compose logs`, local servers or tools only installed on the
host. Each command is asked about on the host, showing it whole with its
directory and the agent's reason; nothing is remembered between commands.

By default, approving runs the command directly in the background on your
computer (no terminal pane needed, so it works in any terminal). `host_run`
waits up to `wait` seconds (default 5, max 30, or `0` to return immediately)
without blocking other host prompts: if the command finishes in time, its exit
status and output (last 200 lines) come back directly in the tool result; if it
is still running, the tool returns its run id (e.g. `run-1`) and any output so
far so the agent can read more later with `host_capture`. Commands still
running when the session ends are stopped, with what they started, and their
output is removed. The agent can stop one sooner with `host_stop` and its run
id, which needs no question; its output stays readable. A command run in a Tern
pane stops when you close the pane.

On Tern, the permission card also offers **Run in pane**, which opens the
command in a Tern pane instead (using optional `layout`, `beside`, and `corner`
hints from the agent, and reusing an idle float the agent opened over the same
pane). Once a pane's command ends, your login shell stays open in the pane so
you can inspect what it did and continue there; the pane closes when you exit
that shell.

The directory defaults to the primary workspace; `~/…` and paths relative to
the workspace work as for mounts. A command must be one line of at most 300
characters, without control, invisible or direction-changing characters, so
that nothing in it can hide from the prompt; anything else is refused without
asking. A declined command is not asked about again for a moment.

#### Approving host actions without asking

The card asking to run a command or read a Tern pane has an **Allow all**
button next to Allow (or Run): it allows this action and approves the ones
after it without asking, so that `host_run` commands run in the background and
panes are read with no question. In the terminal UI a bolt icon then appears
at the top right of sand's pane and stays for the rest of the session: click it
to ask first again, and again to go back to approving. On the native surface
the toggle is always under the input, beside the permission mode picker: a
shield while host actions ask first, a bolt while they are approved, so you can
also turn approving on there before any Allow all. Only you can choose either; the agent cannot reach them. Mounts and
network access still ask. It starts off in every session and turns off when
the session ends, and a pane read while it was on is asked about again once it
is off. Outside Tern, the system dialog has no Allow all.

A card asking to run a command in Tern also has **Allow all in pane**: the same,
except this command and the ones after it open in a Tern pane (as with **Run in
pane**, using the agent's `layout`, `beside` and `corner` hints) instead of the
background. Panes are still read without asking. Turning the bolt icon off and
on again keeps commands in panes; to switch, turn it off and pick the other
button on the next card.

The agent is told (in Claude Code's or OpenCode's system prompt from the mod, or in the MCP
server's instructions in Codex or native chat) to use `host_run` and `host_capture` when
something it needs is not in the sandbox, and in Tern also about `tern_ls` and
Tern panes.
## Host daemon

`sandd` is a small process on the host that sand's sessions share, one per
data directory. It is the only thing on the host that reads what the agents
file in their sandboxes' request directories and writes the answers back. It
hands each request to the session it belongs to, tells each session what its
agent is doing and which session is its sandbox's primary, lists sbx's pending
network approvals once per sandbox, asks for the subscription limits once for
everyone, and keeps the status line's MCP servers fresh.

Nobody installs or starts it: the first session that needs it starts it from
the same executable, detached from the terminal, and it ends on its own five
minutes after its last session. It keeps nothing that matters only in memory:
sessions say who they are again when they reconnect and send their answers
until they are written, and requests wait in their files. So it can end at any
moment without losing anything, and the next session to need it starts it again.

```console
$ sand daemon status       # version, pid, socket, log, and the sessions attached
$ sand daemon restart      # switch to this sand's daemon; sessions carry on
$ sand daemon stop         # end it; sessions start it again when they need it
$ sand daemon start
```

Upgrades need nothing: a daemon whose executable is replaced hands over to the
new one, a daemon a newer sand connects to steps aside for it, and the newest
sand that has connected is the one the next daemon runs. Sessions reconnect
within a moment and carry on, even across a protocol change in the old
direction; a daemon that no longer speaks an old session's protocol says so in
that session, which keeps running without it.

On Linux and macOS it listens on a Unix socket in a directory only you can
enter (`run/` in the data directory, 0700, the socket 0600), and each side
checks with the kernel that the other runs as you, so another user can neither
connect nor stand in for it. A socket file cannot be reached over the network,
so not from a sandbox, whose only way out is sbx's proxy. On Windows it listens
on the loopback interface and admits only a client that shows the random secret
it keeps in your data directory. Everything a session says is checked before it
names a file, and its log is `run/sandd.log`.

## Configuration

`sand` reads `config.toml` from the platform config directory
(`~/.config/sand` on Linux, `~/Library/Application Support/sand` on macOS,
`%APPDATA%\sand` on Windows), or from `$SAND_CONFIG`. Everything is optional.
`sand --open-config` opens the file in `$VISUAL` or `$EDITOR` (creating it with
commented examples if there is none) and checks it when the editor closes.

```toml
default_harness = "codex"
nightly = true                       # use nightly harness images (see Templates)
nightly_updates = "auto"             # download newer nightly images without asking ("ask" is the default, "off")
tern_native = false                  # keep the agent's terminal UI in Tern
usage_limits = false                 # disable subscription quota requests (see Tern)
attach = "shell"                     # open a shell in the sandbox instead of the agent ("harness" is the default)
sandbox_home = "/home/agent"         # the agent user's home in sandboxes (the default)

# Change a built-in harness…
[harness.claude]
template = "rust"
exclude = ["node_modules"]           # names never copied, in addition to credentials
overlay = { model = "opus" }         # merged over the built-in settings overlay

# …or describe a new one.
[harness.aider]
agent = "shell"                      # sbx agent or kit to run
host_config_dir = "~/.aider"
sandbox_config_dir = ".aider"        # relative to the sandbox home
copy = ["conf.yml", "prompts"]
history = [".aider/history"]         # relative to the sandbox home
bypass_args = ["--yes-always"]
acp_command = ["aider", "--acp"]
api_check_url = "https://api.openai.com/v1/models"

[mcp.linear]
url = "https://mcp.linear.app/mcp"

[mcp.local]                          # `url` or `command`, not both; registered with `sbx mcp add`
command = "npx"
args = ["-y", "some-mcp-server"]
```

All harness keys: `agent`, `host_config_dir`, `sandbox_config_dir`, `copy`,
`extra_copy`, `exclude`, `settings_files`, `settings_format`, `strip_keys`,
`overlay`, `history`, `bypass_args`, `prompt_args`, `statusline`, `acp_command`,
`api_check_url`, `template`, `nightly`, `import_skills`, `network_prompts`,
`acp_tools`, `secret_keys`,
`attach` (overrides the top-level one for that harness), `auth`, `vertex_overlay`, `vertex_token_env`.

State lives in the platform data directory (`~/.local/share/sand`,
`~/Library/Application Support/sand`, `%LOCALAPPDATA%\sand`), or
`$SAND_DATA_DIR`: per-sandbox state, history and session worktrees, the shared
scratch directory, session locks, and the host daemon's socket and log
(`run/`).

Environment variables:

| Variable | Effect |
| --- | --- |
| `SAND_CONFIG` | Path of the config file. |
| `SAND_DATA_DIR` | Where sand keeps its state. |
| `SAND_SBX` | The `sbx` binary to run. |
| `SAND_REGISTRY` | Base URL of the registry nightly images are looked up in and downloaded from (a mirror). |
| `SAND_UPDATE_DELAY` | Seconds a session waits before it first looks for a newer nightly image (default 20). |
| `SAND_TERN_NATIVE` | `0` or `1`: draw sessions natively in Tern or not, over `tern_native`; `--native` and `--no-native` win. `TERN_TSP=0` turns it off too. |
| `SAND_CONFIRM` | A command that replaces the native dialog that confirms a mount, an allowed host or a pane to read: it is run with the question as its last argument, and exit status 0 approves. |
| `SAND_TERN_DIALOG` | `0`: in a Tern pane, ask in the system dialog rather than in sand's card (and leave Tern's plugins alone). |
| `SAND_PROGRAM_STATUS` | `0`: in a Tern pane, do not report the session's status (working, waiting for you, done) to Tern, which raises its notifications by it. |
| `SAND_TERN` | The `tern` command sand runs on the host for the agent's pane requests and its dialogs (default `tern`). |
| `SAND_DAEMON_IDLE_SECS` | How long sandd stays without sessions before it ends (default 300). |
| `SAND_VERSION`, `SAND_INSTALL_DIR` | Read by the install scripts only. |

## Development

```console
$ cargo build
$ cargo test                  # unit tests, and end-to-end tests against tests/fake_sbx.sh
$ cargo clippy --all-targets
$ cargo fmt --all
```

### Preview notifications

Run `cargo run -- demo` in Tern to open a simulated chat. It uses the native
Sand renderer without starting a sandbox or contacting an agent. Press a
number to reset the scene, or Esc to exit. Dismiss buttons work. Approval
buttons are inert, so the example command never runs.

| Key | Scene |
| --- | --- |
| 0 | Chat without a notification |
| 1 | Usage limit (initial scene) |
| 2 | Clipboard warning |
| 3 | Completion while the pane was hidden |
| 4 | Blocked network host |
| 5 | Host command approval |
| 6 | Usage limit with a paused queue |
| 7 | Long model error that wraps |
| 8 | Subagents at work, done and failed |

Use `cargo run -- demo --startup` for startup questions. Press 1 for a mount
conflict, 2 for an unmanaged sandbox, 3 for keeping history, 4 for sign-in,
5 for recreation after sign-in, 6 for a missing sandbox, or 7 for a failed
startup with diagnostic output. In this preview the number keys switch
scenes and Esc exits. The buttons never submit a choice.

On Linux or macOS with Tern on your PATH, run the following from the checkout.

```console
$ python3 scripts/notifications.py
$ python3 scripts/notifications.py --video
$ python3 scripts/notifications.py --startup
```

The first command captures all eight scenes at two widths in both themes and
checks the edges and gaps against Tern's layout JSON. The second records a
dark theme tour using ffmpeg. The third captures and checks the seven startup
scenes at both widths in both themes. Each uses a separate headless
Tern session and writes to `target/notifications/serve/`.

### Tests and integrations

The end-to-end tests (`tests/e2e.rs`, Unix only) run the real `sand` binary
against a fake `sbx` that records every command, and check the sequence of `sbx`
calls. They need neither Docker nor a signed-in `sbx`. CI (`.github/workflows`)
runs format, clippy with warnings denied, build and test on Linux, macOS and
Windows; a published release builds and attaches the executables.

The Claude Code mod that `sand` ships into sandboxes lives in
`assets/claude-mod/sand`, and the MCP server that gives Codex and ACP agents
`request_mount`, `tern_ls`, `host_capture`, `host_run` and `host_stop` in `assets/mcp/sand.mjs`; both
are compiled into the binary. The mod's Tern tools run that server's
`call` mode (`node sand.mjs call <tool> <arguments>`), since a hook may not
wait minutes for the answer. The Tern plugin that answers sand's cards is in
`assets/tern-plugin`; `tern plugin link assets/tern-plugin` runs it from the
checkout while developing (bump its `version` with every change, as sand
installs its own copy over any other version). Run the mod's tests with
`claude plugin test assets/claude-mod/sand`.
