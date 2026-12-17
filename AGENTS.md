# AGENTS.md

## Tern Terminal and the Tern SDK

**Source of truth: https://github.com/stencil-hq/tern-sdk**

Use this repository for anything about Tern Terminal and its SDK: which UI
kinds exist, their props and events, icon names, wire messages, and how Tern
draws things. sand's native mode (`src/native/`) is built on it through the
`tern-sdk` crate. Read it before guessing at an API or saying something can't
be done.

- **Which version:** `Cargo.toml` follows the `main` branch. The exact commit
  sand builds against is in `Cargo.lock` (`name = "tern-sdk"`, after `#` in
  `source`). Read that commit when matching sand's behaviour, and `main` for
  what is new.
- **How to read it:** cargo may not be installed (e.g. in a sandbox), so the
  crate source may not be on disk. Clone it outside the repo:
  `git clone --depth 1 https://github.com/stencil-hq/tern-sdk /tmp/tern-sdk`.
- **Where to look:**
  - `rust/src/ui/mod.rs`: node builders and their props (`select`, `tool`,
    `effort`, `editor`, …).
  - `rust/src/ui/node.rs`: event handlers (`on_change`, `on_toggle`,
    `on_edit`, …).
  - `rust/src/ui/data.rs`: data types such as `SelectOption`.
  - `rust/src/ui/icon.rs`: every named icon Tern ships.
  - `rust/src/ui/types.rs`: enums such as `EffortLevel`.
  - `rust/src/wire.rs`, `rust/src/keys.rs`, `rust/src/session.rs`: events,
    keys, focus and rendering.
  - `typescript/src/props.ts` and `go/tern/ui/*.go`: often the fullest
    description of a prop's behaviour; read them when the Rust doc is short.
  - `python/README.md`: an overview of every kind.
- **Things learned from it:**
  - A `select` with `search(true)` is a native combobox, but it never takes
    focus. The program owns `open`, `query`, `active` and the filtering, and
    sends it the typed keys.
  - `SelectOption.icon` takes only a named icon (or `provider:<id>`). There is
    no icon for the effort ring; that ring is the separate `effort` node.
  - The ACP adapter titles MCP tool calls `"<server>: <tool>"` and sends the
    raw `mcp__<server>__<tool>` as `name`.

## Commits

Use the [Conventional Commits](https://www.conventionalcommits.org/) convention for every commit message:

- Format: `<type>(<optional scope>): <description>`
- Types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
- Write the description in the imperative mood, lowercase, with no trailing period.
- Mark breaking changes with `!` after the type/scope (e.g. `feat(api)!: drop v1 endpoints`) or a `BREAKING CHANGE:` footer.
- Use the body to explain what and why when the change is not obvious.
