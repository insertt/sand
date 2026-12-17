// Shipped by sand. When the sandbox network policy blocks a host, or the agent
// asks to mount a host directory (its request_mount tool), a row above the
// prompt offers to allow it. The choice is only a request: sand, on the host,
// confirms it in a native dialog the agent cannot answer, applies it and writes
// back the result. Two bridge directories are mounted from the host, one pair
// per sandbox: requests go in the writable one, sand answers in the read-only one.
//
//   ~/.sand-requests/<id>.json        this mod: { host, approval, option } or { kind: 'mount', path, mode, reason }
//   ~/.sand-policy/pending.json       sand: the sbx approvals waiting for this sandbox
//   ~/.sand-policy/results/<id>.json  sand: { ok, allowed, message }
//   ~/.sand-policy/question.json      sand: { id, question, yes, no, session }, answered with
//                                     ~/.sand-requests/<id>.json { kind: 'answer', question, said: 'yes' | 'no' }
//
// question.json is a question that is not about access (whether to update to a
// newer image), which sand asks here when it cannot show a Tern card; it names
// the session that asks, and only that session's agent shows it. When sand
// cannot ask on the host at all (no dialog there), the row stays with what to run.
//
// In a Tern pane sand names the session in SAND_SESSION, and the mod reports
// what the agent does, so that Tern can say when it waits for the person:
//
//   ~/.sand-requests/<id>.json        this mod: { kind: 'status', status, waiting, session, seq }
//
// Every request names the session it comes from (`session`, from
// SAND_SESSION): sessions sharing a sandbox file into one directory, and sand
// asks each question in the pane of the session whose agent asked. sbx's
// approvals are the sandbox's, so every session lists them; only one whose
// agent is at work raises a desktop notification for them.
//
// Its host_run, host_capture, host_stop and tern_ls tools run commands on the host (in
// the background by default, or in a Tern pane when the person chooses that on
// Tern) and read their output or Tern panes. They wait for sand's answer,
// longer than a hook may run, so the MCP server sand ships beside the mod
// files the request and waits: `node sand.mjs call <tool> <arguments>`.
import { atom, read, update } from 'claude-code'
import type { EngineInterface, Register, SessionState, ToolCallResult } from 'claude-code'

import type { Block, Choice, Question } from '../types'

const blocks = atom({ plugin: 'sand', key: 'blocks' } as const, [], { shape: 'blocks-1' })
const question = atom({ plugin: 'sand', key: 'question' } as const, null as Question | null, { shape: 'question-1' })

const HOST = '([A-Za-z0-9][A-Za-z0-9.-]*(?::\\d+)?)'
const NEEDS_APPROVAL = new RegExp(`Approval required for ${HOST}`, 'g')
const DEFAULT_DENY = new RegExp(`Blocked by network policy: domain ${HOST}`, 'g')
const LOCAL_RULE = new RegExp(`Blocked by local rule for ${HOST}`, 'g')
const ORG_POLICY = /Blocked by org policy/

/** Without an sbx approval, allowing adds a rule for this sandbox alone. */
const SCOPED: Choice[] = [
  { id: 'allow', label: 'Allow for this sandbox', isDeny: false },
  { id: 'dismiss', label: 'Dismiss', isDeny: true },
]
/** A deny rule (an earlier refusal) blocks the host: sand lifts it for this sandbox on allowing. */
const RULED: Choice[] = [
  { id: 'allow', label: 'Lift the deny rule and allow', isDeny: false },
  { id: 'dismiss', label: 'Dismiss', isDeny: true },
]
const DISMISS: Choice = { id: 'dismiss', label: 'Dismiss', isDeny: true }
const SHOWN = 3
const MOUNT_TOOL = 'mcp__sand__request_mount'
const MOUNT_DESCRIPTION =
  "Ask the user to mount a directory of their own computer (the host) into this sandbox. Use it when the user asks " +
  'for a host directory to be mounted, or when the work needs files outside the sandbox and the user agrees. ' +
  'The user confirms in Claude Code and then on the host. It returns at once; a later message says whether the ' +
  'directory was mounted. Once mounted it appears inside the sandbox at the same absolute path as on the host.'
const MOUNT_SCHEMA = {
  type: 'object',
  properties: {
    path: {
      type: 'string',
      description:
        "The directory on the host as the user gave it: absolute, ~/... for the host user's home (not the sandbox's), " +
        "or relative to this sandbox's primary workspace. A trailing :ro or :rw, as in `sand mount ~/notes:ro`, " +
        'sets the mode; keep it as the user wrote it.',
    },
    mode: { type: 'string', enum: ['rw', 'ro'], description: 'Read-write (default) or read-only, when the path has no :ro or :rw.' },
    reason: { type: 'string', description: 'One short sentence on why, shown to the user.' },
  },
  required: ['path'],
}
const LS_TOOL = 'mcp__sand__tern_ls'
const CAPTURE_TOOL = 'mcp__sand__host_capture'
const LS_DESCRIPTION =
  'List the panes of the Tern terminal window the user runs this sandbox from, on their own computer (the host): ' +
  'id, title, session, the program each runs and its directory, and tab by tab how they are laid out: the splits, ' +
  "each pane's size, which float, and which host_run opened (usable as its beside). Use it to find a pane to read with host_capture, " +
  'such as a server log, a build or a test run the user has open, or to plan where host_run puts a pane if the user chooses to run in a pane. It reads no pane.'
const CAPTURE_DESCRIPTION =
  'Read output from a host command started by host_run (using its run id, e.g. "run-1") or from a pane of the ' +
  "user's Tern terminal window (using its numeric pane id from tern_ls or host_run). " +
  'Background commands and panes opened by host_run can be read immediately without asking again; reading a Tern pane ' +
  'the user opened asks them once for the session. ' +
  'Returns the last 200 lines by default for background runs and Tern scrollback (or the visible screen for a Tern pane without scrollback). ' +
  'Ask for only as much as you need with lines and page back with offset; a note before the text says which lines came back.'
const CAPTURE_SCHEMA = {
  type: 'object',
  properties: {
    id: { type: 'string', description: 'The run id from host_run (e.g. "run-1") or numeric Tern pane id from tern_ls / host_run.' },
    scrollback: { type: 'boolean', description: 'For a Tern pane, include the scrollback, not only the visible screen (default false).' },
    lines: {
      type: 'integer',
      minimum: 1,
      description:
        'How many of the last lines to return (default: 200 for background runs and Tern scrollback; all visible lines for Tern screen). ' +
        'Keep it small, such as 50 for the end of a test run, and ask for more only when they do not show what you need.',
    },
    offset: {
      type: 'integer',
      minimum: 0,
      description: 'How many lines before the last the returned ones end (default 0), to page back through a long log.',
    },
    reason: { type: 'string', description: 'One short sentence on why, shown to the user when reading a Tern pane they opened.' },
  },
  required: ['id'],
}
const RUN_TOOL = 'mcp__sand__host_run'
const RUN_DESCRIPTION =
  "Run a command on the user's own computer (the host), outside this sandbox. " +
  "Use it when the work needs something the sandbox does not have: docker or podman (compose up, logs, ps), " +
  "the user's local servers and their logs, host-only tools, or the user's own environment. " +
  'The user approves each command on the host; by default it runs in the background on the host (on Tern, the user can also choose "Run in pane" to open a terminal pane for it). ' +
  'It waits up to `wait` seconds (default 5, max 30) and returns the exit status and output directly if the command finishes in time; ' +
  'if it is still running, it returns the id (e.g. "run-1" or a Tern pane id) and any output so far, and you can read more later with host_capture. ' +
  'One plain line, at most 300 characters; prefer commands that observe (logs, ps, status) over ones that change things, and say why in reason.'
const RUN_SCHEMA = {
  type: 'object',
  properties: {
    command: { type: 'string', description: 'The command, one line, as the user would type it in their shell.' },
    cwd: {
      type: 'string',
      description:
        "The directory on the host to run it in: absolute, ~/... for the host user's home, or relative to this " +
        "sandbox's primary workspace (the default). Host paths of mounted directories are the same as in the sandbox.",
    },
    wait: {
      type: 'integer',
      minimum: 0,
      maximum: 30,
      description:
        'Seconds to wait for the command to finish and return its output directly (default 5, max 30; 0 to return immediately without waiting).',
    },
    layout: {
      type: 'string',
      enum: ['float', 'right', 'down'],
      description:
        "Optional Tern pane hint if the user chooses \"Run in pane\": 'down' (default) or 'right' splits the pane in beside; " +
        "'float' floats it picture-in-picture over that pane. Ignored when run in the background.",
    },
    beside: {
      type: 'string',
      description:
        'Optional Tern pane id to split or float over if the user chooses "Run in pane": this session (default) or a pane an earlier host_run opened.',
    },
    corner: {
      type: 'string',
      enum: ['tl', 'tr', 'bl', 'br'],
      description: 'For a floating Tern pane only: the corner it floats in (Tern picks one by default).',
    },
    reason: { type: 'string', description: 'One short sentence on why, shown to the user when they are asked.' },
  },
  required: ['command'],
}
const STOP_TOOL = 'mcp__sand__host_stop'
const STOP_DESCRIPTION =
  "Stop a command host_run started in the background on the user's computer, using its run id (e.g. \"run-1\"), " +
  'together with what it started. Its output can still be read with host_capture. Use it for a server, a watcher or a ' +
  'log you follow that you no longer need, or a command that hangs; what still runs is stopped anyway when the session ends. ' +
  'A command the user chose to run in a Tern pane is not stopped here: the user closes its pane.'
const STOP_SCHEMA = {
  type: 'object',
  properties: { id: { type: 'string', description: 'The run id from host_run (e.g. "run-1").' } },
  required: ['id'],
}
/** What the agent is told about running host commands. */
const HOST_CONTEXT =
  "# Commands on the user's computer (sand)\n\n" +
  "You run inside a sandbox. Commands that need the user's own computer, such as docker or podman (compose up, logs, ps), " +
  "the user's local servers and their logs, or tools only installed on the host, do not work here. " +
  'When the work needs one, do not give up and do not ask the user to run it by hand: propose it with the host_run tool. ' +
  'The user approves each command on the host; by default it runs in the background and returns its output directly if it finishes within the wait window (default 5s, up to 30s). ' +
  'If it is still running or produces more output, use host_capture with the id host_run returns, and host_stop to stop it once you no longer need it.\n\n' +
  'Keep host_run commands to one plain line, prefer ones that observe over ones that change things, and give the reason in a sentence. ' +
  'Do not use these tools to get around a network access or a mount the user declined.'

const TERN_HOST_CONTEXT =
  `${HOST_CONTEXT}\n\n` +
  'When the user runs in Tern, the permission card also lets them choose "Run in pane" to open a terminal pane for the command (you can pass layout/beside/corner hints). ' +
  'The user may already have servers, logs or builds open: tern_ls lists the panes of their Tern window, and host_capture reads one after the user allows it once.'

/** Where sand copies its MCP server, relative to the sandbox home. */
const MCP_SERVER = '.local/share/sand/mcp/sand.mjs'
/** Longer than the host dialog waits (five minutes). */
const WAIT_MS = 330_000
/** How long a tool's result waits for sand to say which hosts sbx really blocked, and how often it looks. */
const CHECK_MS = 6000
const CHECK_EVERY_MS = 250

const mountChoices = (mode: 'ro' | 'rw'): Choice[] => {
  const rw = { id: 'rw', label: 'Mount read-write', isDeny: false }
  const ro = { id: 'ro', label: 'Mount read-only', isDeny: false }
  return [...(mode === 'ro' ? [ro, rw] : [rw, ro]), { id: 'dismiss', label: 'Dismiss', isDeny: true }]
}
/** Approvals already answered, kept out until sand's next pending list drops them. */
const answered = new Set<string>()

type Pending = { id: string; host: string; options: { id: string; label: string }[] }
type Result = { ok: boolean; allowed: boolean; message: string }

// A sentence ending right after the host ("...for example.com.") leaves its period.
const cleanHost = (host: string) => host.replace(/\.+$/, '').toLowerCase()
const isDenyOption = (o: { id: string; label: string }) => /deny|reject|block|decline/i.test(`${o.id} ${o.label}`)

const hostsIn = (text: string, pattern: RegExp) => [...text.matchAll(pattern)].map(m => cleanHost(m[1] ?? ''))

const home = async ($: EngineInterface) => (await $.env.get('HOME')) ?? '/home/agent'
const bridgeDir = async ($: EngineInterface) => (await $.env.get('SAND_POLICY_DIR')) ?? `${await home($)}/.sand-policy`
const requestsDir = async ($: EngineInterface) =>
  (await $.env.get('SAND_REQUESTS_DIR')) ?? `${await home($)}/.sand-requests`

/** sand asks in its Tern dialog: requests are filed at once, with no row to choose in first. */
const asksOnHost = async ($: EngineInterface) => (await $.env.get('SAND_ASK_ON_HOST')) === '1'

/** The session sand runs this agent in: its requests name it, so that sand asks in that session's pane. */
const sessionId = async ($: EngineInterface) => {
  const session = await $.env.get('SAND_SESSION')
  return session && /^\d{1,10}$/.test(session) ? session : undefined
}

/** Files a request for `block` and marks it sent; false when it could not be filed. */
const file = async ($: EngineInterface, block: Block, request: Record<string, unknown>) => {
  try {
    const session = await sessionId($)
    await $.fs.write(`${await requestsDir($)}/${block.id}.json`, JSON.stringify(session ? { ...request, session } : request))
    return true
  } catch (err) {
    $.ui.toast(`Could not ask sand: ${String(err)}`)
    return false
  }
}

const readJson = async <T,>($: EngineInterface, path: string): Promise<T | undefined> => {
  const text = await $.fs.read(path).catch(() => undefined)
  if (text === undefined) return undefined
  try {
    return JSON.parse(text) as T
  } catch {
    return undefined
  }
}

/**
 * A desktop notification, so a blocked agent is noticed away from the terminal.
 * Claude Code raises it with its terminal's escape sequence, which reaches the
 * host terminal through sbx: the notification is the terminal's own.
 */
const notify = async ($: EngineInterface, hosts: string[]) => {
  const sandbox = (await $.env.get('SANDBOX_NAME')) ?? 'The sandbox'
  await $.ui.notify(`${sandbox} is blocked from reaching ${hosts.join(', ')}. Answer in Claude Code.`).catch(() => undefined)
}

/** Adds a row for each newly blocked host, `ruled` the ones a deny rule blocks; answers the hosts it added. */
const report = async ($: EngineInterface, hosts: string[], ruled: string[]) => {
  const known = new Set((await read($, blocks)).map(b => b.host))
  const added = [...new Set([...hosts, ...ruled])].filter(host => !known.has(host))
  if (added.length === 0) return added
  const onHost = await asksOnHost($)
  const fresh = added.map((host): Block => {
    const isRuled = ruled.includes(host)
    return { id: crypto.randomUUID(), host, choices: isRuled ? RULED : SCOPED, status: 'open', isRuled }
  })
  if (onHost) {
    for (const block of fresh) {
      if (await file($, block, { host: block.host, approval: null, option: null })) block.status = 'sent'
    }
  }
  await update($, blocks, list => [...list, ...fresh])
  $.ui.toast(
    onHost
      ? `Sandbox blocked ${added.join(', ')}: answer in sand's dialog`
      : `Sandbox blocked ${added.join(', ')}: allow or dismiss it above the prompt`,
    { timeoutMs: 8000 },
  )
  await notify($, added)
  return added
}

/**
 * Of `hosts`, which a tool's output says the policy blocked, those sbx logged
 * blocked: text that only names a host (a file, a web page, sand's own source)
 * is no request to it. When sand does not answer in time (it is not running,
 * or waits on a dialog) every host is kept: allowing one checks the log again.
 */
const reallyBlocked = async ($: EngineInterface, hosts: string[]) => {
  const id = crypto.randomUUID()
  try {
    await $.fs.write(`${await requestsDir($)}/${id}.json`, JSON.stringify({ kind: 'blocked', hosts }))
  } catch {
    return hosts
  }
  const path = `${await bridgeDir($)}/results/${id}.json`
  for (let tries = CHECK_MS / CHECK_EVERY_MS; ; tries--) {
    const result = await readJson<Result & { text?: string }>($, path)
    if (result !== undefined) {
      if (!result.ok || typeof result.text !== 'string') return hosts
      let listed: unknown
      try {
        listed = JSON.parse(result.text)
      } catch {
        return hosts
      }
      return Array.isArray(listed) ? hosts.filter(host => listed.includes(host)) : hosts
    }
    if (tries <= 0) return hosts
    await $.clock.sleep(CHECK_EVERY_MS)
  }
}

const choose = async ($: EngineInterface, block: Block, choice: Choice) => {
  if (block.status === 'failed' || (choice.isDeny && block.approval === undefined)) {
    await update($, blocks, list => list.filter(b => b.id !== block.id))
    return
  }
  const request = block.mount
    ? { kind: 'mount', path: block.host, mode: choice.id, reason: block.mount.reason ?? null }
    : { host: block.host, approval: block.approval ?? null, option: block.approval ? choice.id : null }
  if (!(await file($, block, request))) return
  await update($, blocks, list => list.map(b => (b.id === block.id ? { ...b, status: 'sent' } : b)))
}

/** Answers sand's question: the request names it, so that a late press cannot answer the next one. */
const reply = async ($: EngineInterface, asked: Question, said: 'yes' | 'no') => {
  try {
    await $.fs.write(`${await requestsDir($)}/${crypto.randomUUID()}.json`, JSON.stringify({ kind: 'answer', question: asked.id, said }))
  } catch (err) {
    $.ui.toast(`Could not answer sand: ${String(err)}`)
    return
  }
  await update($, question, q => (q?.id === asked.id ? { ...q, status: 'sent' } : q))
}

/** Shows the question sand asks in this UI, and takes it down once sand has its answer. */
const pollQuestion = async ($: EngineInterface, dir: string) => {
  const put = await readJson<Partial<Question> & { session?: unknown }>($, `${dir}/question.json`)
  const own = await sessionId($)
  // Another session of the sandbox asks it: its agent shows it, not this one.
  const ours = typeof put?.session !== 'string' || own === undefined || put.session === own
  const valid =
    put !== undefined &&
    ours &&
    [put.id, put.question, put.yes, put.no].every(v => typeof v === 'string' && v !== '')
      ? (put as Question)
      : undefined
  const shown = await read($, question)
  if (valid === undefined) {
    if (shown !== null) await update($, question, () => null)
    return
  }
  if (shown?.id === valid.id) return
  await update($, question, () => ({ id: valid.id, question: valid.question, yes: valid.yes, no: valid.no, status: 'open' }))
  const title = valid.question.split('\n')[0] ?? ''
  $.ui.toast(`sand asks: ${title}. Answer it above the prompt`, { timeoutMs: 8000 })
  await $.ui.notify(`sand asks: ${title}. Answer in Claude Code.`).catch(() => undefined)
}

/** Orders the status reports, across reloads of the mod too: sand drops one older than the last. */
let statusSeq = 0

/** What the agent last did (busy, waiting, idle), once Claude Code said. */
let agentStatus: string | undefined

/** Tells sand what the agent does (busy, waiting on the person, idle), for the Tern pane the session runs in. */
const reportState = async ($: EngineInterface, state: SessionState) => {
  agentStatus = state.status
  const session = await sessionId($)
  if (!session || (await $.env.get('SAND_REPORT_STATUS')) === '0') return
  statusSeq = Math.max(Date.now() * 1000, statusSeq + 1)
  const report = { kind: 'status', status: state.status, waiting: state.waitingFor ?? null, session, seq: statusSeq }
  await $.fs.write(`${await requestsDir($)}/${crypto.randomUUID()}.json`, JSON.stringify(report)).catch(() => undefined)
}

/** Runs a Tern tool through sand's MCP server, which waits for sand's answer. */
const ternTool = async ($: EngineInterface, name: string, args: Record<string, unknown>) => {
  const server = `${await home($)}/${MCP_SERVER}`
  const session = await sessionId($)
  const call = JSON.stringify(session ? { ...args, session } : args)
  const ran = await $.process.run(['node', server, 'call', name, call], { timeoutMs: WAIT_MS })
  let answer: { content?: { text?: string }[]; isError?: boolean } | undefined
  try {
    answer = JSON.parse(ran.stdout)
  } catch {
    answer = undefined
  }
  const text = answer?.content?.map(c => c.text ?? '').join('') ?? ''
  if (answer === undefined || ran.exitCode !== 0) return { deny: `sand could not be asked: ${ran.stderr.trim() || 'no answer'}` }
  return answer.isError ? { deny: text || 'sand refused the request' } : { result: text }
}

/** Picks up the approvals sand lists and the results it wrote back. */
const poll = async ($: EngineInterface) => {
  const dir = await bridgeDir($)
  await pollQuestion($, dir)
  const pending = await readJson<{ approvals?: Pending[] }>($, `${dir}/pending.json`)
  if (pending?.approvals) {
    const approvals = pending.approvals.filter(
      a => typeof a.id === 'string' && typeof a.host === 'string' && !answered.has(a.id),
    )
    const fresh: string[] = []
    await update($, blocks, list => {
      const ids = new Set(approvals.map(a => a.id))
      // An open approval that is no longer pending was answered elsewhere (sbx on the host).
      let next = list.filter(b => b.status === 'sent' || b.approval === undefined || ids.has(b.approval))
      for (const a of approvals) {
        const host = cleanHost(a.host)
        const choices = (a.options ?? []).map(o => ({ id: o.id, label: o.label || o.id, isDeny: isDenyOption(o) }))
        const patch = { approval: a.id, choices: choices.length > 0 ? choices : SCOPED }
        const same = next.find(b => b.approval === a.id || (b.approval === undefined && b.host === host))
        if (same === undefined) {
          fresh.push(host)
          next = [...next, { id: crypto.randomUUID(), host, status: 'open', ...patch }]
        } else if (same.status === 'open' && same.approval === undefined) {
          next = next.map(b => (b === same ? { ...b, ...patch } : b))
        }
      }
      return next
    })
    if (fresh.length > 0) {
      $.ui.toast(`Sandbox needs approval for ${fresh.join(', ')}: answer it above the prompt`, { timeoutMs: 8000 })
      // An idle agent is not the one blocked: another session's is, and that one notifies.
      if (agentStatus !== 'idle') await notify($, fresh)
    }
  }

  for (const block of (await read($, blocks)).filter(b => b.status === 'sent')) {
    const result = await readJson<Result>($, `${dir}/results/${block.id}.json`)
    if (result === undefined) continue
    if (block.approval !== undefined) answered.add(block.approval)
    // A failure stays in its row, with what to run on the host, until dismissed: a toast is gone too soon.
    await update($, blocks, list =>
      result.ok
        ? list.filter(b => b.id !== block.id)
        : list.map(b => (b.id === block.id ? { ...b, status: 'failed', message: result.message || 'failed' } : b)),
    )
    $.ui.toast(result.message || (result.ok ? `${block.host}: done` : `${block.host}: failed`), { timeoutMs: 6000 })
    if (result.ok && result.allowed) {
      const text = block.mount
        ? `[sand] The user agreed and sand ${result.message}; it is available in the sandbox now.`
        : `[sand] The user allowed ${block.host} for this sandbox. ` +
          'Requests to it that were blocked earlier failed; retry them if they are still needed.'
      await $.session.append({ message: { type: 'user', content: [{ type: 'text', text }] } })
    } else if (block.mount) {
      const text = `[sand] The directory ${block.host} was not mounted: ${result.message}.`
      await $.session.append({ message: { type: 'user', content: [{ type: 'text', text }] } })
    }
  }
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    // Without the tool the network prompts still work.
    await $.tool
      .register({ name: 'request_mount', description: MOUNT_DESCRIPTION, inputSchema: MOUNT_SCHEMA, isDeferred: false })
      .catch(() => undefined)
    for (const tool of [
      { name: 'tern_ls', description: LS_DESCRIPTION, inputSchema: { type: 'object', properties: {} } },
      { name: 'host_capture', description: CAPTURE_DESCRIPTION, inputSchema: CAPTURE_SCHEMA },
    ]) {
      await $.tool.register({ ...tool, isDeferred: false, isReadOnly: true }).catch(() => undefined)
    }
    // Not read-only: it runs a command on the host, once the user allows it there.
    await $.tool
      .register({ name: 'host_run', description: RUN_DESCRIPTION, inputSchema: RUN_SCHEMA, isDeferred: false })
      .catch(() => undefined)
    // Not read-only either: it stops a command host_run started.
    await $.tool
      .register({ name: 'host_stop', description: STOP_DESCRIPTION, inputSchema: STOP_SCHEMA, isDeferred: false })
      .catch(() => undefined)
    let isBusy = false
    $.clock.every(1500, () => {
      if (isBusy) return
      isBusy = true
      void poll($).finally(() => {
        isBusy = false
      })
    })
    return next(e)
  })

  on('tool.call', { tool: MOUNT_TOOL }, async ($, e) => {
    // A plugin tool's result is its text; an error is a deny, which the model reads as the tool's error.
    const answer = (text: string) => ({ result: text })
    // `DIR:ro` / `DIR:rw`, as on sand's command line, wins over `mode`.
    const spec = typeof e.path === 'string' ? e.path.trim() : ''
    const suffix = /:(ro|rw)$/.exec(spec)?.[1] as 'ro' | 'rw' | undefined
    const path = suffix ? spec.slice(0, -3) : spec
    if (path === '') return { deny: 'Give the host directory as `path`.' }
    const mode = suffix ?? (e.mode === 'ro' ? 'ro' : 'rw')
    const reason = typeof e.reason === 'string' ? e.reason.slice(0, 300) : undefined
    const known = (await read($, blocks)).some(b => b.mount && b.host === path && b.status === 'open')
    if (!known) {
      const block: Block = { id: crypto.randomUUID(), host: path, choices: mountChoices(mode), status: 'open', mount: { reason } }
      const onHost = await asksOnHost($)
      if (onHost && (await file($, block, { kind: 'mount', path, mode, reason: reason ?? null }))) block.status = 'sent'
      await update($, blocks, list => [...list, block])
      $.ui.toast(
        onHost ? `The agent asks to mount ${path}: answer in sand's dialog` : `The agent asks to mount ${path}: answer it above the prompt`,
        { timeoutMs: 8000 },
      )
      const sandbox = (await $.env.get('SANDBOX_NAME')) ?? 'The sandbox'
      await $.ui.notify(`${sandbox} asks to mount ${path}. Answer in Claude Code.`).catch(() => undefined)
    }
    return answer(
      `Asked the user to mount ${path} (${mode}). Do not wait for it: go on with other work or end your turn; ` +
        'a later message says whether it was mounted.',
    )
  }).catch(() => ({ deny: 'sand could not ask the user.' }))

  on('tool.call', { tool: LS_TOOL }, $ => ternTool($, 'tern_ls', {})).catch(() => ({
    deny: 'sand could not be asked.',
  }))

  on('tool.call', { tool: CAPTURE_TOOL }, ($, e) => {
    const raw = e.id ?? e.block
    const id = typeof raw === 'string' || typeof raw === 'number' ? String(raw).trim() : ''
    if (!/^(?:\d+|run-\d+)$/.test(id)) return { deny: 'Give a run id from host_run (e.g. "run-1") or a pane id from tern_ls as `id`.' }
    const reason = typeof e.reason === 'string' ? e.reason.slice(0, 300) : undefined
    const count = (v: unknown) => (typeof v === 'number' && Number.isInteger(v) && v >= 0 ? v : undefined)
    const [lines, offset] = [count(e.lines), count(e.offset)]
    return ternTool($, 'host_capture', { id, scrollback: e.scrollback === true, lines, offset, reason })
  }).catch(() => ({ deny: 'sand could not be asked.' }))

  on('tool.call', { tool: RUN_TOOL }, ($, e) => {
    const command = typeof e.command === 'string' ? e.command.trim() : ''
    if (command === '') return { deny: 'Give the command to run as `command`.' }
    const cwd = typeof e.cwd === 'string' && e.cwd.trim() !== '' ? e.cwd.trim() : undefined
    const word = (v: unknown) => (typeof v === 'string' || typeof v === 'number') && String(v).trim() !== '' ? String(v).trim() : undefined
    const wait = typeof e.wait === 'number' && Number.isInteger(e.wait) && e.wait >= 0 ? e.wait : undefined
    const [layout, beside, corner] = [word(e.layout), word(e.beside), word(e.corner)]
    const reason = typeof e.reason === 'string' ? e.reason.slice(0, 300) : undefined
    return ternTool($, 'host_run', { command, cwd, wait, layout, beside, corner, reason })
  }).catch(() => ({ deny: 'sand could not be asked.' }))

  on('tool.call', { tool: STOP_TOOL }, ($, e) => {
    const id = typeof e.id === 'string' ? e.id.trim() : ''
    if (!/^run-\d+$/.test(id)) return { deny: 'Give a run id from host_run (e.g. "run-1") as `id`.' }
    return ternTool($, 'host_stop', { id })
  }).catch(() => ({ deny: 'sand could not be asked.' }))

  on('session.state', async ($, e, next) => {
    const echoed = next(e)
    await reportState($, e)
    return echoed
  }).catch(($, e, next) => next(e))

  // The agent hears about host_run / host_capture (and Tern panes when in Tern).
  on('prompt.compose', async ($, e, next) => {
    const composed = await next(e)
    const text = (await asksOnHost($)) ? TERN_HOST_CONTEXT : HOST_CONTEXT
    return { sections: [...composed.sections, { id: 'sand:host', text, scope: 'session' as const }] }
  }).catch(($, e, next) => next(e))

  on('tool.call', async ($, e, next) => {
    const ran = await next(e)
    if (ran.deny !== undefined || !ran.text) return ran
    const text = ran.text

    if (ORG_POLICY.test(text)) {
      $.ui.toast("A request was blocked by your organization's policy; ask your IT team if you need access")
    }
    const blocked = [...hostsIn(text, NEEDS_APPROVAL), ...hostsIn(text, DEFAULT_DENY)]
    const ruled = hostsIn(text, LOCAL_RULE)
    const known = new Set((await read($, blocks)).map(b => b.host))
    const named = [...new Set([...blocked, ...ruled])].filter(host => !known.has(host))
    if (named.length === 0) return ran
    const real = new Set(await reallyBlocked($, named))
    const added = await report($, blocked.filter(host => real.has(host)), ruled.filter(host => real.has(host)))
    if (added.length === 0) return ran

    const note =
      `[sand] The user is being asked whether to allow ${added.join(', ')}. ` +
      'Do not retry or work around the block until told it is allowed; go on with other work or tell the user what you need.'
    return { ...ran, context: [...(ran.context ?? []), note] } as ToolCallResult
  }).catch(($, e, next) => next(e))

  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const list = await read($, blocks)
    const asked = await read($, question)
    if (e.props.hasSurvey || (list.length === 0 && asked === null)) return next(e)

    const { Box, Button, Text } = $.ui.resolve(e)
    const [title, ...rest] = asked?.question.split('\n') ?? []
    const body = rest.map(line => line.trim()).filter(Boolean).join(' ')
    return (
      <Box flexDirection="column">
        {asked !== null && (
          <Box flexWrap="wrap" columnGap={1}>
            <Text color="cyan">⬆</Text>
            <Text bold>{title}</Text>
            {asked.status === 'sent' ? <Text dimColor>answered…</Text> : body !== '' && <Text dimColor>{body}</Text>}
            {asked.status === 'open' && (
              <Button label={asked.yes} variant="primary" onPress={() => void reply($, asked, 'yes')} />
            )}
            {asked.status === 'open' && (
              <Button label={asked.no} variant="secondary" onPress={() => void reply($, asked, 'no')} />
            )}
          </Box>
        )}
        {list.slice(0, SHOWN).map(block => (
          <Box key={block.id} flexWrap="wrap" columnGap={1}>
            <Text color={block.mount ? 'yellow' : 'red'}>{block.mount ? '📁' : '⛔'}</Text>
            <Text bold>{block.host}</Text>
            {block.status === 'failed' ? (
              <Text color="yellow">{block.message}</Text>
            ) : block.status === 'sent' ? (
              <Text dimColor>waiting for your answer in sand's dialog…</Text>
            ) : (
              <Text dimColor>
                {block.mount
                  ? `the agent asks to mount this host directory${block.mount.reason ? `: ${block.mount.reason}` : ''}`
                  : block.approval
                  ? 'needs approval'
                  : block.isRuled
                    ? 'blocked by a deny rule (refused before)'
                    : 'blocked by the sandbox network policy'}
              </Text>
            )}
            {block.status === 'open' &&
              block.choices.map(choice => (
                <Button
                  key={`${block.id}:${choice.id}`}
                  label={choice.label}
                  variant={choice.isDeny ? 'secondary' : 'primary'}
                  onPress={() => void choose($, block, choice)}
                />
              ))}
            {block.status === 'failed' && (
              <Button label="Dismiss" variant="secondary" onPress={() => void choose($, block, DISMISS)} />
            )}
          </Box>
        ))}
        {list.length > SHOWN && <Text dimColor>{list.length - SHOWN} more waiting</Text>}
      </Box>
    )
  })
}
