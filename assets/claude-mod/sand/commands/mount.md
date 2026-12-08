---
description: Mount a directory of this computer into the sandbox
argument-hint: <dir>[:ro|:rw]
allowed-tools: mcp__sand__request_mount
---

Call the `request_mount` tool with `path` set to exactly `$ARGUMENTS`, as written: keep a trailing `:ro` or `:rw`, and do not expand, resolve or rewrite the path. Give no `reason`; the user asked for it themselves.

If `$ARGUMENTS` is empty, do not call the tool: say that the usage is `/mount <dir>[:ro|:rw]`, such as `/mount ../project:ro`.

Do nothing else. After the tool returns, reply with one short line saying the mount was requested.
