// The worker: runs branchpod, follows its events and tells the panel and the status bar what there is to see.
// It brings nothing up or down by itself, only when a person asks for it.
import { randomUUID } from 'node:crypto'
import type { OrcaWorkerApi } from 'orca/worker'
import { follow, run, type Answer, type Delays, type Problem, type Program, type Stream, type Variables } from './branchpod.ts'
import { copyPort, systemPrograms } from './clipboard.ts'
import {
  applyEvent,
  fields,
  readFailure,
  readList,
  readService,
  readStatus,
  readUsage,
  text,
  type Fields,
  type ListedPod,
  type Status,
  type StreamedPods
} from './contract.ts'
import { isLocal, matchPods, pathKey, type Workspace } from './paths.ts'
import type { Operation, Pod, View } from './protocol.ts'
import { readSettings } from './settings.ts'
import { orcaProgram, showPanel } from './show-panel.ts'
import {
  buildStatusBar,
  buildView,
  downResult,
  noteOfReplacing,
  ofOldSettings,
  upResult,
  warnOfOthers,
  type Facts,
  type Look
} from './view.ts'

export type Options = {
  program: Program
  /** Those that put a text on the clipboard. */
  clipboard: readonly Program[]
  /** That of the Orca that runs this worker, if it is known. */
  orca: Program | null
  delays?: Delays
  times?: Partial<typeof TIMES>
}

const TIMES = {
  /** Events come in bursts: look once for all of them. */
  settleMs: 200,
  /** The end of an `exec` is no event, so a busy pod is looked at again, less and less often. So is
   *  whatever could not be looked at. */
  againMs: 2000,
  againMaxMs: 30_000,
  /** Whether a service that ended is replaced at once is told by the next events. */
  exitedMs: 1500,
  confirmMs: 120_000,
  /** Nobody has read a question sooner. A second press may land on one that has just taken the place of another. */
  readMs: 1000,
  /** Orca gives a command 30 seconds, from its beginning. */
  commandMs: 20_000,
  /** For why other pods are degraded: all that is shown waits for it. Longer than the 3 seconds that branchpod itself
   *  gives a supervisor to answer before it says that one hangs. */
  reasonMs: 5000,
  /** For a program that puts a port on the clipboard: a person waits for it. */
  copyMs: 2000,
  /** For the program of Orca to show the panel. */
  openMs: 10_000,
  /** For commands that only look. `up` and `down` take as long as they take. */
  lookMs: 30_000
}

/** What branchpod allows in the name of a service. The name goes into the command line of a terminal, where
 *  a shell reads it, so nothing else gets there. */
const SERVICE_NAME = /^[a-z][a-z0-9_-]{0,63}$/

const refused = (message: string): Error => Object.assign(new Error(message), { code: 'conflict' })
const describe = (error: unknown): string => (error instanceof Error ? error.message : String(error))

export function start(orca: OrcaWorkerApi, options: Options): { stop(): void } {
  const { program } = options
  const times = { ...TIMES, ...options.times }
  const stopping = new AbortController()
  const timers = new Set<ReturnType<typeof setTimeout>>()
  const after = (ms: number, then: () => void): ReturnType<typeof setTimeout> => {
    const timer = setTimeout(() => {
      timers.delete(timer)
      then()
    }, ms)
    timers.add(timer)
    return timer
  }

  const facts: Facts & { operations: Map<string, Operation> } = {
    tool: { state: 'starting', message: 'Looking for branchpod.' },
    live: { state: 'starting', message: '' },
    pods: [],
    degraded: new Map(),
    workspaces: new Map(),
    streamed: null,
    look: { state: 'looking' },
    operations: new Map(),
    confirm: null
  }

  // Showing.

  let view = buildView(facts)
  let shown = ''
  let statusBar = ''
  const show = (): void => {
    if (stopping.signal.aborted) return
    view = buildView(facts)
    const next = JSON.stringify(view)
    if (next !== shown) {
      shown = next
      orca.panels.post('view.changed', view)
    }
    const bar = buildStatusBar(view)
    const nextBar = JSON.stringify(bar)
    if (nextBar !== statusBar) {
      statusBar = nextBar
      orca.host.call('statusBar.update', { id: 'pods', ...bar }).catch((error) => orca.log(`status bar: ${describe(error)}`))
    }
  }
  let toShow = false
  function showSoon(): void {
    if (toShow) return
    toShow = true
    after(times.settleMs, () => {
      toShow = false
      show()
    })
  }
  const notify = (title: string, body: string): void => {
    orca.host.call('notifications.show', { title, body }).catch((error) => orca.log(`notification: ${describe(error)}`))
  }

  // Settings.

  /** `unread`: Orca did not tell them, so there may be some. */
  type Configured = { variables: Variables } | { problem: string; unread: boolean }

  async function configure(): Promise<Configured> {
    let settings: Record<string, unknown>
    try {
      settings = await orca.settings.get()
    } catch (error) {
      return { problem: `Orca did not tell the settings of the plugin: ${describe(error)}`, unread: true }
    }
    try {
      return { variables: readSettings(settings) }
    } catch (error) {
      return { problem: `Nothing is run until the settings of the plugin are corrected. ${describe(error)}`, unread: false }
    }
  }
  let configured = configure()

  /** Without its settings branchpod is not run at all: it could act on the pods of another home. */
  async function runConfigured(args: string[], options: { signal?: AbortSignal; onProgress?(line: string): void }): Promise<Answer> {
    const now = await configured
    if ('problem' in now) return { ok: false, problem: { state: 'failed', message: now.problem } }
    return run(program, [...args, '--json'], { ...options, variables: now.variables })
  }

  // Looking.

  const ask = (args: string[], ms = times.lookMs): Promise<Answer> =>
    runConfigured(args, { signal: AbortSignal.any([stopping.signal, AbortSignal.timeout(ms)]) })

  /** The workspace that Orca shows, and all those that branchpod on this computer can have pods for. */
  async function workspacesNow(): Promise<{ local: Workspace[]; look: Look }> {
    const [context, { workspaces, truncated }] = await Promise.all([
      orca.host.call('workspace.readContext'),
      orca.host.call('workspace.list')
    ])
    // branchpod takes a folder inside a worktree for that worktree, which is not what is shown.
    const local = workspaces.filter((one) => one.kind === 'worktree' && isLocal(one))
    const focused = workspaces.find((one) => one.id === context?.workspaceId)
    if (!focused) return { local, look: { state: 'none', truncated: truncated && context !== null } }
    const workspace = { id: focused.id, name: focused.name, path: focused.path }
    if (!isLocal(focused)) return { local, look: { state: 'not_local', workspace } }
    if (focused.kind !== 'worktree') return { local, look: { state: 'not_a_worktree', workspace } }
    return { local, look: { state: 'looked', workspace, status: null, usage: null, failure: null } }
  }

  async function lookCloser(look: Look): Promise<{ look: Look; answered: boolean }> {
    if (look.state !== 'looked') return { look, answered: true }
    const { path } = look.workspace
    const [status, usage] = await Promise.all([ask(['status', path]), ask(['usage', path])])
    const failed = (answer: Answer) =>
      answer.ok ? readFailure(answer.document) : { code: 'failed', message: answer.problem.message }
    const closer: Look = {
      ...look,
      status: status.ok && !failed(status) ? readStatus(status.document) : null,
      usage: usage.ok ? readUsage(usage.document) : null,
      // `usage` reads the configuration, `status` does not.
      failure: failed(usage) ?? failed(status)
    }
    return { look: closer, answered: status.ok && usage.ok }
  }

  /** `ls` has only the state. Why a pod is degraded is told by `status`, one call for each such pod. */
  async function lookAtDegraded(pods: ListedPod[]): Promise<Map<string, Status>> {
    const found = await Promise.all(
      pods.map(async ({ id, state, worktree }): Promise<[string, Status][]> => {
        if (state !== 'degraded' || worktree === null) return []
        const answer = await ask(['status', worktree], times.reasonMs)
        if (!answer.ok || readFailure(answer.document)) return []
        const status = readStatus(answer.document)
        return status.pod === id ? [[id, status]] : []
      })
    )
    return new Map(found.flat())
  }

  const TOOL_STATES = { missing: 'missing', usage: 'too_old', schema: 'schema', failed: 'failed' } as const
  const toolProblem = ({ state, message }: Problem): View['tool'] => ({ state: TOOL_STATES[state], message })

  /** What the stream was started with; `null` to start it with the next look. */
  let connected: Promise<Configured> | null = null

  /** Whether to look again soon. */
  async function lookAround(): Promise<boolean> {
    let now = await configured
    if ('problem' in now && now.unread) {
      configured = configure()
      now = await configured
    }
    const mine = configured
    const outdated = (): boolean => stopping.signal.aborted || configured !== mine
    if (outdated()) return false
    if ('problem' in now) {
      facts.tool = { state: 'failed', message: now.problem }
      return now.unread
    }
    if (connected !== mine) {
      connected = mine
      connect(now.variables)
    }

    const [{ local, look }, listed] = await Promise.all([workspacesNow(), ask(['ls'])])
    if (outdated()) return false
    const failure = listed.ok ? readFailure(listed.document) : null
    if (!listed.ok || failure) {
      facts.tool = listed.ok ? { state: 'failed', message: failure?.message ?? '' } : toolProblem(listed.problem)
      facts.pods = []
      facts.look = look
      return facts.tool.state === 'failed'
    }
    const pods = readList(listed.document)
    // The one of the open workspace is looked at anyway.
    const open = look.state === 'looked' ? pathKey(look.workspace.path) : null
    const others = pods.filter((pod) => pod.worktree === null || pathKey(pod.worktree) !== open)
    const [workspaces, closer, degraded] = await Promise.all([matchPods(pods, local), lookCloser(look), lookAtDegraded(others)])
    if (outdated()) return false
    Object.assign(facts, { pods, degraded, workspaces, look: closer.look, tool: { state: 'ready', message: '' } })
    // Another one with the same id may come. The question was not about that.
    if (facts.confirm && !pods.some((pod) => pod.id === facts.confirm?.pod)) setConfirmation(null)
    return !closer.answered || pods.some((pod) => pod.state === 'busy')
  }

  let againTimer: ReturnType<typeof setTimeout> | undefined
  let againDelay = times.againMs
  function lookLater(again: boolean): void {
    clearTimeout(againTimer)
    if (again && !stopping.signal.aborted) againTimer = after(againDelay, () => void refresh())
    againDelay = again ? Math.min(againDelay * 2, times.againMaxMs) : times.againMs
  }

  let looking: Promise<void> | null = null
  let next: Promise<void> | null = null
  /** Resolves after a look that began after the call. Never rejects. */
  function refresh(): Promise<void> {
    if (stopping.signal.aborted) return Promise.resolve()
    if (looking) {
      next ??= looking.then(() => {
        next = null
        return refresh()
      })
      return next
    }
    looking = lookAround()
      .catch((error) => {
        orca.log(`could not look: ${describe(error)}`)
        facts.tool = { state: 'failed', message: `Orca did not tell its workspaces: ${describe(error)}` }
        return true
      })
      .then((again) => {
        looking = null
        lookLater(again)
        show()
      })
    return looking
  }

  let settling = false
  function refreshSoon(): void {
    if (settling) return
    settling = true
    after(times.settleMs, () => {
      settling = false
      void refresh()
    })
  }

  // Following.

  /** Services that ended, by pod, until it is clear that they stay so. */
  const ended = new Map<string, { worktree: string; services: Map<string, string> }>()

  function noteExit(event: Fields): void {
    const pod = fields(event.pod)
    const id = text(pod.id)
    if (id === null) return
    if (event.event === 'pod.down' || event.event === 'gc.cleaned') ended.delete(id)
    const service = readService(event.service)
    if (event.event === 'service.started') ended.get(id)?.services.delete(service.name)
    // `stopped` is the work of a `down`.
    if (event.event !== 'service.exited' || !['exited', 'gone'].includes(service.state)) return
    const known = ended.get(id)
    const how = service.exit === null ? 'It is not known how.' : `It exited with ${service.exit}.`
    if (known) {
      known.services.set(service.name, how)
      return
    }
    ended.set(id, { worktree: text(pod.worktree) ?? id, services: new Map([[service.name, how]]) })
    after(times.exitedMs, () => {
      const now = ended.get(id)
      ended.delete(id)
      if (!now || now.services.size === 0) return
      const names = [...now.services.keys()]
      const name = facts.workspaces.get(id)?.name ?? now.worktree
      const [only] = now.services.values()
      notify(
        names.length === 1 ? `Service ${names[0]} of ${name} ended` : `${names.length} services of ${name} ended`,
        names.length === 1 ? `${only}\n${now.worktree}` : `${names.join(', ')}\n${now.worktree}`
      )
    })
  }

  let stream: Stream | null = null
  function connect(variables: Variables): void {
    stream?.stop()
    facts.live = { state: 'starting', message: '' }
    facts.streamed = null
    let pods: StreamedPods = new Map()
    stream = follow(
      program,
      {
        onEvent(event) {
          if (event.event === 'heartbeat') return
          pods = applyEvent(pods, event)
          facts.streamed = pods
          facts.live = { state: 'on', message: '' }
          noteExit(event)
          // What was asked about is gone, or may have changed.
          if (['pod.down', 'gc.cleaned', 'pod.up'].includes(String(event.event)) && fields(event.pod).id === facts.confirm?.pod) {
            setConfirmation(null)
          }
          show()
          refreshSoon()
        },
        onEnd(problem, retryMs) {
          facts.streamed = null
          if (retryMs !== null) {
            orca.log(problem.message)
            facts.live = { state: 'retrying', message: problem.message }
          } else {
            stream = null
            facts.live =
              problem.state === 'usage'
                ? { state: 'unsupported', message: problem.message }
                : { state: 'schema', message: problem.message }
          }
          show()
        }
      },
      { delays: options.delays, variables }
    )
  }
  /** A person asks to look again: one more try with a branchpod that may have been installed since. */
  async function lookAgain(): Promise<View> {
    if (!stream || facts.live.state === 'retrying') connected = null
    await refresh()
    return view
  }

  // Up and down.

  /** The keys of a worktree among the operations: Orca and branchpod may spell its path differently. */
  function keysOf(path: string): string[] {
    const key = pathKey(path)
    const spellings = facts.pods.map((pod) =>
      [pod.worktree, facts.workspaces.get(pod.id)?.path].flatMap((one) => (one ? pathKey(one) : []))
    )
    return [key, ...(spellings.find((some) => some.includes(key)) ?? [])]
  }
  function refuseAtWork(name: string, path: string): void {
    if (keysOf(path).some((key) => facts.operations.get(key)?.state === 'running')) {
      throw refused(`This plugin is still bringing ${name} up or taking it down. Wait until it is done.`)
    }
  }

  /** Runs one command at a time for a worktree. Throws if another one runs; the promise never rejects. */
  function operate(kind: Operation['kind'], name: string, path: string): Promise<Operation> {
    refuseAtWork(name, path)
    for (const key of keysOf(path)) facts.operations.delete(key)
    return carryOut(kind, name, path)
  }
  async function carryOut(kind: Operation['kind'], name: string, path: string): Promise<Operation> {
    const key = pathKey(path)
    const title = kind === 'up' ? `Bringing up the pod of ${name}…` : `Taking down the pod of ${name}…`
    const running: Operation = { kind, path, state: 'running', title, details: [] }
    const settings = configured
    facts.operations.set(key, running)
    show()
    const answer = await runConfigured([kind, path], {
      onProgress(line) {
        running.details = [line.slice(0, 200)]
        showSoon()
      }
    })
    let operation: Operation
    if (kind === 'up') {
      const result = upResult(name, path, answer)
      operation = result.operation
      if (result.limit !== null) notify(operation.title, result.limit)
    } else {
      operation = downResult(name, path, answer)
    }
    if (configured !== settings) operation = ofOldSettings(operation)
    // What went well shows in the pod itself, unless there is something to read.
    if (kind === 'up' && operation.state === 'done' && operation.details.length === 0) facts.operations.delete(key)
    else facts.operations.set(key, operation)
    await refresh()
    return operation
  }

  const allPods = (): Pod[] => [...(view.current.pod ? [view.current.pod] : []), ...view.others]

  function podToActOn(id: string): Pod & { worktree: string } {
    const pod = allPods().find((one) => one.id === id)
    if (!pod) throw refused('This pod is not there any more.')
    const { worktree } = pod
    if (worktree === null) throw refused('The worktree of this pod is not known.')
    return { ...pod, worktree }
  }

  let confirmTimer: ReturnType<typeof setTimeout> | undefined
  /** `Status.identity` of what was asked about. */
  let askedAbout = ''
  let askedAt = 0
  function setConfirmation(confirm: Facts['confirm'], identity = ''): void {
    clearTimeout(confirmTimer)
    facts.confirm = confirm
    askedAbout = identity
    askedAt = performance.now()
    if (confirm) confirmTimer = after(times.confirmMs, () => setConfirmation(null))
    show()
  }

  async function statusForDown(id: string, name: string, worktree: string): Promise<Status> {
    const answer = await ask(['status', worktree])
    // Without the list of what goes, nobody can agree to it.
    const failure = answer.ok ? readFailure(answer.document) : answer.problem
    if (!answer.ok || failure) throw refused(`What ${name} has is not known. ${failure?.message}`)
    const status = readStatus(answer.document)
    if (status.pod !== id) {
      setConfirmation(null)
      void refresh()
      throw refused('This pod is not there any more.')
    }
    return status
  }
  /** Every question is a new one, also about the same pod: an answer counts only for what was on the screen. */
  function showQuestion(pod: string, name: string, worktree: string, status: Status): void {
    const { files, commands, identity } = status
    const note = noteOfReplacing(facts.confirm, pod, identity !== askedAbout)
    const warning = status.unfinished === null ? null : warnOfOthers(status)
    setConfirmation({ id: randomUUID(), pod, name, worktree, files, commands, note, warning }, identity)
  }
  const busy = (name: string): Error => refused(`branchpod is at work on ${name}. Wait until it is done.`)

  async function askForDown(id: string): Promise<void> {
    const { name, worktree } = podToActOn(id)
    refuseAtWork(name, worktree)
    const settings = configured
    const status = await statusForDown(id, name, worktree)
    if (configured !== settings) throw refused('The settings of the plugin were changed meanwhile. Ask again.')
    if (status.health === 'busy') throw busy(name)
    showQuestion(id, name, worktree, status)
  }

  let checking: Facts['confirm'] = null
  /** Runs `down` if the pod is still the one that was asked about, and asks anew if not. */
  async function confirmDown(question: string): Promise<void> {
    const { confirm } = facts
    if (!confirm) throw refused('This was not asked for, or too long ago. Ask again.')
    if (confirm.id !== question) {
      throw refused('Another question has taken the place of the one you answered. Nothing was deleted: read the new one.')
    }
    // Pressed twice.
    if (checking === confirm) return
    if (performance.now() - askedAt < times.readMs) {
      throw refused('This question has only just come. Nothing was deleted: read it, then press again.')
    }
    checking = confirm
    try {
      const { pod: id, name, worktree } = confirm
      refuseAtWork(name, worktree)
      const identity = askedAbout
      const status = await statusForDown(id, name, worktree)
      if (facts.confirm !== confirm) throw refused('The pod has changed, or the question was closed. Ask again.')
      if (status.health === 'busy') {
        showQuestion(id, name, worktree, status)
        throw busy(name)
      }
      if (status.identity !== identity) {
        showQuestion(id, name, worktree, status)
        return
      }
      void operate('down', name, worktree)
      setConfirmation(null)
    } finally {
      checking = null
    }
  }

  async function openLog(id: string, service: string): Promise<void> {
    const pod = allPods().find((one) => one.id === id)
    const workspace = facts.workspaces.get(id)
    if (!pod?.services.some((one) => one.name === service)) throw refused('This service is not there any more.')
    if (!workspace) throw refused('Orca has no workspace for this pod to open a terminal in.')
    if (!SERVICE_NAME.test(service)) throw refused('This is no name of a service.')
    // The terminal starts in the worktree, so its path need not be quoted for a shell that is not known.
    await orca.host.call('terminal.create', {
      workspaceId: workspace.id,
      title: `${service} log`,
      command: `branchpod logs -f ${service}`
    })
  }

  async function openWorkspace(id: string): Promise<void> {
    const workspace = facts.workspaces.get(id)
    if (!workspace) throw refused('Orca has no workspace for this pod any more.')
    await orca.host.call('workspace.open', { workspaceId: workspace.id })
  }

  /** One after the other, so that the port that was pressed last is the one that stays. */
  let copying: Promise<unknown> = Promise.resolve()
  async function copy(id: string, name: string): Promise<void> {
    const port = allPods().find((one) => one.id === id)?.ports.find((one) => one.name === name)
    if (!port) throw refused('This port is not there any more.')
    const now = await configured
    if ('problem' in now) throw refused(now.problem)
    const { variables } = now
    const work = copying.then(() =>
      copyPort(port.port, options.clipboard, { variables, ms: times.copyMs, signal: stopping.signal })
    )
    copying = work.catch(() => {})
    const problem = await work
    if (problem !== null) throw refused(problem)
  }

  // Requests of the panel.

  orca.panels.handle('view.get', () => {
    void refresh()
    return view
  })
  orca.panels.handle('view.refresh', lookAgain)
  orca.panels.handle('pod.up', ({ path }) => {
    const pod = allPods().find((one) => one.worktree === path)
    const { current } = view
    if (!pod && (current.path !== path || current.state !== 'no_pod')) throw refused('This worktree is not shown any more.')
    void operate('up', pod?.name ?? current.name ?? path, path)
    return null
  })
  orca.panels.handle('down.ask', async ({ pod }) => {
    await askForDown(pod)
    return null
  })
  orca.panels.handle('down.cancel', () => {
    setConfirmation(null)
    return null
  })
  orca.panels.handle('down.confirm', async ({ question }) => {
    await confirmDown(question)
    return null
  })
  orca.panels.handle('operation.dismiss', ({ path }) => {
    const key = pathKey(path)
    if (facts.operations.get(key)?.state !== 'running') facts.operations.delete(key)
    show()
    return null
  })
  orca.panels.handle('workspace.open', async ({ pod }) => {
    await openWorkspace(pod)
    return null
  })
  orca.panels.handle('logs.open', async ({ pod, service }) => {
    await openLog(pod, service)
    return null
  })
  orca.panels.handle('port.copy', async ({ pod, name }) => {
    await copy(pod, name)
    return null
  })

  // Commands of the palette. Orca shows the text they return.

  const summary = ({ tool, usage, others, current }: View): string => {
    if (tool.state !== 'ready') return tool.message
    const pods = [...(current.pod ? [current.pod] : []), ...others]
    const count = `${usage.pods} ${usage.pods === 1 ? 'pod' : 'pods'}${usage.max === null ? '' : ` of at most ${usage.max}`}.`
    return [count, usage.full, ...pods.map((pod) => `${pod.name}: ${pod.state}`)].filter(Boolean).join('\n')
  }
  /** The view of a branchpod that answers, and how long Orca still waits for the command. After that it has told
   *  the person that the command failed, so nothing may begin any more. */
  const readyView = async (): Promise<{ current: View['current']; leftMs: number }> => {
    const deadline = Date.now() + times.commandMs
    const { tool, current } = await lookAgain()
    const leftMs = deadline - Date.now()
    if (leftMs <= 0) throw refused('branchpod took too long to answer, so nothing was started. Try again.')
    if (tool.state !== 'ready') throw new Error(tool.message)
    return { current, leftMs }
  }

  orca.commands.register('branchpod.open', async () => {
    const looked = lookAgain()
    try {
      await showPanel(options.orca, AbortSignal.any([stopping.signal, AbortSignal.timeout(times.openMs)]))
      return 'The branchpod panel is open.'
    } catch (error) {
      orca.log(`The panel could not be shown: ${describe(error)}`)
      return summary(await looked)
    }
  })
  orca.commands.register('branchpod.refresh', async () => summary(await lookAgain()))
  orca.commands.register('branchpod.up', async () => {
    const { current, leftMs } = await readyView()
    if (current.path === null || current.name === null || !['pod', 'no_pod'].includes(current.state)) return current.message
    const text = ({ title, details }: Operation): string => [title, ...details].join('\n')
    const work = operate('up', current.name, current.pod?.worktree ?? current.path)
    let waiting = true
    const late = new Promise<string>((resolve) =>
      after(leftMs, () => {
        waiting = false
        resolve(`Bringing up the pod of ${current.name} takes longer. The branchpod panel shows how it goes.`)
      })
    )
    const done = work.then((operation) => {
      // Nobody reads the result of the command any more. The limit has a notification of its own.
      if (!waiting && operation.state === 'failed') notify(operation.title, operation.details[0] ?? '')
      return text(operation)
    })
    return Promise.race([done, late])
  })
  orca.commands.register('branchpod.down', async () => {
    const { current } = await readyView()
    if (!current.pod) return current.message
    await askForDown(current.pod.id)
    return `Nothing is deleted yet. Confirm in the branchpod panel that the pod of ${current.pod.name} is to go.`
  })
  orca.commands.register('branchpod.logs', async () => {
    const { current } = await readyView()
    if (!current.pod) return current.message
    const { id, services } = current.pod
    if (services.length === 0) return 'This pod has no services.'
    if (services.length > 1) {
      return `This pod has several services: ${services.map((one) => one.name).join(', ')}. Choose one in the branchpod panel.`
    }
    await openLog(id, services[0]!.name)
    return 'The log is open in a new terminal tab.'
  })

  // The event also comes when terminals are opened or renamed.
  let focused: string | null | undefined
  orca.events.on('workspace.changed', ({ context }) => {
    const id = context?.workspaceId ?? null
    if (id === focused) return
    focused = id
    void refresh()
  })

  /** With another home, nothing that was known holds any more. */
  orca.settings.onDidChange(() => {
    stream?.stop()
    stream = null
    configured = configure()
    Object.assign(facts, { tool: { state: 'starting', message: 'Looking for branchpod.' }, pods: [], streamed: null, look: { state: 'looking' } })
    for (const [key, one] of facts.operations) {
      if (one.state !== 'running') facts.operations.set(key, ofOldSettings(one))
    }
    setConfirmation(null)
    void refresh()
  })

  show()
  void refresh()

  return {
    /** An `up` or `down` at work is not ended here: half a pod is worse than one nobody reported. On Windows it
     *  still ends with the process of the worker, which Orca ends soon after this. */
    stop() {
      stopping.abort()
      stream?.stop()
      for (const timer of timers) clearTimeout(timer)
    }
  }
}

let running: ReturnType<typeof start> | null = null

export default function activate(orca: OrcaWorkerApi): void {
  running = start(orca, { program: ['branchpod'], clipboard: systemPrograms(), orca: orcaProgram() })
}

export function deactivate(): void {
  running?.stop()
  running = null
}
