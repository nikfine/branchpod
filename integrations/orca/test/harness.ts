// Orca as far as the worker uses it, and the worker with a branchpod that answers with recorded documents.
import assert from 'node:assert/strict'
import { afterEach } from 'node:test'
import type { OrcaWorkerApi } from 'orca/worker'
import type { Program } from '../src/branchpod.ts'
import type { Fields } from '../src/contract.ts'
import type { View } from '../src/protocol.ts'
import { start } from '../src/worker.ts'
import { alive, events, recorded, StandIn, until, work, type Answers, type Recorded } from './recorded.ts'

export type Row = { id: string; kind: string; name: string; path: string; hostId: string | null }

export const FEATURE: Row = { id: 'ws-1', kind: 'worktree', name: 'feature', path: work('feature-x'), hostId: 'local' }
export const BRANCH: Row = { id: 'ws-2', kind: 'worktree', name: 'branch', path: work('ветка-é'), hostId: 'local' }
export const FIX: Row = { id: 'ws-3', kind: 'worktree', name: 'fix', path: work('fix'), hostId: null }
export const PLAIN: Row = { id: 'ws-4', kind: 'folder', name: 'notes', path: work('notes'), hostId: 'local' }
export const REMOTE: Row = { id: 'ws-5', kind: 'worktree', name: 'remote', path: '/home/a', hostId: 'ssh:box' }

export const FEATURE_POD = 'feature-x-6c98015e'

/** As a branchpod answers where feature-x and another worktree have pods and fix has none. */
export const TWO: Answers = {
  ls: recorded('ls-two'),
  usage: recorded('usage-free'),
  [`status ${FEATURE.path}`]: recorded('status-healthy'),
  [`status ${FIX.path}`]: recorded('status-no-pod')
}

type Handler = (input: never) => unknown

/** The parts of Orca that the worker uses. */
export class Orca {
  focused: Row | null
  broken = false
  /** Why it does not open a workspace. */
  closed: string | null = null
  truncated = false
  rows: Row[] = [FEATURE, BRANCH, FIX, PLAIN, REMOTE]
  settings: Record<string, unknown> = { branchpodHome: '', environment: '' }
  posts: View[] = []
  calls: { method: string; params: Fields }[] = []
  logs: string[] = []
  handlers = new Map<string, Handler>()
  commands = new Map<string, () => Promise<unknown>>()
  #changed: ((payload: unknown) => void)[] = []
  #set: (() => void)[] = []

  constructor(focused: Row | null) {
    this.focused = focused
  }

  context(): Fields | null {
    return this.focused && { workspaceId: this.focused.id, branch: 'b', displayName: this.focused.name, terminals: [] }
  }

  api = {
    host: {
      call: async (method: string, params: Fields = {}) => {
        this.calls.push({ method, params })
        if (this.broken) throw new Error('rate limited')
        if (method === 'workspace.readContext') return this.context()
        if (method === 'workspace.list') return { workspaces: this.rows, truncated: this.truncated }
        if (method === 'workspace.open' && this.closed !== null) throw new Error(this.closed)
        return {}
      }
    },
    panels: {
      post: (_event: string, view: View) => void this.posts.push(view),
      handle: (name: string, handler: Handler) => void this.handlers.set(name, handler)
    },
    commands: { register: (id: string, run: () => Promise<unknown>) => void this.commands.set(id, run) },
    events: { on: (_event: string, then: (payload: unknown) => void) => void this.#changed.push(then) },
    settings: {
      get: async () => {
        if (this.broken) throw new Error('rate limited')
        return this.settings
      },
      onDidChange: (then: () => void) => void this.#set.push(then)
    },
    log: (line: string) => void this.logs.push(line)
  } as unknown as OrcaWorkerApi

  changed(): void {
    for (const then of this.#changed) then({ context: this.context() })
  }

  set(settings: Record<string, unknown>): void {
    this.settings = settings
    for (const then of this.#set) then()
  }

  callsOf(method: string): Fields[] {
    return this.calls.flatMap((call) => (call.method === method ? [call.params] : []))
  }

  async request(name: string, input?: unknown): Promise<unknown> {
    const handler = this.handlers.get(name)
    assert.ok(handler, name)
    return handler(input as never)
  }

  /** The answer to a question of `down`: the one that is open, if no other is given. */
  answer(question = this.view.confirm?.id ?? 'none'): Promise<unknown> {
    return this.request('down.confirm', { question })
  }

  get view(): View {
    const last = this.posts.at(-1)
    assert.ok(last)
    return last
  }

  /** Waits for a view that is as asked. */
  async sees<T>(what: string, look: (view: View) => T | false | null | undefined): Promise<T> {
    return until(what, () => (this.posts.length > 0 ? look(this.view) : null))
  }
}

const DELAYS = { firstMs: 50, maxMs: 200, steadyMs: 60_000 }
const TIMES = { settleMs: 20, exitedMs: 250, againMs: 100, againMaxMs: 400, readMs: 0 }

const running: { worker: { stop(): void }; standIn: StandIn }[] = []
afterEach(async () => {
  for (const { worker, standIn } of running.splice(0)) {
    worker.stop()
    await until('branchpod to end', () => standIn.calls().every(({ pid }) => !alive(pid)))
    standIn.remove()
  }
})

export function launch(
  answers: Answers,
  { focused = FEATURE as Row | null, settings = {} as Record<string, unknown>, times = {} as Partial<typeof TIMES> & Record<string, number>, program = null as Program | null, clipboard = [] as Program[], cli = null as Program | null } = {}
) {
  const standIn = new StandIn(answers)
  const orca = new Orca(focused)
  Object.assign(orca.settings, settings)
  if (focused && !orca.rows.some((row) => row.path === focused.path)) orca.rows.push(focused)
  // Never the programs of the system or of Orca: clipboard and window are those of the person who runs the tests.
  const worker = start(orca.api, { program: program ?? standIn.program, clipboard, orca: cli, delays: DELAYS, times: { ...TIMES, ...times } })
  running.push({ worker, standIn })
  return { standIn, orca, worker }
}

export const snapshot = (): Fields => events()[0] as Fields
export const looked = (view: View): boolean => view.tool.state === 'ready' && view.current.state !== 'looking'

/** An event about the pod of feature-x. */
export function about(kind: string, more: Fields = {}): Fields {
  return { schema: 1, event: kind, pod: { id: FEATURE_POD, worktree: FEATURE.path }, ...more }
}
/** What `status` says after another pod was made in the same worktree, which has more to lose. */
export function madeAgain(): Recorded {
  const status = structuredClone(recorded('status-healthy'))
  ;(status.document.resources as Fields[]).push(
    { kind: 'file', name: 'data', status: 'live', data: { type: 'dir' } },
    { kind: 'command', name: 'database', status: 'live', data: {} }
  )
  return status
}
export function busyPod(): Recorded {
  const status = structuredClone(recorded('status-busy'))
  // The recorded one is of another pod.
  ;(status.document.pod as Fields).id = FEATURE_POD
  return status
}
export const exited = (name: string, state = 'exited'): Fields =>
  about('service.exited', { service: { name, state, exit: { code: 3 } } })
export const started = (name: string): Fields => about('service.started', { service: { name, state: 'running' } })
