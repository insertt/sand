import { expect, mock, test } from 'claude-code/testing'
import type { On } from 'claude-code'

const BAND = {
  plugin: 'sand',
  component: 'AbovePrompt',
  props: { hasSurvey: false, isWorking: false, maxRows: 20, bodyColumns: 100, scroll: { offset: 0, bodyRows: 20 }, view: {} },
} as const
const DIR = '/home/agent/.sand-policy'
const REQUESTS = '/home/agent/.sand-requests'
const BLOCKED = 'Blocked by network policy: domain example.com:443\n  detail: no matching allow rule'

/**
 * The bridge directory as files in memory; what the mod writes lands there too.
 * sand answers a check of blocked hosts at once, as if sbx logged `logged`
 * (every host when not given), and takes the request away.
 */
const bridge = (
  on: On,
  files: Record<string, string>,
  toasts: string[] = [],
  notes: string[] = [],
  env: Record<string, string> = {},
  logged?: string[],
  checks: string[][] = [],
) => {
  mock.env(on, { HOME: '/home/agent', SANDBOX_NAME: 'claude-proj', ...env })
  on('ui.notify', (_, e) => {
    notes.push(e.text)
    return { value: { isSent: true, channel: 'iterm2' } }
  })
  on('ui.toast', (_, e) => {
    toasts.push(e.text)
    return { value: undefined }
  })
  // The engine's own band: nothing.
  on('ui.render', ($, e) => {
    const { Text } = $.ui.resolve(e)
    return <Text>engine</Text>
  })
  on('fs.read', (_, e) =>
    e.path in files ? { value: files[e.path] as string } : Promise.reject(new Error(`ENOENT: ${e.path}`)),
  )
  on('fs.write', (_, e) => {
    const request = e.path.startsWith(`${REQUESTS}/`) ? (JSON.parse(e.text) as { kind?: string; hosts?: string[] }) : {}
    if (request.kind === 'blocked') {
      const hosts = request.hosts ?? []
      checks.push(hosts)
      const blocked = hosts.filter(h => logged === undefined || logged.includes(h))
      const id = e.path.split('/').pop() as string
      files[`${DIR}/results/${id}`] = JSON.stringify({ ok: true, allowed: true, message: 'checked', text: JSON.stringify(blocked) })
      return { value: undefined }
    }
    files[e.path] = e.text
    return { value: undefined }
  })
  return files
}

test('a blocked host gets a row, the model is told to wait, and Allow asks sand', async ($, on) => {
  const notes: string[] = []
  const files = bridge(on, {}, [], notes)
  on('tool.call', () => ({ result: {}, text: BLOCKED }))

  const ran = await $.tool.call({ tool: 'Bash', command: 'curl https://example.com' })
  expect(ran.context?.[0]).toMatch(/being asked whether to allow example.com:443/)

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect((await ui.find({ type: 'Text', text: /example.com:443/ }))?.text).toBe('example.com:443')
  const allow = (await ui.findAll({ type: 'Button' })).find(b => b.props.label === 'Allow for this sandbox')
  await ui.press({ key: allow?.key as string })

  expect(notes).toEqual(['claude-proj is blocked from reaching example.com:443. Answer in Claude Code.'])
  const [path, request] = Object.entries(files).find(([p]) => p.startsWith(`${REQUESTS}/`)) ?? []
  expect(path).toMatch(new RegExp(`^${REQUESTS}/[0-9a-f-]+\\.json$`))
  expect(JSON.parse(request as string)).toEqual({ host: 'example.com:443', approval: null, option: null })
  expect(await ui.find({ type: 'Text', text: /answer in sand's dialog/ })).toBeDefined()
  await ui.unmount()
})

test('a host the output only names, which sbx never blocked, gets no row', async ($, on) => {
  const toasts: string[] = []
  const checks: string[][] = []
  const files = bridge(on, {}, toasts, [], {}, ['pypi.org'], checks)
  const text = `${BLOCKED}\nBlocked by network policy: domain pypi.org\nApproval required for example.com:443.`
  on('tool.call', () => ({ result: {}, text }))

  const ran = await $.tool.call({ tool: 'Bash', command: 'cat src/network.rs' })
  expect(checks).toEqual([['example.com:443', 'pypi.org']])
  expect(ran.context?.[0]).toMatch(/being asked whether to allow pypi.org\. /)
  expect(toasts).toEqual(['Sandbox blocked pypi.org: allow or dismiss it above the prompt'])
  expect(Object.keys(files).some(p => p.startsWith(`${REQUESTS}/`))).toBe(false)

  // Shown already: not checked again.
  await $.tool.call({ tool: 'Bash', command: 'cat src/network.rs' })
  expect(checks).toEqual([['example.com:443', 'pypi.org'], ['example.com:443']])
})

test('a host an earlier refusal blocks can be allowed again', async ($, on) => {
  const files = bridge(on, {})
  on('tool.call', () => ({ result: {}, text: 'HTTP/1.1 403 Forbidden\nBlocked by local rule for example.com:443' }))

  const ran = await $.tool.call({ tool: 'Bash', command: 'curl https://example.com' })
  expect(ran.context?.[0]).toMatch(/being asked whether to allow example.com:443/)

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.find({ type: 'Text', text: /deny rule/ })).toBeDefined()
  const lift = (await ui.findAll({ type: 'Button' })).find(b => b.props.label === 'Lift the deny rule and allow')
  await ui.press({ key: lift?.key as string })
  const request = Object.entries(files).find(([p]) => p.startsWith(`${REQUESTS}/`))?.[1]
  expect(JSON.parse(request as string)).toEqual({ host: 'example.com:443', approval: null, option: null })
  await ui.unmount()
})

test('an sbx approval offers its own options, and a result clears the row and tells the model', async ($, on) => {
  const clock = mock.clock(on)
  const session = mock.session(on)
  const pending = { approvals: [{ id: 'ap-1', host: 'pypi.org', options: [{ id: 'once', label: 'Allow once' }, { id: 'deny', label: 'Deny' }] }] }
  const toasts: string[] = []
  const files = bridge(on, { [`${DIR}/pending.json`]: JSON.stringify(pending) }, toasts)
  on('session.start', (_, e) => ({ cwd: e.cwd }))

  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1600)
  await clock.settle()

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  const labels = (await ui.findAll({ type: 'Button' })).map(b => b.props.label)
  expect(labels).toEqual(['Allow once', 'Deny'])
  const once = (await ui.findAll({ type: 'Button' })).find(b => b.props.label === 'Allow once')
  await ui.press({ key: once?.key as string })

  const [path, request] = Object.entries(files).find(([p]) => p.startsWith(`${REQUESTS}/`)) ?? []
  expect(JSON.parse(request as string)).toEqual({ host: 'pypi.org', approval: 'ap-1', option: 'once' })
  const id = (path as string).split('/').pop()
  files[`${DIR}/results/${id}`] = JSON.stringify({ ok: true, allowed: true, message: 'pypi.org allowed' })
  await clock.advance(1600)
  await clock.settle()

  expect(await ui.find({ type: 'Text', text: /pypi.org/ })).toBeUndefined()
  expect(toasts.at(-1)).toBe('pypi.org allowed')
  const note = JSON.stringify(session.appended().at(-1)?.message)
  expect(note).toMatch(/allowed pypi.org/)
  await ui.unmount()
})

test('the agent asks to mount a directory, the user picks read-only, and the result reaches the model', async ($, on) => {
  const clock = mock.clock(on)
  const session = mock.session(on)
  const files = bridge(on, {})
  const registered: string[] = []
  on('tool.register', (_, e) => {
    registered.push(e.name)
    return { value: { tool: `mcp__sand__${e.name}` } }
  })
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  expect(registered).toEqual(['request_mount', 'tern_ls', 'host_capture', 'host_run', 'host_stop'])

  // The command line's syntax: the suffix names the mode.
  const ran = await $.tool.call({ tool: 'mcp__sand__request_mount', path: '~/notes:ro', reason: 'the user asked' })
  // The engine takes a plugin tool's result as text (or content blocks), never an object.
  expect(typeof ran.result).toBe('string')
  expect(ran.result).toMatch(/Asked the user to mount ~\/notes \(ro\)/)
  const empty = await $.tool.call({ tool: 'mcp__sand__request_mount', path: ' ' })
  expect(empty.deny).toBe('Give the host directory as `path`.')

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.find({ type: 'Text', text: /asks to mount this host directory: the user asked/ })).toBeDefined()
  const buttons = await ui.findAll({ type: 'Button' })
  expect(buttons.map(b => b.props.label)).toEqual(['Mount read-only', 'Mount read-write', 'Dismiss'])
  await ui.press({ key: buttons[0]?.key as string })

  const [path, request] = Object.entries(files).find(([p]) => p.startsWith(`${REQUESTS}/`)) ?? []
  expect(JSON.parse(request as string)).toEqual({ kind: 'mount', path: '~/notes', mode: 'ro', reason: 'the user asked' })
  const id = (path as string).split('/').pop()
  files[`${DIR}/results/${id}`] = JSON.stringify({
    ok: true,
    allowed: true,
    message: 'mounted /Users/me/notes (ro) at /Users/me/notes',
  })
  await clock.advance(1600)
  await clock.settle()

  const note = JSON.stringify(session.appended().at(-1)?.message)
  expect(note).toMatch(/sand mounted \/Users\/me\/notes \(ro\) at \/Users\/me\/notes; it is available/)
  await ui.unmount()
})

test("Tern panes are read through sand's MCP server, which waits for the answer", async ($, on) => {
  bridge(on, {})
  const runs: { argv: readonly string[]; timeoutMs?: number }[] = []
  let answer = { content: [{ type: 'text', text: 'line 1\nline 2' }], isError: false }
  on('process.run', (_, e) => {
    runs.push({ argv: e.argv, timeoutMs: e.init?.timeoutMs })
    return { value: { exitCode: 0, stdout: `${JSON.stringify(answer)}\n`, stderr: '' } }
  })

  const read = await $.tool.call({ tool: 'mcp__sand__host_capture', id: '43', scrollback: true, lines: 50, offset: 1.5, reason: 'the log' })
  expect(read.result).toBe('line 1\nline 2')
  expect(runs[0]?.argv).toEqual([
    'node',
    '/home/agent/.local/share/sand/mcp/sand.mjs',
    'call',
    'host_capture',
    JSON.stringify({ id: '43', scrollback: true, lines: 50, reason: 'the log' }),
  ])
  expect(runs[0]?.timeoutMs).toBeGreaterThan(300_000)

  answer = { content: [{ type: 'text', text: 'reading pane 43: declined on the host' }], isError: false }
  const declined = await $.tool.call({ tool: 'mcp__sand__host_capture', id: 'run-1' })
  expect(declined.result).toBe('reading pane 43: declined on the host')

  answer = { content: [{ type: 'text', text: 'sand does not run in a Tern pane' }], isError: true }
  const listed = await $.tool.call({ tool: 'mcp__sand__tern_ls' })
  expect(listed.deny).toBe('sand does not run in a Tern pane')
  expect(runs.at(-1)?.argv.slice(2)).toEqual(['call', 'tern_ls', '{}'])

  const bad = await $.tool.call({ tool: 'mcp__sand__host_capture', id: 'eko-logs/tail' })
  expect(bad.deny).toBe('Give a run id from host_run (e.g. "run-1") or a pane id from tern_ls as `id`.')
  expect(runs).toHaveLength(3)

  answer = { content: [{ type: 'text', text: 'stopped `npm run dev` (run-2)' }], isError: false }
  const stopped = await $.tool.call({ tool: 'mcp__sand__host_stop', id: ' run-2 ' })
  expect(stopped.result).toBe('stopped `npm run dev` (run-2)')
  expect(runs.at(-1)?.argv.slice(2)).toEqual(['call', 'host_stop', JSON.stringify({ id: 'run-2' })])
  const pane = await $.tool.call({ tool: 'mcp__sand__host_stop', id: '43' })
  expect(pane.deny).toBe('Give a run id from host_run (e.g. "run-1") as `id`.')
  expect(runs).toHaveLength(4)
})

test("when sand asks in its Tern dialog, blocked hosts and mounts go to it at once", async ($, on) => {
  const toasts: string[] = []
  const files = bridge(on, {}, toasts, [], { SAND_ASK_ON_HOST: '1' })
  on('tool.call', () => ({ result: {}, text: BLOCKED }))
  await $.tool.call({ tool: 'Bash', command: 'curl https://example.com' })
  await $.tool.call({ tool: 'mcp__sand__request_mount', path: '~/notes:ro', reason: 'the docs' })

  const filed = Object.entries(files)
    .filter(([p]) => p.startsWith(`${REQUESTS}/`))
    .map(([, text]) => JSON.parse(text))
  expect(filed).toEqual([
    { host: 'example.com:443', approval: null, option: null },
    { kind: 'mount', path: '~/notes', mode: 'ro', reason: 'the docs' },
  ])
  expect(toasts.filter(t => t.includes("answer in sand's dialog"))).toHaveLength(2)

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.findAll({ type: 'Button' })).toHaveLength(0)
  expect(await ui.findAll({ type: 'Text', text: /answer in sand's dialog/ })).toHaveLength(2)
  await ui.unmount()
})

const COMPOSE = {
  model: 'claude-opus-5-5',
  promptModel: 'claude-opus-5-5',
  surfaces: ['terminal'],
  tools: [],
  outputStyle: null,
  traits: [],
} as const
const engineSections = (on: On) =>
  on('prompt.compose', () => ({ sections: [{ id: 'intro', text: 'You are Claude Code.', scope: 'shared' as const }] }))

test('host_run goes through sand, and the agent hears about Tern panes when in Tern', async ($, on) => {
  bridge(on, {}, [], [], { SAND_ASK_ON_HOST: '1' })
  engineSections(on)
  const runs: (readonly string[])[] = []
  on('process.run', (_, e) => {
    runs.push(e.argv)
    const answer = { content: [{ type: 'text', text: 'Started `docker compose logs -f` in the background (id "run-1")' }], isError: false }
    return { value: { exitCode: 0, stdout: JSON.stringify(answer), stderr: '' } }
  })
  const ran = await $.tool.call({ tool: 'mcp__sand__host_run', command: ' docker compose logs -f ', wait: 10, reason: 'the error' })
  expect(ran.result).toMatch(/run-1/)
  expect(runs[0]?.slice(2)).toEqual(['call', 'host_run', JSON.stringify({ command: 'docker compose logs -f', wait: 10, reason: 'the error' })])
  await $.tool.call({ tool: 'mcp__sand__host_run', command: 'npm run dev', layout: 'down', beside: 77, corner: ' ' })
  expect(runs[1]?.slice(3)).toEqual(['host_run', JSON.stringify({ command: 'npm run dev', layout: 'down', beside: '77' })])
  expect((await $.tool.call({ tool: 'mcp__sand__host_run', command: '' })).deny).toBe('Give the command to run as `command`.')

  const composed = await $.prompt.compose(COMPOSE)
  const host = composed.sections.find(s => s.id === 'sand:host')
  expect(host?.text).toMatch(/host_run/)
  expect(host?.text).toMatch(/tern_ls/)
  expect(host?.scope).toBe('session')
})

test('outside Tern the agent hears about host_run without Tern panes', async ($, on) => {
  bridge(on, {})
  engineSections(on)
  const composed = await $.prompt.compose(COMPOSE)
  const host = composed.sections.find(s => s.id === 'sand:host')
  expect(host?.text).toMatch(/host_run/)
  expect(host?.text).not.toMatch(/tern_ls/)
})

test("sand's question about a newer image is asked above the prompt, and the answer names it", async ($, on) => {
  const clock = mock.clock(on)
  const toasts: string[] = []
  const notes: string[] = []
  const asked = {
    id: 'q1',
    question: "A newer nightly image is available for sandbox 'claude-proj'\n\nThe sandbox runs an older build.",
    yes: 'Download',
    no: 'Skip this build',
  }
  const files = bridge(on, { [`${DIR}/question.json`]: JSON.stringify(asked) }, toasts, notes)
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1600)
  await clock.settle()

  expect(toasts.at(-1)).toMatch(/sand asks: A newer nightly image is available/)
  expect(notes.at(-1)).toMatch(/Answer in Claude Code/)
  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.find({ type: 'Text', text: /The sandbox runs an older build/ })).toBeDefined()
  const buttons = await ui.findAll({ type: 'Button' })
  expect(buttons.map(b => b.props.label)).toEqual(['Download', 'Skip this build'])
  await ui.press({ key: buttons[1]?.key as string })

  const request = Object.entries(files).find(([p]) => p.startsWith(`${REQUESTS}/`))?.[1]
  expect(JSON.parse(request as string)).toEqual({ kind: 'answer', question: 'q1', said: 'no' })
  expect(await ui.find({ type: 'Text', text: /answered/ })).toBeDefined()

  // sand takes the question down once it has the answer.
  delete files[`${DIR}/question.json`]
  await clock.advance(1600)
  await clock.settle()
  expect(await ui.find({ type: 'Text', text: /newer nightly image/ })).toBeUndefined()
  await ui.unmount()
})

test("a question another session asks is not shown in this one", async ($, on) => {
  const clock = mock.clock(on)
  const toasts: string[] = []
  const notes: string[] = []
  const asked = { id: 'q2', question: 'Restart sand on it now?', yes: 'Restart now', no: 'Later', session: '99' }
  bridge(on, { [`${DIR}/question.json`]: JSON.stringify(asked) }, toasts, notes, { SAND_SESSION: '4242' })
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1600)
  await clock.settle()

  expect(toasts.some(t => /sand asks/.test(t))).toBe(false)
  expect(notes).toEqual([])
  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.find({ type: 'Text', text: /Restart sand/ })).toBeUndefined()
  await ui.unmount()
})

test('when sand cannot ask on the host, the row stays with what to run there', async ($, on) => {
  const clock = mock.clock(on)
  const files = bridge(on, {})
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  on('tool.call', () => ({ result: {}, text: BLOCKED }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.tool.call({ tool: 'Bash', command: 'curl https://example.com' })

  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  const allow = (await ui.findAll({ type: 'Button' })).find(b => b.props.label === 'Allow for this sandbox')
  await ui.press({ key: allow?.key as string })
  const path = Object.keys(files).find(p => p.startsWith(`${REQUESTS}/`)) as string
  const message =
    'sand could not ask on the host (there is no graphical session on the host); to allow example.com:443, ' +
    'run on the host: `sand allow --name claude-proj --host example.com:443`'
  files[`${DIR}/results/${path.split('/').pop()}`] = JSON.stringify({ ok: false, allowed: false, message })
  await clock.advance(1600)
  await clock.settle()

  expect((await ui.find({ type: 'Text', text: /sand allow --name claude-proj/ }))?.text).toBe(message)
  const buttons = await ui.findAll({ type: 'Button' })
  expect(buttons.map(b => b.props.label)).toEqual(['Dismiss'])
  await ui.press({ key: buttons[0]?.key as string })
  expect(await ui.find({ type: 'Text', text: /example.com:443/ })).toBeUndefined()
  await ui.unmount()
})

test('in a session sand names, what the agent does is reported to sand, in order', async ($, on) => {
  const files = bridge(on, {}, [], [], { SAND_SESSION: '4242' })
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.state({ status: 'busy' })
  await $.session.state({ status: 'waiting', waitingFor: 'permission prompt' })
  await $.session.state({ status: 'idle' })

  const reports = Object.entries(files)
    .filter(([p]) => p.startsWith(`${REQUESTS}/`))
    .map(([, text]) => JSON.parse(text) as { seq: number })
    .sort((a, b) => a.seq - b.seq)
  expect(reports.map(({ seq: _, ...r }) => r)).toEqual([
    { kind: 'status', status: 'busy', waiting: null, session: '4242' },
    { kind: 'status', status: 'waiting', waiting: 'permission prompt', session: '4242' },
    { kind: 'status', status: 'idle', waiting: null, session: '4242' },
  ])
  expect(new Set(reports.map(r => r.seq)).size).toBe(3)
})

test('outside Tern a named session files no status reports', async ($, on) => {
  const files = bridge(on, {}, [], [], { SAND_SESSION: '4242', SAND_REPORT_STATUS: '0' })
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.state({ status: 'busy' })
  expect(Object.keys(files).filter(p => p.startsWith(`${REQUESTS}/`))).toEqual([])
})

test("requests name the session, so that sand asks in that session's pane", async ($, on) => {
  const files = bridge(on, {}, [], [], { SAND_SESSION: '4242', SAND_ASK_ON_HOST: '1' })
  on('tool.call', () => ({ result: {}, text: 'HTTP/1.1 403 Forbidden\nBlocked by local rule for example.com:443' }))
  const runs: (readonly string[])[] = []
  on('process.run', (_, e) => {
    runs.push(e.argv)
    const answer = { content: [{ type: 'text', text: 'ran' }], isError: false }
    return { value: { exitCode: 0, stdout: JSON.stringify(answer), stderr: '' } }
  })
  await $.tool.call({ tool: 'Bash', command: 'curl https://example.com' })
  const request = Object.entries(files)
    .map(([p, text]) => (p.startsWith(`${REQUESTS}/`) ? (JSON.parse(text) as Record<string, unknown>) : undefined))
    .find(r => r?.host !== undefined)
  expect(request).toEqual({ host: 'example.com:443', approval: null, option: null, session: '4242' })

  await $.tool.call({ tool: 'mcp__sand__host_run', command: 'docker ps' })
  expect(runs[0]?.slice(2)).toEqual(['call', 'host_run', JSON.stringify({ command: 'docker ps', session: '4242' })])
})

test('without a session named, nothing is reported', async ($, on) => {
  const files = bridge(on, {})
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.state({ status: 'busy' })
  expect(Object.keys(files).filter(p => p.startsWith(`${REQUESTS}/`))).toEqual([])
})
