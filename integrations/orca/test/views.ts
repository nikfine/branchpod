// The states of the panel, made of the recorded documents by the code of the worker.
import { applyEvent, readList, readStatus, readUsage, type StreamedPods } from '../src/contract.ts'
import type { Workspace } from '../src/paths.ts'
import type { View } from '../src/protocol.ts'
import { buildView, downResult, noteOfReplacing, upResult, warnOfOthers, type Facts, type Look } from '../src/view.ts'
import { pathKey } from '../src/paths.ts'
import { document, events, recorded, work } from './recorded.ts'

const feature: Workspace = { id: 'ws-1', name: 'feature', path: work('feature-x') }
const branch: Workspace = { id: 'ws-2', name: 'a-branch-with-a-name-that-is-much-too-long-for-the-card', path: work('ветка-é') }
const fix: Workspace = { id: 'ws-3', name: 'fix', path: work('fix') }

function looked(workspace: Workspace, status: string, more: Partial<Extract<Look, { state: 'looked' }>> = {}): Look {
  return {
    state: 'looked',
    workspace,
    status: readStatus(document(status)),
    usage: readUsage(document('usage-free')),
    failure: null,
    ...more
  }
}

function view(changes: Partial<Facts>): View {
  const pods = changes.pods ?? readList(document('ls-two'))
  return buildView({
    tool: { state: 'ready', message: '' },
    live: { state: 'on', message: '' },
    pods,
    degraded: new Map(),
    workspaces: new Map(pods.flatMap((pod) => (pod.worktree === feature.path ? [[pod.id, feature]] : []))),
    streamed: null,
    look: looked(feature, 'status-healthy'),
    operations: new Map(),
    confirm: null,
    ...changes
  })
}

const failure = (state: View['tool']['state'], message: string): View =>
  view({ tool: { state, message }, pods: [], look: { state: 'none', truncated: false } })

const noPod = looked(fix, 'status-no-pod')
const answer = (name: string) => ({ ok: true as const, ...recorded(name) })
const operation = (path: string, one: View['results'][number]) => new Map([[pathKey(path), one]])

const question = {
  id: 'question-1',
  pod: readStatus(document('status-healthy')).pod ?? '',
  name: feature.name,
  worktree: feature.path,
  files: ['.env'],
  commands: ['app'],
  note: null,
  warning: null
}

function streamed(): StreamedPods {
  let pods: StreamedPods = new Map()
  for (const event of events().slice(0, 1)) pods = applyEvent(pods, event)
  return pods
}

/** The pod of another workspace, which is degraded, next to a healthy one. */
function otherDegraded(): Partial<Facts> {
  const pods = readList(document('ls-two')).map((pod) => (pod.worktree === branch.path ? { ...pod, state: 'degraded' } : pod))
  const other = pods.find((pod) => pod.worktree === branch.path)
  const own = pods.find((pod) => pod.worktree === feature.path)
  if (!other || !own) throw new Error('ls-two has other pods')
  return {
    pods,
    degraded: new Map([[other.id, readStatus(document('status-degraded'))]]),
    workspaces: new Map([
      [own.id, feature],
      [other.id, branch]
    ])
  }
}

/** The pod of the feature worktree as `ls` has it when `status` answers with `name`. */
function own(name: string, state: string): Partial<Facts> {
  const status = readStatus(document(name))
  const [pod] = readList(document('ls-two')).filter((one) => one.worktree === feature.path)
  if (!pod || status.pod === null) throw new Error(`${name} has no pod`)
  return { pods: [{ ...pod, id: status.pod, state }], look: looked(feature, name) }
}

export const views = {
  starting: view({ tool: { state: 'starting', message: 'Looking for branchpod.' }, pods: [], look: { state: 'looking' } }),
  missing: failure('missing', 'The command branchpod was not found on the PATH that Orca has.'),
  too_old: failure('too_old', 'Install branchpod 0.5.0 or newer.'),
  schema: failure('schema', 'branchpod answers with schema 2, and this plugin reads schema 1. Update the plugin.'),
  failed: failure('failed', '`branchpod ls` ended with code 101 and no document.'),
  healthy: view({ streamed: streamed() }),
  degraded: view(own('status-degraded', 'degraded')),
  other_degraded: view(otherDegraded()),
  other_unmatched: view({ ...otherDegraded(), workspaces: new Map() }),
  other_confirming: view({ ...otherDegraded(), look: { state: 'none', truncated: false }, confirm: question }),
  other_down_left: view({
    ...own('status-left', 'degraded'),
    look: { state: 'none', truncated: false },
    operations: operation(feature.path, downResult('feature', feature.path, answer('down-left')))
  }),
  busy: view(own('status-busy', 'busy')),
  unfinished: view(own('status-unfinished', 'degraded')),
  left: view(own('status-left', 'degraded')),
  orphaned: view({ pods: readList(document('ls-orphaned')) }),
  no_workspace: view({ look: { state: 'none', truncated: false } }),
  not_listed: view({ look: { state: 'none', truncated: true } }),
  not_local: view({ look: { state: 'not_local', workspace: feature } }),
  not_a_worktree: view({ look: { state: 'not_a_worktree', workspace: feature } }),
  no_pod: view({ look: noPod }),
  no_config: view({ look: { ...noPod, failure: { code: 'no_config', message: 'no branchpod.toml' } } as Look }),
  config_invalid: view({
    look: { ...noPod, failure: { code: 'config_invalid', message: 'branchpod.toml: unknown field `prots`' } } as Look
  }),
  not_known: view({ look: { ...noPod, failure: { code: 'failed', message: 'it panicked' } } as Look }),
  full: view({ look: looked(fix, 'status-no-pod', { usage: readUsage(document('usage-full')) }) }),
  not_live: view({ live: { state: 'unsupported', message: 'Install branchpod 0.5.0 or newer.' } }),
  retrying: view({ live: { state: 'retrying', message: '`branchpod events` ended (code 1).' } }),
  confirming: view({ confirm: question }),
  confirming_again: view({
    confirm: {
      ...question,
      note: noteOfReplacing(question, question.pod, true),
      warning: warnOfOthers(question),
      files: Array.from({ length: 120 }, (_, i) => `data/${i}`)
    }
  }),
  confirming_not_live: view({ confirm: question, live: { state: 'unsupported', message: 'Install branchpod 0.5.0 or newer.' } }),
  up_incomplete: view({
    look: noPod,
    operations: operation(fix.path, upResult('fix', fix.path, answer('up-incomplete')).operation)
  }),
  bringing_up: view({
    look: noPod,
    operations: operation(fix.path, {
      kind: 'up',
      path: fix.path,
      state: 'running',
      title: 'Bringing up the pod of fix…',
      details: ['starting web']
    })
  }),
  up_refused: view({
    look: noPod,
    operations: operation(fix.path, upResult('fix', fix.path, answer('up-limit')).operation)
  }),
  down_done: view({
    operations: operation(work('gone'), downResult('gone', work('gone'), answer('down-clean')))
  }),
  down_left: view({
    ...own('status-left', 'degraded'),
    operations: operation(feature.path, downResult('feature', feature.path, answer('down-left')))
  })
} satisfies Record<string, View>
