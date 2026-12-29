// The worker: runs branchpod, follows its events and tells the panel and the status bar what there is to see.
// It brings nothing up or down by itself, only when a person asks for it.
import type { OrcaWorkerApi } from 'orca/worker'
import { follow, run, type Answer, type Delays, type Problem, type Program, type Stream } from './branchpod.ts'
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
  type StreamedPods
} from './contract.ts'
import { isLocal, matchPods, pathKey, type Workspace } from './paths.ts'
import type { Operation, Pod, View } from './protocol.ts'
import { buildStatusBar, buildView, downResult, upResult, type Facts, type Look } from './view.ts'

export type Options = { program: Program; delays?: Delays; times?: Partial<typeof TIMES> }

const TIMES = {
  /** Events come in bursts: look once for all of them. */
  settleMs: 200,
  /** The end of an `exec` is no event, so a busy pod is looked at again, less and less often. */
  busyMs: 2000,
  busyMaxMs: 30_000,
  /** Whether a service that ended is replaced at once is told by the next events. */
  exitedMs: 1500,
  confirmMs: 120_000,
  /** Orca gives a command 30 seconds. */
  commandMs: 20_000,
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

  // Looking.

  const ask = (args: string[]): Promise<Answer> =>
    run(program, [...args, '--json'], { signal: AbortSignal.any([stopping.signal, AbortSignal.timeout(times.lookMs)]) })

  /** The workspace that Orca shows, and all those that branchpod on this computer can have pods for. */
  async function workspacesNow(): Promise<{ local: Workspace[]; look: Look }> {
    const [context, { workspaces }] = await Promise.all([
      orca.host.call('workspace.readContext'),
      orca.host.call('workspace.list')
    ])
    // branchpod takes a folder inside a worktree for that worktree, which is not what is shown.
    const local = workspaces.filter((one) => one.kind === 'worktree' && isLocal(one))
    const focused = workspaces.find((one) => one.id === context?.workspaceId)
    if (!focused) return { local, look: { state: 'none' } }
    const workspace = { id: focused.id, name: focused.name, path: focused.path }
    if (!isLocal(focused)) return { local, look: { state: 'not_local', workspace } }
    if (focused.kind !== 'worktree') return { local, look: { state: 'not_a_worktree', workspace } }
    return { local, look: { state: 'looked', workspace, status: null, usage: null, failure: null } }
  }

  async function lookCloser(look: Look): Promise<Look> {
    if (look.state !== 'looked') return look
    const { path } = look.workspace
    const [status, usage] = await Promise.all([ask(['status', path]), ask(['usage', path])])
    const failed = (answer: Answer) =>
      answer.ok ? readFailure(answer.document) : { code: 'failed', message: answer.problem.message }
    return {
      ...look,
      status: status.ok && !failed(status) ? readStatus(status.document) : null,
      usage: usage.ok ? readUsage(usage.document) : null,
      // `usage` reads the configuration, `status` does not.
      failure: failed(usage) ?? failed(status)
    }
  }

  const TOOL_STATES = { missing: 'missing', usage: 'too_old', schema: 'schema', failed: 'failed' } as const
  const toolProblem = ({ state, message }: Problem): View['tool'] => ({ state: TOOL_STATES[state], message })

  let busyTimer: ReturnType<typeof setTimeout> | undefined
  let busyDelay = times.busyMs

  async function lookAround(): Promise<void> {
    const [{ local, look }, listed] = await Promise.all([workspacesNow(), ask(['ls'])])
    if (stopping.signal.aborted) return
    const failure = listed.ok ? readFailure(listed.document) : null
    if (!listed.ok || failure) {
      facts.tool = listed.ok ? { state: 'failed', message: failure?.message ?? '' } : toolProblem(listed.problem)
      facts.pods = []
      facts.look = look
      return
    }
    const pods = readList(listed.document)
    const [workspaces, closer] = await Promise.all([matchPods(pods, local), lookCloser(look)])
    if (stopping.signal.aborted) return
    Object.assign(facts, { pods, workspaces, look: closer, tool: { state: 'ready', message: '' } })

    clearTimeout(busyTimer)
    if (pods.some((pod) => pod.state === 'busy')) {
      busyTimer = after(busyDelay, () => void refresh())
      busyDelay = Math.min(busyDelay * 2, times.busyMaxMs)
    } else {
      busyDelay = times.busyMs
    }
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
      })
      .then(() => {
        looking = null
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
  function connect(): void {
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
      options.delays
    )
  }
  /** A person asks to look again: one more try with a branchpod that may have been installed since. */
  async function lookAgain(): Promise<View> {
    if (!stream || facts.live.state === 'retrying') connect()
    await refresh()
    return view
  }

  // Up and down.

  /** Runs one command at a time for a worktree. Resolves with its result; rejects if another one runs. */
  async function operate(kind: Operation['kind'], name: string, path: string): Promise<Operation> {
    const key = pathKey(path)
    if (facts.operations.get(key)?.state === 'running') {
      throw refused(`branchpod is at work on ${name} already.`)
    }
    const title = kind === 'up' ? `Bringing up the pod of ${name}…` : `Taking down the pod of ${name}…`
    const running: Operation = { kind, path, state: 'running', title, details: [] }
    facts.operations.set(key, running)
    show()
    const answer = await run(program, [kind, path, '--json'], {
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
    // What went well shows in the pod itself, unless there is something to read.
    if (kind === 'up' && operation.state === 'done' && operation.details.length === 0) facts.operations.delete(key)
    else facts.operations.set(key, operation)
    await refresh()
    return operation
  }

  /** For a panel: it does not wait, as the view tells how it goes. */
  function begin(kind: Operation['kind'], name: string, path: string): null {
    operate(kind, name, path).catch((error) => orca.log(describe(error)))
    return null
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
  function setConfirmation(confirm: Facts['confirm']): void {
    clearTimeout(confirmTimer)
    facts.confirm = confirm
    if (confirm) confirmTimer = after(times.confirmMs, () => setConfirmation(null))
    show()
  }

  async function askForDown(id: string): Promise<void> {
    const { name, worktree } = podToActOn(id)
    const answer = await ask(['status', worktree])
    // Without the list of what goes, nobody can agree to it.
    const failure = answer.ok ? readFailure(answer.document) : answer.problem
    if (!answer.ok || failure) throw refused(`What ${name} has is not known. ${failure?.message}`)
    const status = readStatus(answer.document)
    if (status.pod !== id) {
      void refresh()
      throw refused('This pod is not there any more.')
    }
    if (status.health === 'busy') throw refused(`branchpod is at work on ${name}. Wait until it is done.`)
    setConfirmation({ pod: id, name, worktree, files: status.files, commands: status.commands })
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
    return begin('up', pod?.name ?? current.name ?? path, path)
  })
  orca.panels.handle('down.ask', async ({ pod }) => {
    await askForDown(pod)
    return null
  })
  orca.panels.handle('down.cancel', () => {
    setConfirmation(null)
    return null
  })
  orca.panels.handle('down.confirm', ({ pod }) => {
    const { confirm } = facts
    if (confirm?.pod !== pod) throw refused('This was not asked for, or too long ago. Ask again.')
    setConfirmation(null)
    return begin('down', confirm.name, confirm.worktree)
  })
  orca.panels.handle('operation.dismiss', ({ path }) => {
    const key = pathKey(path)
    if (facts.operations.get(key)?.state !== 'running') facts.operations.delete(key)
    show()
    return null
  })
  orca.panels.handle('logs.open', async ({ pod, service }) => {
    await openLog(pod, service)
    return null
  })

  // Commands of the palette. Orca shows the text they return.

  const summary = ({ tool, usage, others, current }: View): string => {
    if (tool.state !== 'ready') return tool.message
    const pods = [...(current.pod ? [current.pod] : []), ...others]
    const count = `${usage.pods} ${usage.pods === 1 ? 'pod' : 'pods'}${usage.max === null ? '' : ` of at most ${usage.max}`}.`
    return [count, usage.full, ...pods.map((pod) => `${pod.name}: ${pod.state}`)].filter(Boolean).join('\n')
  }
  /** The view of a branchpod that answers. */
  const readyView = async (): Promise<View> => {
    const now = await lookAgain()
    if (now.tool.state !== 'ready') throw new Error(now.tool.message)
    return now
  }

  orca.commands.register('branchpod.refresh', async () => summary(await lookAgain()))
  orca.commands.register('branchpod.up', async () => {
    const { current } = await readyView()
    if (current.path === null || current.name === null || !['pod', 'no_pod'].includes(current.state)) return current.message
    const text = ({ title, details }: Operation): string => [title, ...details].join('\n')
    const work = operate('up', current.name, current.pod?.worktree ?? current.path)
    let waiting = true
    const late = new Promise<string>((resolve) =>
      after(times.commandMs, () => {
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

  connect()
  show()
  void refresh()

  return {
    /** An `up` or `down` at work is not interrupted: half a pod is worse than one nobody reported. */
    stop() {
      stopping.abort()
      stream?.stop()
      for (const timer of timers) clearTimeout(timer)
    }
  }
}

let running: ReturnType<typeof start> | null = null

export default function activate(orca: OrcaWorkerApi): void {
  running = start(orca, { program: ['branchpod'] })
}

export function deactivate(): void {
  running?.stop()
  running = null
}
