# sand

One command to run an AI coding agent inside a
[Docker Sandbox](https://docs.docker.com/ai/sandboxes/). `sand` wraps `sbx`, so
you don't have to manage sandboxes by hand.

```console
$ sand claude . ../shared-lib:ro ../docs:rw
```

![sand starting an agent in a sandbox](demo.webp)

On top of `sbx run`, you get:

- one command per project: the sandbox is found or created, with the mounts and
  MCP servers you ask for;
- your harness configuration (settings, instructions, commands, agents,
  plugins, hooks, skills) copied in on every launch;
- conversation history that survives rebuilds and `sbx rm`, and can be
  [continued in another harness](#continuing-a-session-in-another-harness);
- [network access, mounts and host commands](#network-and-host-access) you can
  grant while the agent works;
- a status line with the sandbox, branch, API and MCP state and your limits;
- a native interface in [Tern](#tern), and ACP for [editors](#editors).

`sand` is pre-1.0: flags, config keys and on-disk state can still change between
releases.

## Install

You need the `sbx` CLI; `sand` does not install or update it. If you are not
signed in, `sand` runs `sbx login` for you when it has a terminal.

Linux (x86-64, arm64) and macOS (Apple silicon), installs to `~/.local/bin`:

```console
$ curl -fsSL https://raw.githubusercontent.com/insertt/sand/main/install.sh | sh
```

Windows (x86-64), installs to `%LOCALAPPDATA%\Programs\sand` and adds it to your
`PATH`:

```console
PS> irm https://raw.githubusercontent.com/insertt/sand/main/install.ps1 | iex
```

The scripts download a
[release](https://github.com/insertt/sand/releases) and verify its checksum. Run
one again to upgrade. `SAND_VERSION` (for example `v0.1.0`) picks a release and
`SAND_INSTALL_DIR` the destination. To build from source with a recent stable
Rust, run `cargo install --locked --path .`.

If an `sbx` update requires a daemon restart, `sand` asks first, because
restarting stops **all running sandboxes**. Without a terminal, run
`sbx daemon restart` yourself and retry.

## Usage

```text
sand [HARNESS] [MOUNT...] [FLAGS] [-- AGENT_ARGS...]
```

`HARNESS` is `claude`, `codex`, another sbx agent, or one you define in the
[config file](#configuration). The default is `default_harness`, or `claude`.
Each `MOUNT` is a directory with an optional `:ro` or `:rw` suffix (read-write
by default). The first is the primary workspace; with none, it is the current
directory.

| Flag | Effect |
| --- | --- |
| `--mcp a,b` | Expose these [MCP servers](#mcp-servers). |
| `--resume` | Attach to the existing sandbox, adding any new mounts and MCP servers without asking. Fails if there is no sandbox. |
| `--from SESSION` | [Continue a session](#continuing-a-session-in-another-harness) of another harness. |
| `--worktree[=NAME]` | Work in a [git worktree](#several-sessions-per-sandbox) of its own. |
| `--recreate` | Rebuild the sandbox, asking what to keep. |
| `--force-recreate` | Rebuild the sandbox from the command line alone, without asking. Drops history. |
| `--no-attach` | Set up and start the sandbox, but don't open the agent. |
| `--shell`, `--no-shell` | Open a login shell in the sandbox instead of the agent, or the reverse of `attach = "shell"`. |
| `--scratch` | No project: use a persistent scratch directory shared by all harnesses. |
| `--dedicated-scratch` | No project: a throwaway sandbox, removed when the agent exits. |
| `--name NAME` | Sandbox name. Default: `<harness>-<directory>`. |
| `--template T` | Create the sandbox from a [template](#templates). |
| `--on-conflict replace\|merge\|abort` | Answer the [existing sandbox](#when-the-sandbox-already-exists) question up front. |
| `--native`, `--no-native` | Draw the session in [Tern](#tern), or open the agent's terminal UI. |
| `--acp` | Speak ACP on stdio (see [Editors](#editors)). |
| `--install-acp zed\|jetbrains\|tern` | Register `sand` in an editor or terminal, then exit. |
| `--open-config` | Open the config file in your editor, then exit. |
| `-v`, `--verbose` | Show every `sbx` command and its output. |

| Command | Effect |
| --- | --- |
| `sand status [HARNESS] [DIR]` | What sand knows about a sandbox, with live checks. `--json` for scripts, `--no-probe` to skip the checks. Alias: `describe`. |
| `sand allow [HARNESS] [DIR]` | Allow [blocked hosts](#blocked-hosts). |
| `sand mount [HARNESS] DIR[:ro\|:rw]...` | Add [mounts](#adding-mounts-later) to an existing sandbox. |
| `sand umount [HARNESS] DIR...` | Remove them. |
| `sand sessions [HARNESS] [DIR]` | List a directory's Claude Code and Codex sessions (`--all`: every directory). |
| `sand worktree ls [HARNESS] [DIR]` | List the sandbox's worktrees. |
| `sand worktree rm NAME [HARNESS] [DIR]` | Remove a worktree. `--force` if it holds unsaved work. |
| `sand template build\|save\|ls\|rm` | Manage [templates](#templates). |
| `sand daemon status\|start\|stop\|restart` | Control the [host daemon](#host-daemon). |

### When the sandbox already exists

If the mounts, MCP servers or template you ask for differ from the sandbox's,
`sand` shows both and asks:

- **Replace**: match the command exactly. Extra mounts change in place; a new
  primary workspace, template or a removed MCP server recreates the sandbox,
  keeping history.
- **Merge**: keep what is there and add what is missing.
- **Abort**: change nothing.

Adding MCP servers is never a conflict. Without a terminal, pass
`--on-conflict`; `--acp` merges.

`--recreate` rebuilds the sandbox, and first asks which of the history, extra
mounts and MCP servers not on the command line to keep (all by default). It
needs a terminal or Tern. `--force-recreate` asks nothing and keeps only what
the command line names.

### Adding mounts later

This works while an agent is running:

```console
$ sand mount ../shared-lib:ro      # the agent sees it right away
$ sand umount ../shared-lib
```

Mounting a directory again with another mode remounts it. The primary workspace
cannot be changed this way.

You can also ask the agent ("mount ~/notes read-only", "mount ../shared-lib:rw"),
or type `/mount <dir>[:ro|:rw]` in Claude Code. You confirm the path and mode on
the host before anything is mounted. The agent cannot ask for a directory inside
a read-write mount of its sandbox; use `sand mount` for that.

### Several sessions per sandbox

Several sessions, from terminals or editors, can share one sandbox. Each
request an agent files (a mount, a host, a command) is shown in the session that
filed it. This only routes questions; agents in one sandbox are not isolated
from each other.

While other sessions are attached, `--recreate` and `--force-recreate` fail.
Sessions started with plain `sbx run` are not detected.

By default all sessions edit the same checkout. `--worktree` gives one its own:

```console
$ sand claude --worktree               # on a new branch such as brave-otter
$ sand claude --worktree=fix/login     # on fix/login, made at HEAD if missing
```

Worktrees live in sand's data directory, outside the repository, and you can
open them on the host. When the session ends, a worktree with nothing to lose is
removed; otherwise it is kept until you run `sand worktree rm NAME`. Open the
sandbox on the repository's top directory. `--worktree` does not work with
`--acp` or Tern's agent chat.

### Reopening a conversation in Tern

Run `sand open 0199a3f2` from any directory with a unique ID prefix from
`sand sessions --all`. To reopen the latest eligible sandbox conversation in this
directory, run `sand open --last`. Sand follows harness switches and asks
the original agent to resume the conversation in its existing sandbox. This
requires a native Tern pane, a saved primary workspace matching the session,
and an agent that supports resuming. For legacy or terminal handoffs and
conversations whose sandbox is gone, use `--from`
to continue from the transcript.

Inside a native chat, `/sessions all` searches saved conversations across
projects by title, directory, ID, sandbox, harness, model or recorded branch.
Press Enter to open one in a split beside the current chat. In the project's
`/sessions` picker, Ctrl+Enter also opens a saved sandbox session beside you.
Enter resumes in place and Tab continues another harness's session here.

### Continuing a session in another harness

```console
$ sand sessions                      # this directory's sessions
claude 1ec6ca16  2026-12-21 11:22 UTC  Shared transcripts across harnesses  [sandbox claude-sand]
codex  0199a3f2  2026-12-21 10:05 UTC  Fix the login flow  [sandbox codex-sand]
$ sand claude --from codex           # the latest Codex session
$ sand claude --from codex:0199a3f2  # a specific one (an id prefix is enough)
$ sand codex --from 1ec6ca16         # the other way round
```

This covers sessions kept by sand and those in `~/.claude/projects` and
`~/.codex/sessions` on the host, including subdirectories. The new agent gets a
read-only Markdown transcript in `~/.sand/transcripts/`, with messages and
shortened tool calls but no private reasoning.

`--from` does not work with `--acp`, `--no-attach`, `--shell` or agent
arguments. A custom harness needs `prompt_args` (for example `["--prompt"]`, or
`[]` for a positional prompt). In Tern, you can also
[switch models in place](#tern).

## What sand sets up

**Bypass permissions.** Every session runs in the harness's bypass mode. The
sandbox is the boundary.

**Host configuration.** Every launch copies your user-level settings, global
instructions, commands, agents, plugins and hooks into the sandbox. Host
settings override the sandbox's, sand's own override both, and absolute paths
are rewritten. Files you delete on the host are removed from the sandbox too.

**Skills** are shared through sbx's
[skills store](https://docs.docker.com/ai/sandboxes/workflows/agent-skills/):
`sand` imports yours on every launch (`import_skills = false` turns that off).

**Instructions.** `sand` replaces the long `CLAUDE.md` that `sbx` writes next to
the workspace with [a shorter one](assets/sandbox-instructions.md). A file you
wrote is left alone.

**Not copied:**

- credential files (`.credentials.json`, `auth.json`);
- `env` entries in settings whose names look like credentials;
- any setting named in `secret_keys`;
- MCP servers from your host configuration (use `--mcp`).

**History** is stored on the host, under sand's data directory, so it survives
`--recreate` and `sbx rm`.

**Status.** Claude Code gets a status line:

```text
📦 claude-myproject │ ⎇ main │ Subscription ✓ │ MCP atlassian ✓ gitlab ⚠ auth
🤖 Opus 5.5 │ $1.23 │ ctx ████░░░░░░ 42% │ 5h 23% │ 7d 41%
```

Codex's built-in status line shows the model, branch, context and limits (change
the items with `overlay = { tui = { status_line = [...] } }`). `sand` prints the
sandbox, API and MCP state as a banner before Codex starts.

| Harness | Config copied from | History kept | ACP command |
| --- | --- | --- | --- |
| `claude` | `~/.claude` | `projects`, `todos`, `file-history` | `npx -y @agentclientprotocol/claude-agent-acp` |
| `codex` | `~/.codex` | `sessions` | `npx -y @agentclientprotocol/codex-acp` |

Other sbx agents run too, with less set up for them, and you can
[define your own](#configuration).

## Authentication

By default the agent uses the credentials `sbx` has for it (`sbx secret set`, or
the sign-in `sbx` offers).

### Vertex AI

To run Claude Code on Google Vertex AI:

```toml
# config.toml
[vertex]
project = "my-gcp-project"
region = "global"                    # default

[harness.claude]
auth = "vertex"
```

Sign in on the host with `gcloud auth login`, and allow the host:
`sand allow claude --host aiplatform.googleapis.com:443`.

The access token never enters the sandbox. `sbx` fetches and refreshes it on the
host, and its proxy swaps it in for a placeholder on requests to Vertex AI.
Other settings, such as model overrides, go in `overlay = { env = { ... } }`.

| `[vertex]` key | Default | |
| --- | --- | --- |
| `project` | required | Google Cloud project ID |
| `region` | `global` | Vertex AI region |
| `hosts` | from the region | Hosts that receive the token |
| `token_command` | `gcloud auth print-access-token` | Host command that prints a token. Use absolute paths for helpers. |
| `refresh` | `45m` | How long a token is kept, or `on-demand` |

Other harnesses that read a bearer token from settings or the environment can be
wired up with `vertex_overlay` (settings merged in when `auth = "vertex"`, with
`{project}`, `{region}`, `{host}` and `{token}` filled in) and
`vertex_token_env`.

## Network and host access

### Blocked hosts

The sandbox rejects hosts that are not on an allow list. From another terminal:

```console
$ sand allow claude                      # choose from the blocked hosts
$ sand allow claude --list               # only print them
$ sand allow claude --host zed.dev:443   # allow one without asking
```

Rules apply to that sandbox only, unless you pass `--global`. Ask the agent to
retry afterwards. Deny rules take precedence over allow rules.

### Asking from inside the session

**Claude Code** gets a small `sand` mod. When a host is blocked, it sends a
desktop notification and shows a row above the prompt, where you can allow or
dismiss it. When you allow it, the agent is told to retry.

**Codex** gets `request_mount` and the host tools from a local `sand` MCP
server. sbx's own network approvals are asked about in a system dialog or Tern
card.

Either way, the agent can only file a request. You confirm it in a dialog on the
host (or a card in Tern) that the agent cannot answer. A host is only offered if
`sbx` logged it as blocked, but an agent can try to reach any host, so **read the
name before you allow it**. Requests are logged in `network-prompts.log` in the
sandbox's data directory. Keep that data directory out of your mounts.

`network_prompts = false` under `[harness.<name>]` turns this off (for a custom
harness it is off unless set to `true`). `acp_tools = false` removes the tools
from ACP sessions, including Tern's native chat.

### Running commands on the host

With `host_run`, the agent can propose a command that needs your machine, such
as `docker compose logs`. You see the whole command, its directory and the
reason, and approve each one. It runs in the background, or in a Tern pane if
you choose **Run in pane**. The agent reads output with `host_capture` and stops
a background command with `host_stop`. Background commands are stopped when the
session ends.

A command must be a single line of at most 300 characters with no control or
invisible characters.

In Tern, the agent can also list your window's panes (`tern_ls`) and read one
(`host_capture`). Listing needs no approval; reading a pane you opened is asked
once per pane.

In Tern, Sand's MCP server also offers `tern_browser_open`,
`tern_browser_snapshot`, `tern_browser_act`, `tern_browser_screenshot` and
`tern_browser_close`. They work on HTTP(S) previews the session opened over
its own pane. Tern's browser data setting for agent pages applies. You approve
each operation, including reading a page or sharing a screenshot, even with
**Allow all** enabled. For a click or a fill, the card names the element as
the page does, so read that name as the page's claim. A screenshot or page snapshot can contain private data.
These tools require Tern dialogs and a Tern build with browser automation.

**Allow all**, on a card in Tern, approves later host commands and pane reads
without asking, for the rest of the session (**Allow all in pane** also runs the
commands in panes). Click the bolt icon to turn it off. Mounts and network
access still ask.

## MCP servers

Register a server once with `sbx mcp add`, or under `[mcp.<name>]` in the config
file, and pass its name to `--mcp`. A sandbox created with `--mcp` gets exactly
those servers; one created without it can discover registered servers through
the gateway.

Before starting, `sand` runs `sbx mcp auth` for servers with missing or expired
credentials. Without a terminal it prints the command instead, and `--acp` skips
the check.

## Templates

A template is an image with your tooling installed:

```toml
# config.toml
[templates.rust]
dockerfile = "~/sand/rust.Dockerfile"
context = "~/sand"                      # default: the Dockerfile's directory
build_args = { RUST_VERSION = "1.90" }

[templates.corp]
image = "ghcr.io/acme/agent-image:3"
```

```console
$ sand template build rust             # also happens on first use
$ sand template save claude-proj tuned # or snapshot a sandbox you set up by hand
$ sand claude --template rust
```

Base a Dockerfile on the harness's sbx image, for example
`FROM docker/sandbox-templates:claude-code`. `template = "rust"` under
`[harness.<name>]` makes it the default.

### Nightly images

The agent CLI in sbx's local image can be weeks old. To use the image rebuilt
nightly with the latest release:

```toml
# config.toml
nightly = true               # every harness…
nightly_updates = "ask"      # or "auto", or "off"

[harness.codex]
nightly = false              # …except this one
```

A template takes precedence. While the agent runs, `sand` checks for a newer
build and, per `nightly_updates`, asks before downloading it (`ask`), downloads
it in the background (`auto`), or does nothing (`off`). It then offers to
restart on the new image: mounts, MCP servers and history are kept, but anything
you installed by hand is lost.

## Editors

```console
$ sand claude --install-acp zed
$ sand codex --install-acp jetbrains
$ sand claude --install-acp tern
```

This adds an agent entry that runs `sand <harness> --acp`, backing up the
previous file. The first start of a new sandbox can be slow enough for the
editor to time out; if so, run `sand <harness>` in the project once.

## Tern

In a [Tern](https://docs.stencil.so/tern/) pane, `sand <harness>` draws the whole
session natively: streamed replies, tool cards with diffs, permission prompts,
subagents, image previews and approval cards. This is the newest part of `sand`
and changes the most. To use the agent's terminal UI instead, pass
`--no-native` or set `tern_native = false`.

Tern's chat style, work folding and thinking preferences apply to the
conversation. Adjust them in Tern under **Settings › Agents › Chat**.

The basics:

- Enter sends, Shift+Enter adds a line, Esc stops a turn, and Ctrl+C twice
  quits. Messages sent while the agent works are queued. Use ↑ and ↓ on a
  queued message to move it, or the pencil to edit it. Delivery waits until
  you save with Enter or cancel with Esc. Your previous draft then returns.
- `/` completes commands (`/help` lists them, `/resume` picks a past session,
  `/settings` changes sand's defaults) and `@` completes file names.
- Use the pencil on a long paste to edit it in a Tern split. Saving updates
  the draft. Enter asks you to save first while that split is open; press it
  again to send what was last saved. Once you send the message or remove its placeholder, later
  edits in that split no longer update the message.
- Pick the model, reasoning effort and permission mode under the input. You can
  switch between Claude Code and Codex there without losing the conversation;
  each still runs in its own sandbox.
- The box icon opens the sandbox's panel: its state, MCP servers and mounts,
  each marked read-write or read-only. Choose **Open shell** there to open a login
  shell beside the chat in its sandbox and working directory. Exit the
  shell to close the split. **Inspect sandbox** shows the directory, Git,
  host access, mounts, MCP, pending approvals and recent network activity.
  Refresh reads the current sandbox status and connections again. Choose
  **Show last lines** to read the agent's latest stderr output locally.
- **Inspect sandbox › Ports** lists published ports and TCP listeners. Run
  the displayed publish or unpublish command on the host, then refresh.
  For a server that accepts IPv6 alone, add `/tcp6` to the publish command.
  For an HTTP server published on loopback, **Preview** opens a floating
  Tern browser and **Split right** docks it beside the chat.
- The context bar shows how full the context window is. Click it for a
  breakdown (Claude Code only).
- Right-click the branch and choose **Check GitHub pull request** to show
  the PR number and CI status using the host's GitHub CLI (`gh`). Hover for
  review details, click to open the PR, or right-click to refresh. The
  result clears when the branch or checked-out commit changes.
- Click the cost to see **Quotas** (subscription limits for your accounts) and
  past usage with its cost at API list prices. `usage_limits = false` disables
  the quota requests.

Agent arguments (`-- ...`) always open the terminal UI. With native drawing off,
a Tern pane set to open agent commands as chats (Settings › Agents) shows the
session in Tern's own agent chat; add `sand-<harness>` to `agents.keep_tui` in
Tern's settings to keep the terminal UI.

Sand reports to Tern when it is working, waiting for you or done, so you get
Tern's notifications (`SAND_PROGRAM_STATUS=0` turns that off). Approval cards
are answered by a small Tern plugin that sand installs when first needed; set
`SAND_TERN_DIALOG=0` to use system dialogs instead.
For an agent tool that offers a single one-time allow and deny choice, you can
also answer directly from Tern's notification. For persistent permissions or
other choices, use the list above the input.

## Host daemon

Sessions share `sandd`, a small host process that routes agent requests to the
right session and fetches limits and MCP status. It starts when needed, exits
five minutes after the last session and upgrades itself. When a new session
finds a daemon of an older build, sand asks whether to restart it; open sessions
reconnect. `sand daemon status` shows its socket and log.

## Configuration

`config.toml` lives in `~/.config/sand` on Linux,
`~/Library/Application Support/sand` on macOS and `%APPDATA%\sand` on Windows,
or wherever `$SAND_CONFIG` points. Everything is optional.
`sand --open-config` opens it, creating one with commented examples.

```toml
default_harness = "codex"
nightly = true                       # see Nightly images
nightly_updates = "auto"
tern_native = false                  # keep the agent's terminal UI in Tern
usage_limits = false                 # no subscription quota requests
attach = "shell"                     # open a shell instead of the agent (default: "harness")
sandbox_home = "/home/agent"         # the default

# Change a built-in harness…
[harness.claude]
template = "rust"
exclude = ["node_modules"]           # never copied, in addition to credentials
overlay = { model = "opus" }         # merged over the built-in settings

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

[mcp.local]                          # `url` or `command`, not both
command = "npx"
args = ["-y", "some-mcp-server"]
```

All harness keys: `agent`, `host_config_dir`, `sandbox_config_dir`, `copy`,
`extra_copy`, `exclude`, `settings_files`, `settings_format`, `strip_keys`,
`overlay`, `history`, `bypass_args`, `prompt_args`, `statusline`, `acp_command`,
`api_check_url`, `template`, `nightly`, `import_skills`, `network_prompts`,
`acp_tools`, `secret_keys`, `attach`, `auth`, `vertex_overlay`,
`vertex_token_env`.

State (sandbox records, history, worktrees, scratch, the daemon's socket and
log) lives in `~/.local/share/sand`, `~/Library/Application Support/sand` or
`%LOCALAPPDATA%\sand`, or `$SAND_DATA_DIR`.

| Variable | Effect |
| --- | --- |
| `SAND_CONFIG` | Path of the config file. |
| `SAND_DATA_DIR` | Where sand keeps its state. |
| `SAND_SBX` | The `sbx` binary to run. |
| `SAND_TERN` | The `tern` binary to run (default `tern`). |
| `SAND_TERN_NATIVE` | `0` or `1`: override `tern_native` (`TERN_TSP=0` also disables it). `--native` and `--no-native` win. |
| `SAND_TERN_DIALOG` | `0`: use system dialogs instead of Tern cards. |
| `SAND_PROGRAM_STATUS` | `0`: don't report session status to Tern. |
| `SAND_CONFIRM` | Command that replaces the confirmation dialog. It gets the question as its last argument; exit status 0 approves. |
| `SAND_REGISTRY` | Registry mirror for nightly images. |
| `SAND_UPDATE_DELAY` | Seconds before the first nightly image check (default 20). |
| `SAND_DAEMON_IDLE_SECS` | How long `sandd` idles before exiting (default 300). |
| `SAND_VERSION`, `SAND_INSTALL_DIR` | Used by the install scripts only. |

## Development

```console
$ cargo build
$ cargo test                  # unit and end-to-end tests
$ cargo clippy --all-targets
$ cargo fmt --all
```

The end-to-end tests (Unix only) run `sand` against a fake `sbx`, so they need
neither Docker nor a sign-in:

- `tests/e2e.rs`: the command line, and what `sand` asks of `sbx`.
- `tests/native.rs`: `sand --native`, with a stand-in for Tern and agents the
  test plays.
- `tests/headless.rs`: the same in the real Tern, without a window. Linux only,
  and only when asked for:

  ```console
  $ SAND_E2E_TERN="$(command -v tern)" cargo test --test headless -- --ignored
  ```

CI runs format, clippy, build and test on Linux, macOS and Windows, and the
tests in Tern on Linux. Those keep their screenshots as `tern-screenshots`.

These are compiled into the binary:

- `assets/claude-mod/sand`: the Claude Code mod. Test it with
  `claude plugin test assets/claude-mod/sand`.
- `assets/mcp/sand.mjs`: the MCP server with the mount and host tools.
- `assets/tern-plugin`: the Tern plugin. Run it from the checkout with
  `tern plugin link assets/tern-plugin`, and bump its `version` with every
  change.

To preview the native UI without a sandbox, run `cargo run -- demo` in Tern
(add `--startup` for the startup questions). Number keys switch scenes and Esc
exits. `python3 scripts/notifications.py` captures and checks the scenes in a
headless Tern (`--video` records a tour, `--startup` covers startup).
