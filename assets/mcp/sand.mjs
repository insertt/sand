// Shipped by sand. An MCP server on stdio that gives an agent sand runs over
// ACP the request_mount tool the `sand` mod gives Claude Code's own UI: it
// files the request in the bridge directory and returns at once; sand asks
// the person on its surface and tells the agent the outcome with the next
// message. No dependencies: the sandbox's Node is all it needs.
//
// It also gives tern_ls and tern_capture, which wait for sand's answer: sand
// runs Tern's command line on the host, asking the person before a pane is
// read. `node sand.mjs call <tool> <arguments as JSON>` runs one of them
// without MCP and prints its result as JSON, for the mod.
//
//   <requests dir>/<id>.json        { kind: 'mount', path, mode, reason }
//                                   { kind: 'tern_ls' } | { kind: 'tern_capture', block, scrollback, reason }
//   <policy dir>/results/<id>.json  sand: { ok, allowed, message, text }
import { randomUUID } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { createInterface } from 'node:readline'

const REQUESTS = process.env.SAND_REQUESTS_DIR || `${homedir()}/.sand-requests`
const POLICY = process.env.SAND_POLICY_DIR || `${homedir()}/.sand-policy`
/** Longer than the host dialog waits (five minutes), so its answer still arrives. */
const WAIT_MS = Number(process.env.SAND_WAIT_MS) || 320_000

const TOOL = {
  name: 'request_mount',
  description:
    'Ask the user to mount a directory of their own computer (the host) into this sandbox. Use it when the user asks ' +
    'for a host directory to be mounted, or when the work needs files outside the sandbox and the user agrees. ' +
    'The user confirms in sand. It returns at once; a later message says whether the directory was mounted. ' +
    'Once mounted it appears inside the sandbox at the same absolute path as on the host.',
  inputSchema: {
    type: 'object',
    properties: {
      path: {
        type: 'string',
        description:
          "The directory on the host as the user gave it: absolute, ~/... for the host user's home (not the " +
          "sandbox's), or relative to this sandbox's primary workspace. A trailing :ro or :rw, as in " +
          '`sand mount ~/notes:ro`, sets the mode; keep it as the user wrote it.',
      },
      mode: { type: 'string', enum: ['rw', 'ro'], description: 'Read-write (default) or read-only, when the path has no :ro or :rw.' },
      reason: { type: 'string', description: 'One short sentence on why, shown to the user.' },
    },
    required: ['path'],
  },
}

const LS_TOOL = {
  name: 'tern_ls',
  description:
    'List the panes of the Tern terminal window the user runs this sandbox from, on their own computer (the host): ' +
    'id, title, session, the program each runs and its directory. Use it to find a pane to read with tern_capture, ' +
    'such as a server log, a build or a test run the user has open. Lists names only; it reads no pane.',
  inputSchema: { type: 'object', properties: {} },
}

const CAPTURE_TOOL = {
  name: 'tern_capture',
  description:
    "Read the text a pane of the user's Tern terminal window shows, on the host: a server's log, a build, a test run. " +
    'Take the id from tern_ls. The user is asked on the host before a pane is read the first time, so this can ' +
    'take a while; once allowed, the same pane can be read again without asking for the rest of the session. ' +
    'Without scrollback it returns what the pane shows now; with it, the earlier output too (the last 256 KiB).',
  inputSchema: {
    type: 'object',
    properties: {
      block: { type: 'string', description: 'The pane id, as tern_ls lists it.' },
      scrollback: { type: 'boolean', description: 'Include the scrollback, not only the visible screen (default false).' },
      reason: { type: 'string', description: 'One short sentence on why, shown to the user when they are asked.' },
    },
    required: ['block'],
  },
}

const RUN_TOOL = {
  name: 'tern_run',
  description: "Run a command on the user's own computer (the host), outside this sandbox, in a new floating pane of their Tern terminal, over this session. Use it when the work needs something the sandbox does not have: docker or podman (compose up, logs, ps), the user's local servers and their logs, host-only tools, or the user's own environment. The user approves each command in a card in their terminal; it then keeps running there, and the tool returns the pane's id, whose output tern_capture reads (scrollback true for all of it). One plain line, at most 300 characters; prefer commands that observe (logs -f, ps, status) over ones that change things, and say why in reason.",
  inputSchema: {
    type: 'object',
    properties: {
      command: { type: 'string', description: 'The command, one line, as the user would type it in their shell.' },
      cwd: {
        type: 'string',
        description:
          "The directory on the host to run it in: absolute, ~/... for the host user's home, or relative to this " +
          "sandbox's primary workspace (the default). Host paths of mounted directories are the same as in the sandbox.",
      },
      reason: { type: 'string', description: 'One short sentence on why, shown to the user when they are asked.' },
    },
    required: ['command'],
  },
}

const TOOLS = [TOOL, LS_TOOL, CAPTURE_TOOL, RUN_TOOL]

/** What the agent is told about these tools, when sand asks in Tern (SAND_ASK_ON_HOST). */
const INSTRUCTIONS = "# Commands on the user's computer (sand)\n\nYou run inside a sandbox. Commands that need the user's own computer, such as docker or podman (compose up, logs, ps), the user's local servers and their logs, or tools only installed on the host, do not work here. When the work needs one, do not give up and do not ask the user to run it by hand: propose it with the tern_run tool. The user approves each command in a card in their terminal; it then runs on their computer in a new pane floating over this session, and tern_capture with the pane id tern_run returns reads its output.\n\nThe user may already have such things open: tern_ls lists the panes of their terminal window (servers, logs, builds), and tern_capture reads one after the user allows it once.\n\nKeep tern_run commands to one plain line, prefer ones that observe over ones that change things, and give the reason in a sentence. Do not use these tools to get around a network access or a mount the user declined."

const text = (t, isError = false) => ({ content: [{ type: 'text', text: t }], isError })
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

/** Files `request` and waits for sand's result; what the tool answers. */
async function ask(request) {
  const id = randomUUID()
  try {
    writeFileSync(`${REQUESTS}/${id}.json`, JSON.stringify(request))
  } catch (err) {
    return text(`sand could not be asked: ${String(err)}`, true)
  }
  const deadline = Date.now() + WAIT_MS
  while (Date.now() < deadline) {
    let result
    try {
      result = JSON.parse(readFileSync(`${POLICY}/results/${id}.json`, 'utf8'))
    } catch {
      await sleep(250)
      continue
    }
    if (!result.ok || typeof result.text !== 'string') return text(result.message || 'sand refused the request', !result.ok)
    return text(result.text)
  }
  return text('sand did not answer in time: it may not be running on the host any more.', true)
}

function ternLs() {
  return ask({ kind: 'tern_ls' })
}

function ternRun(args) {
  const command = typeof args?.command === 'string' ? args.command.trim() : ''
  if (command === '') return text('Give the command to run as `command`.', true)
  const cwd = typeof args.cwd === 'string' && args.cwd.trim() !== '' ? args.cwd.trim() : null
  const reason = typeof args.reason === 'string' ? args.reason.slice(0, 300) : null
  return ask({ kind: 'tern_run', command, path: cwd, reason })
}

function ternCapture(args) {
  const block = typeof args?.block === 'string' || typeof args?.block === 'number' ? String(args.block).trim() : ''
  if (!/^\d+$/.test(block)) return text('Give the pane id from tern_ls as `block`.', true)
  const reason = typeof args.reason === 'string' ? args.reason.slice(0, 300) : null
  return ask({ kind: 'tern_capture', block, scrollback: args.scrollback === true, reason })
}

/** Runs tool `name`; what it answers, as MCP's tools/call result. */
async function call(name, args) {
  switch (name) {
    case TOOL.name:
      return requestMount(args ?? {})
    case LS_TOOL.name:
      return ternLs()
    case CAPTURE_TOOL.name:
      return ternCapture(args ?? {})
    case RUN_TOOL.name:
      return ternRun(args ?? {})
    default:
      return undefined
  }
}

/** Files the mount request; what the tool answers. */
function requestMount(args) {
  // `DIR:ro` / `DIR:rw`, as on sand's command line, wins over `mode`.
  const spec = typeof args?.path === 'string' ? args.path.trim() : ''
  const suffix = /:(ro|rw)$/.exec(spec)?.[1]
  const path = suffix ? spec.slice(0, -3) : spec
  if (path === '') return text('Give the host directory as `path`.', true)
  const mode = suffix ?? (args.mode === 'ro' ? 'ro' : 'rw')
  const reason = typeof args.reason === 'string' ? args.reason.slice(0, 300) : null
  try {
    writeFileSync(`${REQUESTS}/${randomUUID()}.json`, JSON.stringify({ kind: 'mount', path, mode, reason }))
  } catch (err) {
    return text(`sand could not ask the user: ${String(err)}`, true)
  }
  return text(
    `Asked the user to mount ${path} (${mode}). Do not wait for it: go on with other work or end your turn; ` +
      'a later message says whether it was mounted.',
  )
}

/** The answer to one JSON-RPC message; undefined for a notification. */
async function handle(message) {
  const { id, method, params } = message
  if (id === undefined || id === null) return undefined
  const result = (r) => ({ jsonrpc: '2.0', id, result: r })
  switch (method) {
    case 'initialize':
      return result({
        protocolVersion: params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name: 'sand', version: '1' },
        ...(process.env.SAND_ASK_ON_HOST === '1' ? { instructions: INSTRUCTIONS } : {}),
      })
    case 'ping':
      return result({})
    case 'tools/list':
      return result({ tools: TOOLS })
    case 'tools/call': {
      const answer = await call(params?.name, params?.arguments)
      if (answer === undefined) return { jsonrpc: '2.0', id, error: { code: -32602, message: `no tool ${params?.name}` } }
      return result(answer)
    }
    default:
      return { jsonrpc: '2.0', id, error: { code: -32601, message: `no method ${method}` } }
  }
}

if (process.argv[2] === 'call') {
  let args = {}
  try {
    args = JSON.parse(process.argv[4] ?? '{}')
  } catch {}
  const answer = (await call(process.argv[3], args)) ?? text(`no tool ${process.argv[3]}`, true)
  process.stdout.write(`${JSON.stringify(answer)}\n`)
} else {
  // Calls may wait on the person; others are answered meanwhile, each as it is ready.
  createInterface({ input: process.stdin }).on('line', (line) => {
    let message
    try {
      message = JSON.parse(line)
    } catch {
      return
    }
    handle(message).then((answer) => {
      if (answer) process.stdout.write(`${JSON.stringify(answer)}\n`)
    })
  })
}
