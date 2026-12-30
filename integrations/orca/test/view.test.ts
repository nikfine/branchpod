import assert from 'node:assert/strict'
import { test } from 'node:test'
import { readList, readStatus } from '../src/contract.ts'
import { pathKey, type Workspace } from '../src/paths.ts'
import type { Operation, View } from '../src/protocol.ts'
import { buildStatusBar, buildView, downResult, upResult } from '../src/view.ts'
import { document, recorded, work } from './recorded.ts'
import { views } from './views.ts'

const answer = (name: string) => ({ ok: true as const, ...recorded(name) })

/** The pod of feature-x, in a workspace that Orca opened by another path, after `operation`. */
function after(operation: Operation): View {
  const linked: Workspace = { id: 'ws-1', name: 'feature', path: work('link') }
  const pods = readList(document('ls-two')).filter((pod) => pod.worktree === work('feature-x'))
  const status = readStatus(document('status-healthy'))
  return buildView({
    tool: { state: 'ready', message: '' },
    live: { state: 'on', message: '' },
    pods,
    degraded: new Map(),
    workspaces: new Map(pods.map((pod) => [pod.id, linked])),
    streamed: null,
    look: { state: 'looked', workspace: linked, status, usage: null, failure: null },
    operations: new Map([[pathKey(operation.path), operation]]),
    confirm: null
  })
}

test('what up or down said shows at the pod, by either path of the worktree', () => {
  for (const path of [work('link'), work('feature-x')]) {
    const failed = upResult('feature', path, answer('up-incomplete')).operation
    const view = after(failed)
    assert.equal(view.current.pod?.operation, failed)
    assert.deepEqual(view.results, [])
  }
})

test('that a pod is down is not said of one that is up again', () => {
  for (const path of [work('link'), work('feature-x')]) {
    const view = after(downResult('feature', path, answer('down-clean')))
    assert.equal(view.current.pod?.operation, null)
    assert.deepEqual(view.results, [])
  }
  // Something that was left is worth knowing all the same.
  assert.ok(after(downResult('feature', work('link'), answer('down-left'))).current.pod?.operation)
})

test('after a failed up, down is never named without what it would delete and run', () => {
  const texts = [
    upResult('a', work('a'), answer('up-incomplete')).operation.details.join('\n'),
    upResult('a', work('a'), answer('up-down-first')).operation.details.join('\n'),
    views.unfinished.current.pod?.hint ?? ''
  ]
  for (const text of texts) {
    assert.match(text, /would delete \.env .*every edit.* run the teardown of app, which may delete containers/)
    assert.match(text, /another BRANCHPOD_HOME or another Docker/)
    assert.doesNotMatch(text, /branchpod down/)
  }
  // What a down has deleted already is not named. This one was of the same home, but its commands still run.
  assert.match(views.left.current.pod?.hint ?? '', /`down` did not finish\. Taking the pod down would run the teardown of app/)
})

test('the item of the status bar says what a press does, in as many characters as Orca takes', () => {
  const long: View = { ...views.failed, tool: { state: 'failed', message: 'x'.repeat(1000) } }
  for (const view of [...Object.values(views), long]) {
    const { text, tooltip } = buildStatusBar(view)
    assert.match(tooltip, /\S Press to show the panel\.$/)
    assert.ok(tooltip.length <= 256 && text.length <= 64)
  }
})
