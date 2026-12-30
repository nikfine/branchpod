// From what is known to what is shown. No side effects.
import type { Answer } from './branchpod.ts'
import {
  fields,
  list,
  readFailure,
  readStatus,
  text,
  type ListedPod,
  type Status,
  type StreamedPods,
  type Usage as UsageDocument
} from './contract.ts'
import { pathKey, type Workspace } from './paths.ts'
import type { Confirmation, Current, Operation, Pod, Usage, View } from './protocol.ts'

/** What a look at the workspace that Orca shows has found. */
export type Look =
  | { state: 'looking' }
  /** `truncated`: Orca did not list all workspaces, so there may be one that is not known. */
  | { state: 'none'; truncated: boolean }
  | { state: 'not_local'; workspace: Workspace }
  | { state: 'not_a_worktree'; workspace: Workspace }
  | { state: 'looked'; workspace: Workspace; status: Status | null; usage: UsageDocument | null; failure: { code: string; message: string } | null }

export type Facts = {
  tool: View['tool']
  live: View['live']
  pods: readonly ListedPod[]
  /** What `status` says of the degraded ones, by pod id. */
  degraded: ReadonlyMap<string, Status>
  workspaces: ReadonlyMap<string, Workspace>
  /** Only while the stream runs, or it would be out of date. */
  streamed: StreamedPods | null
  look: Look
  /** By `pathKey` of the worktree. */
  operations: ReadonlyMap<string, Operation>
  confirm: Confirmation | null
}

/** Messages may repeat whatever a program printed. */
const LONGEST = 2000

export function clip(message: string): string {
  const plain = message.trim()
  return plain.length > LONGEST ? `${plain.slice(0, LONGEST)}…` : plain
}

function mebibytes(bytes: unknown): string {
  return typeof bytes === 'number' ? `${Math.floor(bytes / 1024 ** 2)} MiB` : '?'
}

/** What a `down` would do to a pod, for those who are told that they need one. */
function describeDown({ files, commands }: { files: string[]; commands: string[] }): string {
  const parts = [
    files.length > 0 ? `delete ${files.join(', ')} from the worktree with every edit made there` : [],
    commands.length > 0 ? `run the teardown of ${commands.join(', ')}, which may delete containers and their data` : []
  ].flat()
  return parts.length > 0 ? `Taking the pod down would ${parts.join(', and ')}.` : 'Taking the pod down would stop its services.'
}

/** An `up` that did not finish may have met what a pod of another home has made: the pods of a worktree have the
 *  same id in every home. */
export function warnOfOthers({ commands }: { commands: string[] }): string | null {
  return commands.length === 0
    ? null
    : 'If your terminals use another BRANCHPOD_HOME or another Docker than this plugin, that teardown may delete the containers of the pod there. Set both in the settings of the plugin first.'
}

/** What to say of a question that takes the place of `before`, which somebody may be about to answer. */
export function noteOfReplacing(before: Confirmation | null, pod: string, changed: boolean): string | null {
  if (!before) return null
  if (before.pod !== pod) return `This question takes the place of the one about ${before.name}. Nothing was deleted.`
  return changed
    ? 'This pod has changed since you were asked. Nothing was deleted: look again.'
    : 'This question takes the place of an earlier one about this pod. Nothing was deleted: look again.'
}

const OLD_SETTINGS =
  'This ran before the settings of the plugin were changed, so it may be about another home or another Docker than what is shown now.'
export function ofOldSettings(operation: Operation): Operation {
  const { details } = operation
  return details.includes(OLD_SETTINGS) ? operation : { ...operation, details: [...details, OLD_SETTINGS] }
}

/** By the path that branchpod has for the worktree, or the one that Orca has. */
function operationOf(facts: Facts, pod: ListedPod): Operation | null {
  const found = [pod.worktree, facts.workspaces.get(pod.id)?.path]
    .flatMap((path) => (path ? (facts.operations.get(pathKey(path)) ?? []) : []))
    .at(0)
  // Somebody has brought it up again since.
  return !found || (found.kind === 'down' && found.state === 'done') ? null : found
}

const baseName = (path: string): string => path.split(/[\\/]/).filter(Boolean).at(-1) ?? path

function buildPod(facts: Facts, pod: ListedPod, status: Status | null): Pod {
  const streamed = facts.streamed?.get(pod.id)
  const unfinished = status ? status.unfinished : (streamed?.unfinished ?? null)
  // While a command is at work, what is not there yet is neither a problem nor unfinished.
  const busy = pod.state === 'busy'
  const problems = status?.problems ?? (pod.error === null ? [] : [`branchpod cannot tell: ${pod.error}`])
  return {
    id: pod.id,
    name: facts.workspaces.get(pod.id)?.name ?? (pod.worktree === null ? pod.id : baseName(pod.worktree)),
    worktree: pod.worktree,
    workspace: facts.workspaces.has(pod.id),
    state: pod.state,
    unfinished: busy ? null : unfinished,
    services: streamed?.services ?? status?.services ?? [],
    ports: pod.ports,
    problems: busy ? [] : problems.map(clip),
    hint: busy || !status ? null : hintOf(status),
    operation: operationOf(facts, pod)
  }
}

/** branchpod's own hint for an unfinished pod is to run `down`, without what that deletes. */
function hintOf(status: Status): string | null {
  if (status.unfinished === null) return status.hint === null ? null : clip(status.hint)
  const command = status.unfinished === 'other' ? 'command' : `\`${status.unfinished}\``
  const warning = warnOfOthers(status)
  return clip(`The last ${command} did not finish. ${describeDown(status)}${warning === null ? '' : ` ${warning}`}`)
}

function buildCurrent(facts: Facts): Current {
  const { look } = facts
  const nothing = { name: null, path: null, pod: null, operation: null }
  if (look.state === 'looking' || look.state === 'none') {
    const message =
      look.state === 'looking'
        ? 'Looking for the workspace.'
        : look.truncated
          ? 'Orca did not tell which workspace is open: it lists only a part of them to plugins.'
          : 'No workspace is open.'
    return { ...nothing, state: look.state, message }
  }

  const { workspace } = look
  const at = { ...nothing, name: workspace.name, path: workspace.path }
  if (look.state === 'not_local') {
    return { ...at, state: 'not_local', message: 'This workspace is on another host or in WSL. The plugin works with workspaces of this computer.' }
  }
  if (look.state === 'not_a_worktree') {
    return { ...at, state: 'not_a_worktree', message: 'This workspace is a folder, not a git worktree.' }
  }
  const operation = facts.operations.get(pathKey(workspace.path)) ?? null
  const id = look.status?.pod
  const listed = id ? facts.pods.find((pod) => pod.id === id) : undefined
  if (listed) return { ...at, state: 'pod', message: '', pod: buildPod(facts, listed, look.status) }
  if (look.failure) {
    const { code, message } = look.failure
    switch (code) {
      case 'no_config':
        return { ...at, operation, state: 'no_config', message: 'This project has no branchpod.toml: it does not use branchpod.' }
      case 'config_invalid':
      case 'not_a_worktree':
        return { ...at, operation, state: code, message: clip(message) }
      default:
        return { ...at, operation, state: 'failed', message: clip(message) }
    }
  }
  return { ...at, operation, state: 'no_pod', message: 'This worktree has no pod in this branchpod home.' }
}

function buildUsage(facts: Facts): Usage {
  const known = facts.look.state === 'looked' ? facts.look.usage : null
  if (!known) return { pods: facts.pods.length, max: null, full: null }
  const full =
    known.reason === null
      ? null
      : known.reason === 'max_pods'
        ? `The limit of ${known.max} pods is reached.`
        : known.reason === 'min_free_memory'
          ? 'There is not enough free memory for another pod.'
          : `Another pod does not fit: ${known.reason}.`
  return { pods: known.pods, max: known.max, full }
}

export function buildView(facts: Facts): View {
  const current = buildCurrent(facts)
  // The result of a `down` stays readable after its pod is gone.
  const paths = [current.path, ...facts.pods.flatMap((pod) => [pod.worktree, facts.workspaces.get(pod.id)?.path])]
  const shown = new Set(paths.flatMap((path) => (path ? pathKey(path) : [])))
  return {
    tool: facts.tool,
    live: facts.live,
    usage: buildUsage(facts),
    current,
    others: facts.pods.filter((pod) => pod.id !== current.pod?.id).map((pod) => buildPod(facts, pod, facts.degraded.get(pod.id) ?? null)),
    results: [...facts.operations].filter(([key]) => !shown.has(key)).map(([, operation]) => operation),
    confirm: facts.confirm
  }
}

export type StatusBar = { text: string; tone: 'neutral' | 'warning'; tooltip: string }

const PRESS = 'Press to show the panel.'

export function buildStatusBar({ tool, live, usage }: View): StatusBar {
  if (tool.state === 'starting') return { text: 'pods', tone: 'neutral', tooltip: `branchpod. ${PRESS}` }
  if (tool.state !== 'ready') {
    const text = { missing: 'no branchpod', too_old: 'branchpod too old', schema: 'branchpod too new', failed: 'pods not known' }
    return { text: text[tool.state], tone: 'warning', tooltip: `${tool.message.slice(0, 256 - PRESS.length - 1)} ${PRESS}` }
  }
  const count = usage.max === null ? `${usage.pods}` : `${usage.pods}/${usage.max}`
  const note = usage.full ?? (live.state === 'on' || live.state === 'starting' ? '' : 'May be out of date.')
  return {
    text: `pods ${count}`,
    tone: usage.full === null ? 'neutral' : 'warning',
    tooltip: [`branchpod: ${usage.pods} ${usage.pods === 1 ? 'pod' : 'pods'}.`, note, PRESS].filter(Boolean).join(' ')
  }
}

/** The end of an `up`, and whether it was refused at a limit. */
export function upResult(name: string, path: string, answer: Answer): { operation: Operation; limit: string | null } {
  const result = (state: 'done' | 'failed', title: string, details: (string | null)[], limit: string | null = null) => ({
    operation: { kind: 'up' as const, path, state, title, details: details.flatMap((d) => (d ? clip(d) : [])) },
    limit
  })
  if (!answer.ok) return result('failed', `The pod of ${name} could not be brought up.`, [answer.problem.message])
  const failure = readFailure(answer.document)
  if (!failure) {
    const warnings = answer.document.warnings
    const some = Array.isArray(warnings) ? warnings.map(String) : []
    return result('done', `The pod of ${name} is up.`, some)
  }
  if (failure.code === 'limit_reached') {
    const { limit, threshold, actual } = fields(answer.document.admission)
    const why =
      limit === 'max_pods'
        ? `There are ${actual} pods, and max_pods is ${threshold}.`
        : limit === 'min_free_memory'
          ? `${mebibytes(actual)} of memory are free, and min_free_memory is ${mebibytes(threshold)}.`
          : failure.message
    const next = 'Take a pod down that is not needed any more. Look first at what that deletes.'
    return result('failed', `No pod for ${name}: the limit is reached.`, [why, next], why)
  }
  if (failure.code === 'incomplete' || failure.code === 'down_first') {
    const title =
      failure.code === 'incomplete'
        ? `The pod of ${name} is only half up.`
        : `The pod of ${name} must be taken down before it can be brought up again.`
    const left = readStatus(answer.document)
    return result('failed', title, [failure.message, describeDown(left), warnOfOthers(left)])
  }
  return result('failed', `The pod of ${name} was not brought up.`, [failure.message, failure.hint])
}

export function downResult(name: string, path: string, answer: Answer): Operation {
  const result = (state: 'done' | 'failed', title: string, details: (string | null)[]): Operation => ({
    kind: 'down',
    path,
    state,
    title,
    details: details.flatMap((d) => (d ? clip(d) : []))
  })
  if (!answer.ok) return result('failed', `The pod of ${name} could not be taken down.`, [answer.problem.message])
  const { document } = answer
  const failure = readFailure(document)
  if (failure) return result('failed', `The pod of ${name} was not taken down.`, [failure.message, failure.hint])
  const resources = list(document.resources)
  const about = (key: 'error' | 'notice'): string[] =>
    resources.flatMap((r) => (text(r[key]) === null ? [] : `${r.kind} ${r.name}: ${r[key]}`))
  switch (document.outcome) {
    // A notice is given only this once.
    case 'clean':
      return result('done', `The pod of ${name} is down. Nothing is left.`, about('notice'))
    case 'no_pod':
      return result('done', `There was no pod for ${name}.`, [text(document.path)])
    default:
      return result('failed', `Something of the pod of ${name} is left.`, [
        ...about('error'),
        ...about('notice'),
        text(document.state_error),
        text(document.hint)
      ])
  }
}
