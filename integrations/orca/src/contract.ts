// What the plugin reads of the `--json` documents and events of branchpod (docs/commands.md). Fields and
// values it does not know are passed over; only another `schema` means that it cannot read them at all.

export const SCHEMA = 1

export type Fields = Record<string, unknown>

/** The object `value`, or an empty one: a missing field then reads as missing, not as an exception. */
export function fields(value: unknown): Fields {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as Fields) : {}
}

export function list(value: unknown): Fields[] {
  return Array.isArray(value) ? value.map(fields) : []
}

export function text(value: unknown): string | null {
  return typeof value === 'string' ? value : null
}

export function number(value: unknown): number | null {
  return typeof value === 'number' ? value : null
}

/** Its `schema` is not the one the plugin was written for. */
export class SchemaError extends Error {}

/** One document. Throws a `SchemaError`, or another error if it is no document at all. */
export function parseDocument(json: string): Fields {
  const document = fields(JSON.parse(json))
  if (document.schema === undefined) throw new Error('no `schema` in the document')
  if (document.schema !== SCHEMA) {
    throw new SchemaError(
      `branchpod answers with schema ${JSON.stringify(document.schema)}, and this plugin reads schema ${SCHEMA}. Update the plugin.`
    )
  }
  return document
}

export type ServiceInfo = { name: string; state: string; exit: string | null }

function exitText(value: unknown): string | null {
  const { code, signal } = fields(value)
  if (number(code) !== null) return `code ${code}`
  return number(signal) !== null ? `signal ${signal}` : null
}

/** A service of an event or a snapshot. */
export function readService(value: unknown): ServiceInfo {
  const service = fields(value)
  return {
    name: text(service.name) ?? '?',
    state: text(service.state) ?? 'unknown',
    exit: exitText(service.exit)
  }
}

/** A row of `ls`. */
export type ListedPod = {
  id: string
  worktree: string | null
  state: string
  ports: { name: string; port: number }[]
  error: string | null
}

export function readList(document: Fields): ListedPod[] {
  return list(document.pods).flatMap((pod) => {
    const id = text(pod.id)
    if (id === null) return []
    return {
      id,
      worktree: text(pod.worktree),
      state: text(pod.state) ?? 'unknown',
      ports: Object.entries(fields(pod.ports)).flatMap(([name, port]) => {
        const value = number(port)
        return value === null ? [] : { name, port: value }
      }),
      error: text(fields(pod.error).code)
    }
  })
}

export type Unfinished = 'up' | 'down' | 'other'

function readUnfinished(value: unknown): Unfinished | null {
  if (value === undefined || value === null) return null
  return value === 'up' || value === 'down' ? value : 'other'
}

/** The answer of `status`, as far as it is shown. */
export type Status = {
  pod: string | null
  unfinished: Unfinished | null
  health: string | null
  problems: string[]
  hint: string | null
  services: ServiceInfo[]
  /** Files and directories that `down` deletes, as opposed to links, which it only removes. */
  files: string[]
  /** Commands whose teardown `down` may run. */
  commands: string[]
  /** Another one after the pod was changed or made again. With the same names it is told by its processes and by
   *  what its commands printed; of a pod that has neither, only the events tell. */
  identity: string
}

export function readStatus(document: Fields): Status {
  const pod = fields(document.pod)
  const health = fields(document.health)
  const resources = list(document.resources).filter((r) => r.status !== 'destroyed')
  const named = (kind: string): Fields[] => resources.filter((r) => r.kind === kind)
  const names = (some: Fields[]): string[] => some.flatMap((r) => text(r.name) ?? [])
  return {
    pod: text(pod.id),
    unfinished: readUnfinished(pod.unfinished),
    health: text(health.state),
    problems: list(health.problems).map((problem) => {
      const resource = resources.find((r) => r.kind === problem.kind && r.name === problem.name)
      const why = text(resource?.error) ?? text(fields(resource?.runtime).error)
      const how = text(problem.state) ?? text(problem.status) ?? 'not as it should be'
      return `${problem.kind} ${problem.name}: ${how}${why === null ? '' : ` (${why})`}`
    }),
    hint: text(health.hint),
    services: named('service').map((r) => {
      const runtime = fields(r.runtime)
      return readService({ name: r.name, state: runtime.state, exit: runtime.exit })
    }),
    files: names(named('file').filter((r) => fields(r.data).type !== 'link')),
    commands: names(named('command')),
    identity: JSON.stringify([pod.id, pod.unfinished, resources.map((r) => [r.kind, r.name, r.data])])
  }
}

/** The answer of `usage`. */
export type Usage = { pods: number; max: number | null; reason: string | null }

export function readUsage(document: Fields): Usage | null {
  if (document.usage === undefined) return null
  const usage = fields(document.usage)
  return {
    pods: Object.keys(fields(usage.pods)).length,
    max: number(usage.max_pods),
    reason: text(usage.reason)
  }
}

export type Failure = { code: string; message: string; hint: string | null }

/** `null` if the command did its work. */
export function readFailure(document: Fields): Failure | null {
  if (document.error === undefined) return null
  const error = fields(document.error)
  return {
    code: text(error.code) ?? 'failed',
    message: text(error.message) ?? 'no message',
    hint: text(error.hint)
  }
}

/** What the event stream tells about a pod. */
export type StreamedPod = { services: ServiceInfo[]; unfinished: Unfinished | null }
export type StreamedPods = ReadonlyMap<string, StreamedPod>

/** The pods after `event`. An event of a kind that is not known changes nothing. */
export function applyEvent(pods: StreamedPods, event: Fields): StreamedPods {
  if (event.event === 'snapshot') {
    return new Map(
      list(event.pods).flatMap((shown): [string, StreamedPod][] => {
        const pod = fields(shown.pod)
        const id = text(pod.id)
        // `unfinished` of a busy pod is no failure: that command is still at work.
        const unfinished = shown.state === 'failed' ? (readUnfinished(pod.unfinished) ?? 'other') : null
        return id === null ? [] : [[id, { services: list(shown.services).map(readService), unfinished }]]
      })
    )
  }
  const pod = fields(event.pod)
  const id = text(pod.id)
  if (id === null) return pods

  const next = new Map(pods)
  const old = pods.get(id) ?? { services: [], unfinished: null }
  const withServices = (some: ServiceInfo[]): StreamedPod => {
    const services = old.services.map((s) => some.find((one) => one.name === s.name) ?? s)
    return { ...old, services: [...services, ...some.filter((s) => !old.services.some((o) => o.name === s.name))] }
  }
  switch (event.event) {
    case 'service.started':
    case 'service.exited':
      return next.set(id, withServices([readService(event.service)]))
    case 'supervisor.exited':
      return next.set(id, withServices(list(event.services).map(readService)))
    case 'pod.up':
      return next.set(id, { ...old, unfinished: null })
    case 'pod.failed':
      return next.set(id, { ...old, unfinished: readUnfinished(pod.unfinished) ?? 'other' })
    case 'pod.down':
    case 'gc.cleaned':
      next.delete(id)
      return next
    default:
      return pods
  }
}
