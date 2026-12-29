// Needs Orca: `orca plugin test integrations/orca`.
import { assert, hostError, mockHost, mount, mountWorker, test, type TestPanel } from 'orca/testing'
import * as panel from '../src/panel.tsx'
import type { View } from '../src/protocol.ts'
import * as worker from '../src/worker.ts'
import { work } from './recorded.ts'
import { views } from './views.ts'

/** The requests of the panel, except for the first one. */
type Asked = { name: string; input: unknown }[]

async function open(view: View, requests: Record<string, unknown> = {}): Promise<{ drawn: TestPanel; asked: Asked }> {
  const asked: Asked = []
  const note = (name: string) => (input: unknown) => {
    asked.push({ name, input })
    return null
  }
  const names = ['pod.up', 'down.ask', 'down.cancel', 'down.confirm', 'operation.dismiss', 'logs.open']
  const host = mockHost({
    requests: { ...Object.fromEntries(names.map((name) => [name, note(name)])), 'view.get': view, ...requests },
    results: { 'shell.openExternal': { opened: true } }
  })
  return { drawn: await mount(panel, { host }), asked }
}

const text = (drawn: TestPanel): string => JSON.stringify(drawn.tree())
const buttons = (drawn: TestPanel): string[] => drawn.findAll({ type: 'Button' }).map((one) => one.text)

test('every state is drawn without an error, a warning or a refusal', async () => {
  for (const [name, view] of Object.entries(views)) {
    const { drawn } = await open(view)
    assert.deepEqual(drawn.errors, [], name)
    assert.deepEqual(drawn.warnings, [], name)
    assert.deepEqual(drawn.refusals, [], name)
    await drawn.unmount()
  }
})

test('each state says what is the matter', async () => {
  const expected: Partial<Record<keyof typeof views, RegExp>> = {
    starting: /Looking for branchpod/,
    missing: /branchpod is not installed/,
    too_old: /too old.*0\.5\.0/,
    schema: /too new.*Update the plugin/,
    failed: /pods are not known.*code 101/,
    healthy: /healthy/,
    degraded: /degraded.*service worker: exited.*branchpod up.*exited, code 3/,
    busy: /busy.*at work on this pod/,
    unfinished: /degraded.*unfinished.*would delete \.env.*teardown of app/,
    not_listed: /lists only a part/,
    up_incomplete: /only half up.*would delete \.env.*teardown of app/,
    confirming_again: /has changed since you were asked.*another BRANCHPOD_HOME/,
    confirming_not_live: /no live events now.*looks the same.*moment before the teardown.*another BRANCHPOD_HOME.*went well/,
    orphaned: /orphaned.*worktree is gone/,
    no_workspace: /No workspace is open/,
    not_local: /on another host/,
    not_a_worktree: /not a git worktree/,
    no_pod: /This worktree has no pod/,
    no_config: /no branchpod\.toml/,
    config_invalid: /configuration is not valid.*unknown field/,
    not_known: /state is not known.*it panicked/,
    full: /The limit of 2 pods is reached/,
    not_live: /Not live.*0\.5\.0/,
    retrying: /Not live.*connection is back/,
    bringing_up: /Bringing up the pod of fix.*starting web/,
    up_refused: /limit is reached.*max_pods is 2/,
    down_done: /pod of gone is down/,
    down_left: /is left.*command app/
  }
  for (const [name, pattern] of Object.entries(expected)) {
    const { drawn } = await open(views[name as keyof typeof views])
    assert.match(text(drawn), pattern, name)
    await drawn.unmount()
  }
})

test('offers only what fits the state, and nothing that hides a down', async () => {
  const all = new Set<string>()
  const offered: Record<string, string[]> = {}
  for (const [name, view] of Object.entries(views)) {
    const { drawn } = await open(view)
    offered[name] = buttons(drawn)
    for (const one of offered[name]) all.add(one.replace(/ \d+$/, ''))
    await drawn.unmount()
  }
  const has = (name: keyof typeof views, button: string): boolean => offered[name]?.includes(button) ?? false
  assert.ok(has('no_pod', 'Bring up a pod'))
  assert.ok(has('degraded', 'Bring up again'))
  for (const name of ['unfinished', 'left', 'healthy', 'orphaned', 'no_config', 'not_local'] as const) {
    assert.ok(!has(name, 'Bring up a pod') && !has(name, 'Bring up again'), name)
  }
  assert.deepEqual([...all].sort(), [
    'Bring up a pod',
    'Bring up again',
    'Cancel',
    'Dismiss',
    'Take down feature',
    'Take down…',
    'api',
    'web'
  ])
})

test('nothing can be pressed for a pod while branchpod is at work on it', async () => {
  const { drawn } = await open(views.busy)
  assert.equal(drawn.find({ text: 'Take down…' })?.disabled, true)
  const other = await open(views.bringing_up)
  assert.equal(other.drawn.find({ text: 'Bring up a pod' })?.disabled, true)
})

test('down is confirmed at the pod, with the worktree and what is deleted', async () => {
  const { drawn, asked } = await open(views.healthy)
  await drawn.press({ text: 'Take down…' })
  const pod = views.confirming.confirm!.pod
  assert.deepEqual(asked, [{ name: 'down.ask', input: { pod } }])

  await drawn.post('view.changed', views.confirming)
  const callout = drawn.find({ type: 'Callout' })
  assert.match(callout?.text ?? '', /\.env/)
  assert.ok(callout?.text.includes(work('feature-x')))
  assert.match(callout?.text ?? '', /with every edit.*containers and their data: app/)
  assert.doesNotMatch(callout?.text ?? '', /live events/)
  await drawn.press({ text: 'Cancel' })
  await drawn.press({ text: 'Take down feature' })
  assert.deepEqual(asked.slice(1), [
    { name: 'down.cancel', input: undefined },
    { name: 'down.confirm', input: { question: views.confirming.confirm!.id } }
  ])
})

test('the question names every file, however many', async () => {
  const { drawn } = await open(views.confirming_again)
  const files = drawn.findAll({ type: 'Code' }).flatMap((one) => String(one.text).split(/\s+/))
  assert.deepEqual(files, views.confirming_again.confirm!.files)
  assert.match(text(drawn), /These 120 copied files/)
  assert.deepEqual([drawn.errors, drawn.warnings], [[], []])
})

test('up, logs and results are passed to the worker', async () => {
  const { drawn, asked } = await open(views.up_refused)
  await drawn.press({ text: 'Bring up a pod' })
  await drawn.press({ text: 'Dismiss' })
  assert.deepEqual(asked, [
    { name: 'pod.up', input: { path: work('fix') } },
    { name: 'operation.dismiss', input: { path: work('fix') } }
  ])
  const other = await open(views.healthy)
  await other.drawn.press({ label: 'Open the log of web in a terminal' })
  assert.deepEqual(other.asked, [{ name: 'logs.open', input: { pod: views.healthy.current.pod!.id, service: 'web' } }])
})

test('a port opens in the browser, right after the press', async () => {
  const { drawn } = await open(views.healthy)
  await drawn.press({ text: 'web 8010' })
  assert.deepEqual(drawn.host.callsOf('shell.openExternal'), [{ url: 'http://localhost:8010' }])
  assert.deepEqual(drawn.refusals, [])
})

test('a refused press says why, until the next one', async () => {
  let refuse = true
  const { drawn } = await open(views.healthy, {
    'down.ask': () => {
      if (refuse) throw hostError('conflict', 'branchpod is at work on feature.')
      return null
    }
  })
  await drawn.press({ text: 'Take down…' })
  assert.match(text(drawn), /did not work.*at work on feature/)
  refuse = false
  await drawn.press({ text: 'Take down…' })
  assert.ok(!text(drawn).includes('did not work'))
})

test('values are drawn as text, never as markup', async () => {
  const view = structuredClone(views.healthy)
  const markup = '<img src=x onerror=alert(1)> [a](http://x) **b**'
  view.current.pod!.name = markup
  view.current.pod!.problems = [markup]
  const { drawn } = await open(view)
  assert.equal(drawn.findAll({ text: markup }).every((one) => ['Text', 'Callout'].includes(one.type)), true)
  assert.equal(drawn.find({ type: 'Markdown' }), null)
  assert.ok(text(drawn).includes('<img src=x'))
})

test('the worker asks Orca only for what the manifest declares', async () => {
  // Without branchpod: this may run where a real one with real pods is installed.
  const path = process.env.PATH
  process.env.PATH = ''
  try {
    const running = await mountWorker(worker, {
      host: mockHost({
        results: {
          'workspace.readContext': { workspaceId: 'ws', branch: 'b', displayName: 'a', terminals: [] },
          'workspace.list': { workspaces: [], truncated: false }
        }
      })
    })
    const view = await running.request('view.refresh')
    assert.deepEqual(running.logs, [])
    assert.equal(view.tool.state, 'missing')
    await assert.rejects(running.command('branchpod.up'), /not found/)
    assert.match(String(await running.command('branchpod.refresh')), /not found/)
    assert.deepEqual(running.refusals, [])
    assert.ok(running.host.callsOf('statusBar.update').length > 0)
    await running.deactivate()
  } finally {
    process.env.PATH = path
  }
})
