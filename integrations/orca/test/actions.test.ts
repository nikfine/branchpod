import assert from 'node:assert/strict'
import { test } from 'node:test'
import { FEATURE_POD, FIX, launch, looked, snapshot, started, TWO } from './harness.ts'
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

test('the command says when an up takes long, and notifies if that fails later', async () => {
  const { standIn, orca } = launch(
    { ...TWO, up: { ...recorded('up-incomplete'), held: true } },
    { focused: FIX, times: { commandMs: 1500 } }
  )
  assert.match(String(await orca.commands.get('branchpod.up')!()), /takes longer/)
  assert.deepEqual(orca.callsOf('notifications.show'), [])
  standIn.release()
  const [shown] = await until('the notification', () => orca.callsOf('notifications.show').length > 0 && orca.callsOf('notifications.show'))
  assert.match(String(shown?.title), /only half up/)
})

test('the up command starts nothing after Orca has given up on it', async () => {
  const { standIn, orca } = launch({ ...TWO, up: recorded('up-created') }, { focused: FIX, times: { commandMs: 300 } })
  await orca.sees('fix', looked)
  await standIn.quiet()
  standIn.answer({ ls: { ...recorded('ls-two'), held: true } })
  const said = orca.commands.get('branchpod.up')!()
  said.catch(() => {})
  await pause(400)
  standIn.release()
  await assert.rejects(said, /too long.*nothing was started/)
  await standIn.quiet()
  assert.deepEqual(standIn.callsOf('up'), [])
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
