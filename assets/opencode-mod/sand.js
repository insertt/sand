// Shipped by sand into OpenCode's plugins folder. The OpenCode counterpart of
// the `sand` mod for Claude Code: it gives the agent sand's tools and files
// their requests for sand on the host, which confirms each one with the person
// (in its Tern card or a system dialog the agent cannot answer) before it acts.
// Two bridge directories are mounted from the host, one pair per sandbox:
// requests go in the writable one, sand answers in the read-only one.
//
//   ~/.sand-requests/<id>.json        this plugin: { kind: 'mount', path, mode, reason }
//                                     { host, approval: null, option: null }: allow a blocked host
//                                     { kind: 'blocked', hosts }: which of these sbx blocked
//                                     { kind: 'tern_ls' } / { kind: 'host_capture', ... } / { kind: 'host_run', ... }
//                                     { kind: 'host_stop', id }
//                                     { kind: 'status', status, waiting, session, seq }: for the Tern pane
//                                     each with `session`: the sand session that runs this agent (SAND_SESSION)
//   ~/.sand-policy/results/<id>.json  sand: { ok, allowed, message, text }
//
// sbx's own network approvals are asked about by sand itself, on the host.
// Written for OpenCode 2's plugin API, in plain JavaScript so that it needs
// no packages; OpenCode 1 loads it and finds nothing to run.
import { randomUUID } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { homedir } from 'node:os'

const REQUESTS = process.env.SAND_REQUESTS_DIR || `${homedir()}/.sand-requests`
const POLICY = process.env.SAND_POLICY_DIR || `${homedir()}/.sand-policy`
/** The session sand runs this agent in, which every request names, so that sand asks in its pane. */
const SESSION = /^\d{1,10}$/.test(process.env.SAND_SESSION ?? '') ? process.env.SAND_SESSION : undefined
/** sand runs in a Tern pane: its card asks, and the agent can read Tern panes. */
const IN_TERN = process.env.SAND_ASK_ON_HOST === '1'
const REPORTS = SESSION !== undefined && process.env.SAND_REPORT_STATUS !== '0'
/** Longer than the host dialog waits (five minutes), so its answer still arrives. */
const WAIT_MS = 320_000
/** How long a tool's result waits for sand to say which hosts sbx really blocked. */
const CHECK_MS = 6000
const POLL_MS = 250
const WATCH_MS = 1500
/** A host asked about is not asked about again for this long. */
const REASK_MS = 60_000
/** Results nobody picked up in this long are given up on. */
const RESULT_TTL_MS = 600_000

const HOST = '([A-Za-z0-9][A-Za-z0-9.-]*(?::\\d+)?)'
const NEEDS_APPROVAL = new RegExp(`Approval required for ${HOST}`, 'g')
const DEFAULT_DENY = new RegExp(`Blocked by network policy: domain ${HOST}`, 'g')
const LOCAL_RULE = new RegExp(`Blocked by local rule for ${HOST}`, 'g')

const MOUNT_TOOL = {
  name: 'request_mount',
  description:
    'Ask the user to mount a directory of their own computer (the host) into this sandbox. Use it when the user asks ' +
    'for a host directory to be mounted, or when the work needs files outside the sandbox and the user agrees. ' +
    'The user confirms on the host. It returns at once; a later message says whether the directory was mounted. ' +
    'Once mounted it appears inside the sandbox at the same absolute path as on the host.',
  input: {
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
    'id, title, session, the program each runs and its directory, and tab by tab how they are laid out: the splits, ' +
    "each pane's size, which float, and which host_run opened (usable as its beside). Use it to find a pane to read with host_capture, " +
    'such as a server log, a build or a test run the user has open, or to plan where host_run puts a pane if the user chooses to run in a pane. It reads no pane.',
  input: { type: 'object', properties: {} },
}

const CAPTURE_TOOL = {
  name: 'host_capture',
  description:
    'Read output from a host command started by host_run (using its run id, e.g. "run-1") or from a pane of the ' +
    "user's Tern terminal window (using its numeric pane id from tern_ls or host_run). " +
    'Background commands and panes opened by host_run can be read immediately without asking again; reading a Tern pane ' +
    'the user opened asks them once for the session. ' +
    'Returns the last 200 lines by default for background runs and Tern scrollback (or the visible screen for a Tern pane without scrollback). ' +
    'Ask for only as much as you need with lines and page back with offset; a note before the text says which lines came back.',
  input: {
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
  },
}

const RUN_TOOL = {
  name: 'host_run',
  description:
    "Run a command on the user's own computer (the host), outside this sandbox. " +
    'Use it when the work needs something the sandbox does not have: docker or podman (compose up, logs, ps), ' +
    "the user's local servers and their logs, host-only tools, or the user's own environment. " +
    'The user approves each command on the host; by default it runs in the background on the host (on Tern, the user can also choose "Run in pane" to open a terminal pane for it). ' +
    'It waits up to `wait` seconds (default 5, max 30) and returns the exit status and output directly if the command finishes in time; ' +
    'if it is still running, it returns the id (e.g. "run-1" or a Tern pane id) and any output so far, and you can read more later with host_capture. ' +
    'One plain line, at most 300 characters; prefer commands that observe (logs, ps, status) over ones that change things, and say why in reason.',
  input: {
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
  },
}

const STOP_TOOL = {
  name: 'host_stop',
  description:
    "Stop a command host_run started in the background on the user's computer, using its run id (e.g. \"run-1\"), " +
    'together with what it started. Its output can still be read with host_capture. Use it for a server, a watcher or a ' +
    'log you follow that you no longer need, or a command that hangs; what still runs is stopped anyway when the session ends. ' +
    'A command the user chose to run in a Tern pane is not stopped here: the user closes its pane.',
  input: {
    type: 'object',
    properties: { id: { type: 'string', description: 'The run id from host_run (e.g. "run-1").' } },
    required: ['id'],
  },
}

/** What the agent is told about sand's tools. */
const HOST_CONTEXT =
  "# Commands on the user's computer (sand)\n\n" +
  "You run inside a sandbox. Commands that need the user's own computer, such as docker or podman (compose up, logs, ps), " +
  "the user's local servers and their logs, or tools only installed on the host, do not work here. " +
  'When the work needs one, do not give up and do not ask the user to run it by hand: propose it with the host_run tool. ' +
  'The user approves each command on the host; by default it runs in the background and returns its output directly if it finishes within the wait window (default 5s, up to 30s). ' +
  'If it is still running or produces more output, use host_capture with the id host_run returns, and host_stop to stop it once you no longer need it. ' +
  'When the work needs a directory of the host that is not mounted, ask for it with request_mount.\n\n' +
  'Keep host_run commands to one plain line, prefer ones that observe over ones that change things, and give the reason in a sentence. ' +
  'Do not use these tools to get around a network access or a mount the user declined.'

const TERN_HOST_CONTEXT =
  `${HOST_CONTEXT}\n\n` +
  'When the user runs in Tern, the permission card also lets them choose "Run in pane" to open a terminal pane for the command (you can pass layout/beside/corner hints). ' +
  'The user may already have servers, logs or builds open: tern_ls lists the panes of their Tern window, and host_capture reads one after the user allows it once.'

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms))
const named = request => (SESSION ? { ...request, session: SESSION } : request)
const cleanHost = host => host.replace(/\.+$/, '').toLowerCase()
const hostsIn = (text, pattern) => [...text.matchAll(pattern)].map(m => cleanHost(m[1] ?? ''))
const short = v => (typeof v === 'string' ? v.slice(0, 300) : null)
const word = v => ((typeof v === 'string' || typeof v === 'number') && String(v).trim() !== '' ? String(v).trim() : null)
const count = v => (typeof v === 'number' && Number.isInteger(v) && v >= 0 ? v : null)

/** Files `request` under a new id and returns the id. */
async function file(request) {
  const id = randomUUID()
  await writeFile(`${REQUESTS}/${id}.json`, JSON.stringify(named(request)))
  return id
}

async function result(id) {
  try {
    return JSON.parse(await readFile(`${POLICY}/results/${id}.json`, 'utf8'))
  } catch {
    return undefined
  }
}

/** Files `request` and waits up to `ms` for sand's result; undefined when none came. */
async function ask(request, ms = WAIT_MS) {
  const id = await file(request)
  for (const deadline = Date.now() + ms; Date.now() < deadline; ) {
    const answer = await result(id)
    if (answer !== undefined) return answer
    await sleep(POLL_MS)
  }
  return undefined
}

/** A tool's answer from sand's result: its text, or an error the model reads. */
async function askTool(request) {
  let answer
  try {
    answer = await ask(request)
  } catch (err) {
    throw new Error(`sand could not be asked: ${String(err)}`)
  }
  if (answer === undefined) throw new Error('sand did not answer in time: it may not be running on the host any more.')
  if (!answer.ok || typeof answer.text !== 'string') {
    if (!answer.ok) throw new Error(answer.message || 'sand refused the request')
    return { content: answer.message || 'done' }
  }
  return { content: answer.text }
}

/** `DIR`, `DIR:ro` or `DIR:rw`, as on sand's command line, and the mode when it has none. */
function mountSpec(raw, fallback) {
  const spec = typeof raw === 'string' ? raw.trim() : ''
  const suffix = /:(ro|rw)$/.exec(spec)?.[1]
  return { path: suffix ? spec.slice(0, -3) : spec, mode: suffix ?? (fallback === 'ro' ? 'ro' : 'rw') }
}

/** Every string in a tool's result, for the proxy's block messages. */
function textOf(value) {
  try {
    return typeof value === 'string' ? value : (JSON.stringify(value) ?? '')
  } catch {
    return ''
  }
}

const plugin = {
  id: 'sand',
  async setup(ctx) {
    /** Requests whose outcome the agent hears about: id → what, and in which OpenCode session. */
    const watched = new Map()
    /** Hosts asked about, and when. */
    const filed = new Map()

    const tell = async (sessionID, text, description) => {
      if (!sessionID) return
      await ctx.session.synthetic({ sessionID, text, description, resume: false }).catch(() => undefined)
    }

    const requestMount = async (sessionID, path, mode, reason) => {
      const id = await file({ kind: 'mount', path, mode, reason })
      watched.set(id, { kind: 'mount', what: path, sessionID, at: Date.now() })
    }

    const watch = async () => {
      for (const [id, item] of watched) {
        const answer = await result(id)
        if (answer === undefined) {
          if (Date.now() - item.at > RESULT_TTL_MS) watched.delete(id)
          continue
        }
        watched.delete(id)
        const message = answer.message || (answer.ok ? 'done' : 'failed')
        if (item.kind === 'mount') {
          await (answer.ok && answer.allowed
            ? tell(item.sessionID, `[sand] The user agreed and sand ${message}; it is available in the sandbox now.`, `[sand] mounted ${item.what}`)
            : tell(item.sessionID, `[sand] The directory ${item.what} was not mounted: ${message}.`, `[sand] ${item.what} not mounted`))
        } else if (answer.ok && answer.allowed) {
          await tell(
            item.sessionID,
            `[sand] The user allowed ${item.what} for this sandbox. ` +
              'Requests to it that were blocked earlier failed; retry them if they are still needed.',
            `[sand] allowed ${item.what}`,
          )
        } else {
          await tell(
            item.sessionID,
            `[sand] ${item.what} was not allowed: ${message}. Do not try to reach it another way.`,
            `[sand] ${item.what} not allowed`,
          )
        }
      }
    }
    let busy = false
    const timer = setInterval(() => {
      if (busy || watched.size === 0) return
      busy = true
      void watch().finally(() => {
        busy = false
      })
    }, WATCH_MS)

    await ctx.tool.transform(editor => {
      editor.add({
        ...MOUNT_TOOL,
        options: { codemode: false },
        execute: async (input, context) => {
          const { path, mode } = mountSpec(input?.path, input?.mode)
          if (path === '') throw new Error('Give the host directory as `path`.')
          try {
            await requestMount(context?.sessionID, path, mode, short(input?.reason))
          } catch (err) {
            throw new Error(`sand could not ask the user: ${String(err)}`)
          }
          return {
            content:
              `Asked the user to mount ${path} (${mode}). Do not wait for it: go on with other work or end your turn; ` +
              'a later message says whether it was mounted.',
          }
        },
      })
      editor.add({ ...LS_TOOL, options: { codemode: false }, execute: async () => askTool({ kind: 'tern_ls' }) })
      editor.add({
        ...CAPTURE_TOOL,
        options: { codemode: false },
        execute: async input => {
          const id = word(input?.id ?? input?.block) ?? ''
          if (!/^(?:\d+|run-\d+)$/.test(id)) throw new Error('Give a run id from host_run (e.g. "run-1") or a pane id from tern_ls as `id`.')
          return askTool({
            kind: 'host_capture',
            id,
            scrollback: input?.scrollback === true,
            lines: count(input?.lines),
            offset: count(input?.offset),
            reason: short(input?.reason),
          })
        },
      })
      editor.add({
        ...RUN_TOOL,
        options: { codemode: false },
        execute: async input => {
          const command = typeof input?.command === 'string' ? input.command.trim() : ''
          if (command === '') throw new Error('Give the command to run as `command`.')
          return askTool({
            kind: 'host_run',
            command,
            path: word(input?.cwd),
            wait: count(input?.wait),
            layout: word(input?.layout),
            beside: word(input?.beside),
            corner: word(input?.corner),
            reason: short(input?.reason),
          })
        },
      })
      editor.add({
        ...STOP_TOOL,
        options: { codemode: false },
        execute: async input => {
          const id = word(input?.id) ?? ''
          if (!/^run-\d+$/.test(id)) throw new Error('Give a run id from host_run (e.g. "run-1") as `id`.')
          return askTool({ kind: 'host_stop', id })
        },
      })
    })

    await ctx.command.transform(editor => {
      editor.add({
        name: 'mount',
        description: 'Mount a directory of this computer into the sandbox: /mount <dir>[:ro|:rw]',
        execute: async ({ sessionID, prompt }) => {
          const { path, mode } = mountSpec(prompt?.text)
          if (path === '') {
            await tell(sessionID, '[sand] Usage: /mount <dir>[:ro|:rw], such as /mount ../project:ro', '[sand] /mount usage')
            return
          }
          try {
            await requestMount(sessionID, path, mode, null)
            await tell(sessionID, `[sand] The user asked to mount ${path} (${mode}); sand confirms it on the host.`, `[sand] mount ${path}`)
          } catch (err) {
            await tell(sessionID, `[sand] sand could not be asked to mount ${path}: ${String(err)}`, '[sand] mount failed')
          }
        },
      })
    })

    await ctx.session.hook('context', event => {
      event.system.push({ type: 'text', text: IN_TERN ? TERN_HOST_CONTEXT : HOST_CONTEXT })
    })

    // A command the network policy stopped: sand asks the person whether to allow the host.
    await ctx.tool.hook('execute.after', async event => {
      const text = textOf(event.status === 'error' ? event.error : event.result)
      // Held for an sbx approval: sand asks about those itself.
      const held = hostsIn(text, NEEDS_APPROVAL)
      const blocked = [...new Set([...hostsIn(text, DEFAULT_DENY), ...hostsIn(text, LOCAL_RULE)])].filter(
        host => !held.includes(host) && !(Date.now() - (filed.get(host) ?? 0) < REASK_MS),
      )
      if (blocked.length === 0 && held.length === 0) return
      let real = blocked
      if (blocked.length > 0) {
        // Text that only names a host (a file, a web page) is no request to it: sbx's log says.
        const checked = await ask({ kind: 'blocked', hosts: blocked }, CHECK_MS).catch(() => undefined)
        try {
          const listed = checked?.ok ? JSON.parse(checked.text) : undefined
          if (Array.isArray(listed)) real = blocked.filter(host => listed.includes(host))
        } catch {}
      }
      const sessionID = event.sessionID ?? event.context?.sessionID
      for (const host of real) {
        filed.set(host, Date.now())
        try {
          const id = await file({ host, approval: null, option: null })
          watched.set(id, { kind: 'host', what: host, sessionID, at: Date.now() })
        } catch {}
      }
      const asked = [...real, ...held]
      if (asked.length === 0) return
      const note =
        `\n\n[sand] The user is being asked on the host whether to allow ${asked.join(', ')}. ` +
        'Do not retry or work around the block until told it is allowed; go on with other work or tell the user what you need.'
      try {
        const out = event.status === 'error' ? undefined : event.result
        if (typeof out?.content === 'string') event.result = { ...out, content: out.content + note }
        else if (Array.isArray(out?.content)) event.result = { ...out, content: [...out.content, { type: 'text', text: note.trim() }] }
      } catch {}
    })

    // What the agent does, for the Tern pane sand runs in: busy, waiting on the person, or idle.
    const controller = new AbortController()
    if (REPORTS) {
      const running = new Set()
      const waiting = new Map()
      let seq = 0
      let last = ''
      const report = async () => {
        const [first] = waiting.values()
        const state =
          first !== undefined ? { status: 'waiting', waiting: first } : { status: running.size > 0 ? 'busy' : 'idle', waiting: null }
        const key = `${state.status}:${state.waiting}`
        if (key === last) return
        last = key
        seq = Math.max(Date.now() * 1000, seq + 1)
        await file({ kind: 'status', ...state, seq }).catch(() => undefined)
      }
      const types = [
        'session.execution.started',
        'session.execution.succeeded',
        'session.execution.failed',
        'session.execution.interrupted',
        'permission.asked',
        'permission.replied',
        'form.created',
        'form.replied',
        'form.cancelled',
      ]
      void (async () => {
        try {
          for await (const event of ctx.event.subscribe({ types, signal: controller.signal })) {
            const data = event.data ?? {}
            switch (event.type) {
              case 'session.execution.started':
                running.add(data.sessionID)
                break
              case 'session.execution.succeeded':
              case 'session.execution.failed':
              case 'session.execution.interrupted':
                running.delete(data.sessionID)
                break
              case 'permission.asked':
                waiting.set(`p:${data.id}`, 'permission prompt')
                break
              case 'permission.replied':
                waiting.delete(`p:${data.requestID}`)
                break
              case 'form.created':
                waiting.set(`f:${data.form?.id}`, 'question')
                break
              case 'form.replied':
              case 'form.cancelled':
                waiting.delete(`f:${data.id}`)
                break
            }
            await report()
          }
        } catch {}
      })()
    }

    return () => {
      clearInterval(timer)
      controller.abort()
    }
  },
  // OpenCode 1 reads plugins through `server()`; this one is for OpenCode 2 alone.
  async server() {
    return {}
  },
}

export default plugin
