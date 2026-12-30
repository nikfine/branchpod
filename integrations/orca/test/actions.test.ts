import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { BRANCH, FEATURE, FEATURE_POD, FIX, launch, looked, snapshot, started, TWO } from './harness.ts'
import { alive, pause, recorded, until, work } from './recorded.ts'

test('brings a pod up when asked, and shows how it goes', async () => {
  const { standIn, orca } = launch(
    { ...TWO, up: { ...recorded('up-created'), stderr: 'starting web\n', held: true } },
    { focused: FIX }
  )
  await orca.sees('no pod', (now) => now.current.state === 'no_pod')
  await orca.request('pod.up', { path: FIX.path })
  await orca.sees('the progress', ({ current }) => current.operation?.state === 'running' && current.operation.details[0] === 'starting web')
  await assert.rejects(orca.commands.get('branchpod.up')!(), /still bringing fix up/)
  standIn.release()
  await orca.sees('the end', ({ current }) => current.operation === null)
  assert.deepEqual(standIn.callsOf('up'), [['up', FIX.path, '--json']])
  // Any other path is not one that a person can have pressed on.
  await assert.rejects(orca.request('pod.up', { path: work('other') }), /not shown/)
})

test('an up that is refused at the limit is notified, any other failure is shown', async () => {
  const { standIn, orca } = launch({ ...TWO, usage: recorded('usage-full'), up: recorded('up-limit') }, { focused: FIX })
  await orca.sees('the limit', (now) => now.usage.full !== null && now.current.state === 'no_pod')
  assert.equal(orca.callsOf('statusBar.update').at(-1)?.tone, 'warning')
  await orca.request('pod.up', { path: FIX.path })
  const operation = await orca.sees('the refusal', ({ current }) => current.operation?.state === 'failed' && current.operation)
  assert.match(operation.title, /limit/)
  assert.match(operation.details[0] ?? '', /max_pods is 2/)
  assert.equal(orca.callsOf('notifications.show').length, 1)

  await orca.request('operation.dismiss', { path: FIX.path })
  assert.equal(orca.view.current.operation, null)

  standIn.answer({ up: recorded('up-incomplete') })
  const said = await orca.commands.get('branchpod.up')!()
  assert.match(String(said), /only half up/)
  assert.equal(orca.callsOf('notifications.show').length, 1)
})

// Where the time that Orca gives a command matters, the clock stands still: starting processes takes any time.

test('the command says when an up takes long, and notifies if that fails later', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: Date.now() })
  const { standIn, orca } = launch(
    { ...TWO, up: { ...recorded('up-incomplete'), held: true } },
    { focused: FIX, times: { commandMs: 300 } }
  )
  assert.match(String(await orca.commands.get('branchpod.up')!()), /takes longer/)
  assert.deepEqual(orca.callsOf('notifications.show'), [])
  standIn.release()
  const [shown] = await until('the notification', () => orca.callsOf('notifications.show').length > 0 && orca.callsOf('notifications.show'))
  assert.match(String(shown?.title), /only half up/)
})

test('the up command starts nothing after Orca has given up on it', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: Date.now() })
  const { standIn, orca } = launch({ ...TWO, up: recorded('up-created') }, { focused: FIX })
  await orca.sees('fix', looked)
  await standIn.quiet()
  const looks = standIn.callsOf('ls').length
  standIn.answer({ ls: { ...recorded('ls-two'), held: true } })
  const said = orca.commands.get('branchpod.up')!()
  said.catch(() => {})
  await until('the look', () => standIn.callsOf('ls').length > looks)
  t.mock.timers.tick(20_000)
  standIn.release()
  await assert.rejects(said, /too long.*nothing was started/)
  await standIn.quiet()
  assert.deepEqual(standIn.callsOf('up'), [])
})

test('a worktree is worked on once, however its path is spelled', async (t) => {
  const directory = realpathSync.native(mkdtempSync(join(tmpdir(), 'branchpod-orca-link-')))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const [worktree, link] = [join(directory, 'worktree'), join(directory, 'link')]
  mkdirSync(worktree)
  symlinkSync(worktree, link, 'junction')
  const { standIn, orca } = launch(
    { ...TWO, ls: recorded('ls-empty'), [`status ${link}`]: recorded('status-no-pod'), up: { ...recorded('up-created'), held: true } },
    { focused: { ...FEATURE, id: 'ws-link', path: link } }
  )
  await orca.sees('no pod', (now) => now.current.state === 'no_pod')
  await orca.request('pod.up', { path: link })
  // branchpod has the pod under the real path.
  const ls = { pods: [{ id: FEATURE_POD, worktree, state: 'healthy', ports: {} }], schema: 1 }
  standIn.answer({ ls: { code: 0, document: ls }, [`status ${link}`]: recorded('status-healthy') })
  await orca.request('view.refresh')
  assert.equal(orca.view.current.pod?.worktree, worktree)
  await assert.rejects(orca.request('pod.up', { path: worktree }), /still bringing feature up/)
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /still bringing feature up/)
  standIn.release()
  await until('the end', () => orca.view.current.pod?.operation === null)
  assert.equal(standIn.callsOf('up').length, 1)
})

test('what ran with other settings than those of now says so', async () => {
  const { standIn, orca } = launch({ ...TWO, up: { ...recorded('up-created'), held: true } }, { focused: FIX })
  await orca.sees('no pod', (now) => now.current.state === 'no_pod')
  await orca.request('pod.up', { path: FIX.path })
  await until('the up', () => standIn.callsOf('up').length === 1)
  orca.set({ branchpodHome: work('pods') })
  standIn.release()
  const done = await orca.sees('the end', ({ current }) => current.operation?.state === 'done' && current.operation)
  assert.match(done.details.join('\n'), /before the settings.*another home/)

  // So does what was over by then, and only once.
  standIn.answer({ up: recorded('up-incomplete') })
  await orca.request('pod.up', { path: FIX.path })
  const failed = await orca.sees('the failure', ({ current }) => current.operation?.state === 'failed' && current.operation)
  assert.doesNotMatch(failed.details.join('\n'), /before the settings/)
  for (const home of [work('a'), work('b')]) orca.set({ branchpodHome: home })
  const marked = await orca.sees('fix', ({ current }) => current.state === 'no_pod' && current.operation)
  assert.equal(marked.details.length, failed.details.length + 1)
})

test('opens the log of a service in the workspace of its pod', async () => {
  const { orca } = launch(TWO)
  await orca.sees('the pods', looked)
  await orca.request('logs.open', { pod: FEATURE_POD, service: 'web' })
  assert.deepEqual(orca.callsOf('terminal.create'), [
    { workspaceId: 'ws-1', title: 'web log', command: 'branchpod logs -f web' }
  ])
  await assert.rejects(orca.request('logs.open', { pod: FEATURE_POD, service: 'other' }), /not there/)
  assert.match(String(await orca.commands.get('branchpod.logs')!()), /web, worker.*panel/)
})

test('opens the workspace of a pod, and says why if it cannot', async () => {
  const { orca } = launch(TWO)
  const pod = await orca.sees('the other pod', (now) => looked(now) && now.others[0])
  assert.equal(pod.worktree, BRANCH.path)
  await orca.request('workspace.open', { pod: pod.id })
  assert.deepEqual(orca.callsOf('workspace.open'), [{ workspaceId: BRANCH.id }])

  orca.closed = 'the window is closing'
  await assert.rejects(orca.request('workspace.open', { pod: pod.id }), /the window is closing/)
})

test('opens nothing for a pod that Orca has no workspace for', async () => {
  const { orca } = launch(TWO)
  orca.rows = [FEATURE, FIX]
  await orca.request('view.refresh')
  const pod = await orca.sees('the other pod', (now) => looked(now) && now.others[0])
  assert.equal(pod.workspace, false)
  await assert.rejects(orca.request('workspace.open', { pod: pod.id }), /no workspace for this pod/)
  await assert.rejects(orca.request('workspace.open', { pod: 'made-up' }), /no workspace for this pod/)
  assert.deepEqual(orca.callsOf('workspace.open'), [])
})

test('a name that a shell could read as more never gets into a terminal', async () => {
  const { standIn, orca } = launch(TWO)
  standIn.emit(snapshot(), started('web; rm -rf x'))
  await orca.sees('the service', (now) => now.current.pod?.services.some((one) => one.name.includes(';')))
  await assert.rejects(orca.request('logs.open', { pod: FEATURE_POD, service: 'web; rm -rf x' }), /no name of a service/)
  assert.deepEqual(orca.callsOf('terminal.create'), [])
})

test('stop ends the stream and all looking, but not an up', async () => {
  const { standIn, orca, worker } = launch({ ...TWO, up: { ...recorded('up-created'), held: true } }, { focused: FIX })
  await orca.sees('the pods', looked)
  await orca.request('pod.up', { path: FIX.path })
  const pid = (command: string): number | undefined => standIn.calls().find(({ args }) => args[0] === command)?.pid
  const up = await until('the up', () => pid('up'))
  const stream = await until('the stream', () => pid('events'))
  worker.stop()
  await until('the end of the stream', () => !alive(stream))
  assert.ok(alive(up))
  const posts = orca.posts.length
  standIn.release()
  await until('the end of the up', () => !alive(up))
  await pause(200)
  assert.equal(orca.posts.length, posts)
})
