# AGENTS.md

## Tern Terminal and the Tern SDK

Check the upstream repository before guessing how a feature works or
saying it cannot be done.

- [Tern Terminal](https://github.com/stencil-hq/tern) implements rendering,
  input, wire handling, the CLI, settings and plugins. Match the user's
  `tern --version` to a release tag when available. Use `main` for new work.
- The Tern SDK lives in the same repository under `sdk/` and defines the
  Rust API sand uses in `src/native/` (crate `sdk/rust`). Read the commit
  after `#` in the `tern-sdk` source in `Cargo.lock`. The branch in
  `Cargo.toml` tracks `main`, so the locked SDK commit can differ from the
  Tern release the user runs.

Clone outside sand if the sources are missing. A shallow clone may need a
separate fetch of the desired tag or commit.

```sh
git clone --depth 1 https://github.com/stencil-hq/tern /tmp/tern
```

### Tern Terminal source map

- For native UI, follow the SDK prop into `app/tern-surface/src/kinds/`,
  then check `app/tern-surface/tests/` and `app/tern-surface/styles/`.
  Composer layout lives in `app/tern-surface/src/view/composer.rs`.
  Check `app/tern-surface/src/icons.rs` for name resolution and
  `app/tern-icons/svg/` for the actual artwork.
- For TSP, start with `lib/term/src/screen/surface.rs` and
  `lib/term/src/surface/`. See `app/tern/src/view/surface.rs` for events
  sent back to programs and `lib/term/src/screen/osc.rs` for OSC 7 and 7501.
- For `src/tern.rs`, check `app/tern/src/settings/agents.rs`,
  `app/tern/src/settings/shell.rs` and `app/tern/src/acp/mod.rs`.
  For ACP tool identities, see `app/tern-acpchat/src/model.rs`.
- For `src/panes.rs` and `assets/tern-plugin/`, check the listing types in
  `app/tern/src/daemon/script.rs`, split axes in `app/tern/src/layout.rs`,
  and plugin APIs in `app/tern-plugins/types/tern.d.luau` and
  `app/tern/src/plugins/cx/`.

### Tern SDK source map

Paths are relative to `sdk/` in the Tern repository.

- `rust/src/ui/mod.rs`: node builders and their props (`select`, `tool`,
  `effort`, `editor`, …).
- `rust/src/ui/node.rs`: event handlers (`on_change`, `on_toggle`,
  `on_edit`, …).
- `rust/src/ui/data.rs`: data types such as `SelectOption`.
- `rust/src/ui/icon.rs`: SDK icon names. App icons, aliases and newer names
  use `Icon::Other`.
- `rust/src/ui/types.rs`: enums such as `EffortLevel`.
- `rust/src/wire.rs`, `rust/src/keys.rs`, `rust/src/session.rs`: events,
  keys, focus and rendering.
- `typescript/src/props.ts` and `go/tern/ui/*.go`: often the fullest
  description of a prop's behaviour; read them when the Rust doc is short.
- `python/README.md`: an overview of every kind.

### Integration details checked against Tern v1.0.1 (5803524)

- A searchable `select` keeps keyboard focus where it was. The program
  handles keys, filters options and supplies `query`, `active` and `open`.
  Tern also toggles locally and reports changes. See `ControlledSelect` in
  `lib/kit/src/components/select.rs` and `app/tern-surface/tests/select.rs`.
- `SelectOption.icon` resolves a named icon or `provider:<id>`. The effort
  ring is a separate `effort` node. Editor offsets count UTF-16 code units.
  The per-blob limit is 16 MiB (`MAX_BLOB` in `lib/term/src/surface/mod.rs`).
- OSC 7 supplies the workspace directory. `Session::shows_checkout` in
  `app/tern/src/session.rs` requires an `omp.*` surface. The `sand.session`
  surface needs its own Git probes unless Tern signals `checkout.shown`
  for the workspace. Setting `composerPart` alone does not enable checkout.
- Keep sand's custom agents in `agents.own_tools` so Tern withholds its
  host filesystem and terminal tools. For MCP calls, check `meta_name` and
  `mcp_name` before relying on a display title like `<server>: <tool>`.
  Adapters can provide `mcp__<server>__<tool>` in metadata or `name`, or
  identify the server and tool in `rawInput`.

## Tests

Every feature that can be tested end to end (UI, prompts, commands, the
daemon and so on) needs an end-to-end test in the same change. If it works both
on the native surface and without it, test both:

- Native surface: `tests/native.rs`, with `Session` from
  `tests/common/tern.rs`. Use `tests/headless.rs` for what only the real Tern
  can show, such as layout, clicks and keys.
- Without it: `tests/e2e.rs`. Use `Terminal` from `tests/common/terminal.rs`
  for what a person sees and types in a plain terminal, and `Env::ok` or
  `Env::fails` for runs without a terminal.

Cover each answer a person can give to a prompt, including declining it. If
something cannot be tested end to end, say why in the pull request.

## Commits

Use the [Conventional Commits](https://www.conventionalcommits.org/) convention for every commit message:

- Format: `<type>(<optional scope>): <description>`
- Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
- Write the description in the imperative mood, lowercase, with no trailing period.
- Mark breaking changes with `!` after the type/scope (e.g. `feat(api)!: drop v1 endpoints`) or a `BREAKING CHANGE:` footer.
- Use the body to explain what and why when the change is not obvious.
