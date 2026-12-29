import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { Fields } from '../src/contract.ts'
import { about, exited, FEATURE, FEATURE_POD, FIX, launch, looked, PLAIN, REMOTE, snapshot, started, TWO, type Row } from './harness.ts'
import { event, pause, recorded, until, type Answers } from './recorded.ts'

test('shows the pod of the current workspace first, and does nothing but look', async () => {
  const { standIn, orca } = launch(TWO)
  const view = await orca.sees('the pods', (now) => looked(now) && now)
  assert.equal(view.current.state, 'pod')
  assert.equal(view.current.pod?.id, FEATURE_POD)
  assert.equal(view.current.pod?.name, 'feature')
  assert.deepEqual(view.current.pod?.services.map((one) => one.name), ['web', 'worker'])
  assert.deepEqual(view.current.pod?.ports.map((one) => one.port), [9010, 8010])
  // By its path, whose name is not ASCII.
  assert.deepEqual(view.others.map((one) => [one.name, one.workspace]), [['branch', true]])

  await standIn.quiet()
  const commands = new Set(standIn.calls().map(({ args }) => args[0]))
  assert.deepEqual([...commands].sort(), ['events', 'ls', 'status', 'usage'])
  assert.equal(standIn.callsOf('events').length, 1)
  assert.deepEqual(orca.callsOf('notifications.show'), [])
  assert.match(String(orca.callsOf('statusBar.update').at(-1)?.text), /^pods \d/)
})

test('an event shows at once and makes it look again; a heartbeat does not', async () => {
  const { standIn, orca } = launch(TWO)
  standIn.emit(snapshot())
  await orca.sees('the stream', (now) => looked(now) && now.live.state === 'on')
  await standIn.quiet()
  const looks = standIn.callsOf('ls').length
  standIn.emit(event('heartbeat'))
  await standIn.quiet()
  assert.equal(standIn.callsOf('ls').length, looks)
  standIn.emit(started('web'), exited('worker'))
  await orca.sees('the exit', (now) => now.current.pod?.services.some((one) => one.name === 'worker' && one.exit === 'code 3'))
  await until('another look', () => standIn.callsOf('ls').length > looks)
})

test('looks at another workspace when Orca shows it, not when a terminal is renamed', async () => {
  const { standIn, orca } = launch(TWO)
  orca.changed()
  await orca.sees('the pods', looked)
  await standIn.quiet()
  const looks = standIn.callsOf('ls').length
  orca.changed()
  await standIn.quiet()
  assert.equal(standIn.callsOf('ls').length, looks)
  orca.focused = FIX
  orca.changed()
  const view = await orca.sees('fix', (now) => now.current.name === 'fix' && now)
  assert.equal(view.current.state, 'no_pod')
  assert.equal(view.others.length, 2)
})

test('says why a workspace has no pod', async () => {
  const cases: [Row | null, Answers, string][] = [
    [null, {}, 'none'],
    [PLAIN, {}, 'not_a_worktree'],
    [REMOTE, {}, 'not_local'],
    [FIX, { usage: recorded('usage-no-config') }, 'no_config'],
    [FIX, { usage: recorded('usage-config-invalid') }, 'config_invalid'],
    [FIX, { usage: recorded('usage-not-a-worktree') }, 'not_a_worktree'],
    [FIX, { usage: { code: 101, stderr: 'it panicked\n' } }, 'failed']
  ]
  await Promise.all(
    cases.map(async ([focused, answers, state]) => {
      const { standIn, orca } = launch({ ...TWO, ...answers }, { focused })
      const view = await orca.sees(state, (now) => looked(now) && now)
      assert.equal(view.current.state, state)
      assert.notEqual(view.current.message, '')
      // branchpod is not asked about what it cannot know.
      if (focused !== FIX) assert.deepEqual(standIn.callsOf('status'), [])
    })
  )
})

test('looks at a busy pod until it is done', async () => {
  const { standIn, orca } = launch({
    ...TWO,
    ls: recorded('ls-busy'),
    [`status ${FEATURE.path}`]: recorded('status-busy')
  })
  await orca.sees('busy', (now) => [now.current.pod, ...now.others].some((pod) => pod?.state === 'busy'))
  await until('more looks', () => standIn.callsOf('ls').length >= 3)
  standIn.answer(TWO)
  await orca.sees('healthy', (now) => looked(now) && [now.current.pod, ...now.others].every((pod) => pod?.state !== 'busy'))
  // It would not be quiet if it still looked again and again.
  await standIn.quiet()
})

test('services that end are notified together, unless they are back or were stopped', async () => {
  const { standIn, orca } = launch(TWO)
  standIn.emit(snapshot())
  await orca.sees('the stream', (now) => looked(now) && now.live.state === 'on')
  const shown = (): Fields[] => orca.callsOf('notifications.show')

  standIn.emit(exited('worker'), started('worker'), exited('web', 'stopped'))
  await pause(500)
  assert.deepEqual(shown(), [])

  standIn.emit(exited('worker'))
  await until('the notification', () => shown().length === 1)
  assert.match(String(shown()[0]?.title), /Service worker of feature ended/)
  assert.match(String(shown()[0]?.body), /code 3/)

  standIn.emit(exited('worker'), exited('web', 'gone'))
  await until('one for both', () => shown().length === 2)
  assert.match(String(shown()[1]?.title), /2 services of feature ended/)

  standIn.emit(exited('worker'), about('pod.down'))
  await pause(500)
  assert.equal(shown().length, 2)
})

test('works without events, as with 0.4.0, and says so', async () => {
  const { standIn, orca } = launch({ ...TWO, events: { code: 2, stderr: 'error: unrecognized subcommand\n' } })
  const view = await orca.sees('the pods', (now) => looked(now) && now.live.state === 'unsupported' && now)
  assert.match(view.live.message, /`events`.*0\.5\.0 or newer/)
  assert.equal(view.current.pod?.services.length, 2)
  // One that was installed since is found when asked to look again.
  await orca.request('view.refresh')
  await until('another try', () => standIn.callsOf('events').length === 2)
})

test('says that branchpod is missing, too old, too new or broken', async () => {
  const cases: [Answers, string, RegExp][] = [
    [{}, 'too_old', /0\.5\.0 or newer/],
    [{ ls: { code: 0, document: { schema: 2 } } }, 'schema', /Update the plugin/],
    [{ ls: { code: 101, stderr: 'it panicked\n' } }, 'failed', /it panicked/]
  ]
  await Promise.all(
    cases.map(async ([answers, state, message]) => {
      const { orca } = launch(answers)
      const { tool } = await orca.sees(state, (now) => now.tool.state !== 'starting' && now)
      assert.equal(tool.state, state)
      assert.match(tool.message, message)
      assert.equal(orca.callsOf('statusBar.update').at(-1)?.tone, 'warning')
      await assert.rejects(orca.commands.get('branchpod.up')!(), message)
    })
  )
  const { orca } = launch({}, { program: ['branchpod-that-is-not-there'] })
  const { tool } = await orca.sees('missing', (now) => now.tool.state !== 'starting' && now)
  assert.equal(tool.state, 'missing')
})

test('says when Orca does not tell its workspaces, and recovers', async () => {
  const { orca } = launch(TWO)
  orca.broken = true
  await orca.request('view.refresh')
  assert.equal(orca.view.tool.state, 'failed')
  assert.match(orca.view.tool.message, /rate limited/)
  orca.broken = false
  await orca.request('view.refresh')
  assert.equal(orca.view.tool.state, 'ready')
})

test('a stream that dies is started again, and what it told is not shown until then', async () => {
  const { standIn, orca } = launch(TWO)
  standIn.emit(snapshot(), exited('worker'))
  await orca.sees('the exit', (now) => now.current.pod?.services.some((one) => one.state === 'exited'))
  standIn.endEvents(1)
  const view = await orca.sees('the end', (now) => now.live.state === 'retrying' && now)
  assert.ok(view.current.pod?.services.every((one) => one.state === 'running'))
  await until('another try', () => standIn.callsOf('events').length >= 2)
})
