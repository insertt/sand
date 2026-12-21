<!-- sand: compact Docker Sandboxes notes, rewritten on every launch -->
# Docker sandbox

**Commands the user runs.** `sbx` commands that change network policy, secrets or ports are the user's: tell them the command, do not run it yourself, `host_run` included. Fill in the sandbox name from `echo $SANDBOX_NAME` (or `hostname`) run here. The variable is not set on the host, and the name is not the branch or the directory.

**Shell.** `/etc/sandbox-persistent.sh` is sourced before every shell command (it is `BASH_ENV` and `CLAUDE_ENV_FILE`). Append `export` lines to it, or a tool's main init script (`. "$NVM_DIR/nvm.sh"`, `sdkman-init.sh`). NEVER add a shell completion script (`bash_completion`, `bash_completion.sh`): it makes every later command return no output. If that happens, remove the line with a file-editing tool and have the user restart the session; `echo test` shows the shell works again. If a tool you installed is not on PATH, run it through `bash -l -c "…"`.

**Network.** A proxy filters outbound traffic. A blocked request returns HTTP 403: always read the body.
- `Approval required for <host>`: the user answers the pending approval on the host with an option id the daemon shows: `sbx policy approval ls`, `… inspect <id>`, `… respond <id> --option <option-id>`. Do not suggest `sbx policy allow`.
- `Blocked by local rule for <host>`: a deny rule, which an allow rule does not override. The user finds it with `sbx policy ls` and removes it with `sbx policy rm network --resource <host>`, adding `--sandbox <name>` for a per-sandbox rule.
- `Blocked by org policy`: company policy. The user contacts their IT. Do not suggest `sbx policy allow`.
- `no matching allow rule — blocked by default deny policy`: the user runs `sbx policy allow network <domain>[,<domain>…]` on the host, or `sbx policy allow network "**"` for everything not denied.
- `sbx policy log` shows recent connections and why they were blocked; `sbx policy ls` shows the rules.
- Connection errors or very slow requests, rather than a 403, can mean the proxy picked the wrong IP stack. Ask which IP versions the host has (global addresses, not loopback or `fe80::`). The user then sets `DOCKER_SANDBOXES_IP_STACK` to the one that works (`ipv4only` or `ipv6only`; `dual-stack` tries both) before starting sandboxd.

**Ports and services.**
- Reach the host's localhost as `host.docker.internal:<port>`; other host addresses work directly. The port must be allowed by the network policy: if it is blocked, ask the user to allow `localhost:<port>`.
- To expose a port from here, listen on `0.0.0.0` (or `::`), not `127.0.0.1`. The user runs `sbx ports <name> --publish [[HOST_IP:]HOST_PORT:]PORT[/PROTOCOL]`, `sbx ports <name>` to list, and `--unpublish` to remove. Keep the default protocol `tcp4` for a service on `0.0.0.0`: `tcp` also binds IPv6 and resets those connections to an IPv4-only service. Use `tcp6` only for a service that listens on IPv6 alone. The same holds for `udp`, `udp4` and `udp6`.
- A Docker daemon is available. Its published ports work on `localhost`; to reach a container's port directly, add the container's network to `NO_PROXY`.

**Git and GitHub.**
- The proxy adds GitHub credentials to HTTPS Git, so `git push` and `gh pr create` work from here, even though `gh auth status` says logged out. Push and open PRs from here: never tell the user to push from their own terminal.
- SSH remotes (`git@github.com:…`) get no credentials: use the HTTPS URL.
- If a push fails with `could not read Username`, the user runs `sbx secret set github --sandbox <name> -t "$(gh auth token)"` on the host. That takes effect at once; without `--sandbox` it applies to sandboxes created later.
- The host's fetch remotes are mirrored under the same names, without credentials; local, push-only and helper-backed ones are not (`git remote -v`). Make a branch first if you are on the default one. If `origin` is the upstream repository, push to the fork remote and run `gh pr create --repo <org>/<repo> --head <fork-user>:<branch>`.

**Workspace mode.**
- If `/run/sandbox/source` does not exist, the host's working tree is mounted: edits, commits and branches appear on the host at once.
- If it exists, this repo is a standalone clone of the host's, at the commit the host had checked out when the sandbox was created. No branch is made for you: run `git checkout -b <branch>` before changing anything.
  - Commits stay here until the user runs `git fetch sandbox-<name>` on the host, which works only while the sandbox runs. They are lost if the sandbox is removed, so push work that matters.
  - `origin` is the upstream Git host and lacks the host's unpushed commits. Get those from the host's repo, mounted read-only at that path: `git fetch /run/sandbox/source`, then `git log HEAD..FETCH_HEAD`, or `git pull /run/sandbox/source <branch>`.
