import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { Fields } from '../src/contract.ts'
import { FEATURE, FEATURE_POD, FIX, launch, looked, PLAIN, snapshot, started, TWO } from './harness.ts'
import { alive, pause, recorded, until, work } from './recorded.ts'

test('brings a pod up when asked, and shows how it goes', async () => {
  const { standIn, orca } = launch(
    { ...TWO, up: { ...recorded('up-created'), stderr: 'starting web\n', held: true } },
    { focused: FIX }
  )
  await orca.sees('no pod', (now) => now.current.state === 'no_pod')
  await orca.request('pod.up', { path: FIX.path })
  await orca.sees('the progress', ({ current }) => current.operation?.state === 'running' && current.operation.details[0] === 'starting web')
  await assert.rejects(orca.commands.get('branchpod.up')!(), /at work/)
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

test('the command says when an up takes long, and notifies if that fails later', async () => {
  const { standIn, orca } = launch(
    { ...TWO, up: { ...recorded('up-incomplete'), held: true } },
    { focused: FIX, times: { commandMs: 100 } }
  )
  assert.match(String(await orca.commands.get('branchpod.up')!()), /takes longer/)
  assert.deepEqual(orca.callsOf('notifications.show'), [])
  standIn.release()
  const [shown] = await until('the notification', () => orca.callsOf('notifications.show').length > 0 && orca.callsOf('notifications.show'))
  assert.match(String(shown?.title), /only half up/)
})

test('down needs a confirmation that names the worktree and what is deleted', async () => {
  const { standIn, orca } = launch({ ...TWO, down: recorded('down-clean') })
  await orca.sees('the pods', looked)
  await assert.rejects(orca.request('down.confirm', { pod: FEATURE_POD }), /not asked for/)

  await orca.request('down.ask', { pod: FEATURE_POD })
  assert.deepEqual(orca.view.confirm, {
    pod: FEATURE_POD,
    name: 'feature',
    worktree: FEATURE.path,
    files: ['.env'],
    commands: ['app']
  })
  await assert.rejects(orca.request('down.confirm', { pod: 'another-pod' }), /not asked for/)
  await orca.request('down.cancel')
  assert.equal(orca.view.confirm, null)
  await assert.rejects(orca.request('down.confirm', { pod: FEATURE_POD }), /not asked for/)
  assert.deepEqual(standIn.callsOf('down'), [])

  await orca.request('down.ask', { pod: FEATURE_POD })
  standIn.answer({ ls: recorded('ls-empty'), [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  await orca.request('down.confirm', { pod: FEATURE_POD })
  const operation = await orca.sees('the end', ({ current }) => current.operation?.state === 'done' && current.operation)
  assert.match(operation.title, /pod of feature is down/)
  assert.deepEqual(standIn.callsOf('down'), [['down', FEATURE.path, '--json']])
  assert.equal(orca.view.confirm, null)
  await assert.rejects(orca.request('down.confirm', { pod: FEATURE_POD }), /not asked for/)
})

test('the down command only asks, and a confirmation does not last', async () => {
  const { standIn, orca } = launch(TWO, { times: { confirmMs: 150 } })
  assert.match(String(await orca.commands.get('branchpod.down')!()), /Nothing is deleted yet.*feature/)
  assert.equal(orca.view.confirm?.pod, FEATURE_POD)
  await orca.sees('its end', (now) => now.confirm === null)
  await assert.rejects(orca.request('down.confirm', { pod: FEATURE_POD }), /not asked for/)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('down is not offered while branchpod is at work or cannot say what goes', async () => {
  const { standIn, orca } = launch(TWO)
  await orca.sees('the pods', looked)
  // The recorded busy pod is another one, so its id must be that of the pod.
  const busy = structuredClone(recorded('status-busy'))
  ;(busy.document.pod as Fields).id = FEATURE_POD
  standIn.answer({ [`status ${FEATURE.path}`]: busy })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /at work/)
  standIn.answer({ [`status ${FEATURE.path}`]: { code: 1, stderr: 'broken\n' } })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /not known.*broken/)
  standIn.answer({ [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /not there any more/)
  await assert.rejects(orca.request('down.ask', { pod: 'gone' }), /not there any more/)
  assert.equal(orca.view.confirm, null)
})

test('the result of a down stays when the pod of another worktree is gone', async () => {
  const { standIn, orca } = launch({ ...TWO, ls: recorded('ls-orphaned'), down: recorded('down-clean') }, { focused: PLAIN })
  const pod = await orca.sees('the orphaned pod', (now) => now.others.find((one) => one.state === 'orphaned'))
  const status = structuredClone(recorded('status-healthy'))
  ;(status.document.pod as Fields).id = pod.id
  standIn.answer({ [`status ${pod.worktree}`]: status })
  await orca.request('down.ask', { pod: pod.id })
  standIn.answer({ ls: recorded('ls-empty') })
  await orca.request('down.confirm', { pod: pod.id })
  const [result] = await orca.sees('the result', (now) => now.results.some((one) => one.state === 'done') && now.results)
  await orca.request('operation.dismiss', { path: result!.path })
  assert.deepEqual(orca.view.results, [])
})

test('what a down has left is said', async () => {
  const { orca } = launch({ ...TWO, down: recorded('down-left') })
  await orca.sees('the pods', looked)
  await orca.request('down.ask', { pod: FEATURE_POD })
  await orca.request('down.confirm', { pod: FEATURE_POD })
  const operation = await orca.sees('the end', ({ current }) => current.pod?.operation?.state === 'failed' && current.pod.operation)
  assert.match(operation.details.join('\n'), /command app: .*exit status: 1/)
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
