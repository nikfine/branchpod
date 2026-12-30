import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { Fields } from '../src/contract.ts'
import { about, BRANCH, exited, FEATURE, FEATURE_POD, FIX, launch, looked, PLAIN, REMOTE, snapshot, started, TWO, type Row } from './harness.ts'
import { alive, event, pause, recorded, until, work, type Answers } from './recorded.ts'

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

test('tells of another pod why it is degraded, and asks that only of the degraded ones', async () => {
  const ls = structuredClone(recorded('ls-two'))
  const other = (ls.document.pods as Fields[]).find((pod) => pod.worktree === BRANCH.path)!
  other.state = 'degraded'
  const status = structuredClone(recorded('status-degraded'))
  ;(status.document.pod as Fields).id = other.id
  const { standIn, orca } = launch({ ...TWO, ls, [`status ${BRANCH.path}`]: status })
  const pod = await orca.sees('the pods', (now) => looked(now) && now.others[0])
  assert.match(pod.problems.join(), /service worker/)
  assert.match(pod.hint ?? '', /branchpod up/)
  assert.deepEqual(pod.services.map((one) => one.name), ['web', 'worker'])

  // Another one was made there meanwhile.
  ;(status.document.pod as Fields).id = 'another'
  standIn.answer({ [`status ${BRANCH.path}`]: status })
  await orca.request('view.refresh')
  assert.deepEqual(orca.view.others[0]?.problems, [])

  standIn.answer({ ls: recorded('ls-two') })
  await orca.request('view.refresh')
  await standIn.quiet()
  const asked = (): number => standIn.callsOf('status').filter((args) => args[1] === BRANCH.path).length
  const before = asked()
  await orca.request('view.refresh')
  assert.equal(asked(), before)
})

test('another pod whose status hangs holds nothing up for long', async () => {
  const ls = structuredClone(recorded('ls-two'))
  ;(ls.document.pods as Fields[]).find((pod) => pod.worktree === BRANCH.path)!.state = 'degraded'
  const hanging = { ...recorded('status-degraded'), held: true }
  const { orca } = launch({ ...TWO, ls, [`status ${BRANCH.path}`]: hanging }, { times: { reasonMs: 300 } })
  const pod = await orca.sees('the pods', (now) => looked(now) && now.others[0])
  assert.equal(pod.state, 'degraded')
  assert.deepEqual(pod.problems, [])
  assert.equal(orca.view.current.pod?.services.length, 2)

  const from = performance.now()
  assert.match(String(await orca.commands.get('branchpod.refresh')!()), /branch: degraded/)
  assert.ok(performance.now() - from < 5000)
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

test('looks again by itself after a look that failed', async () => {
  const failures: Answers[] = [
    { ls: { code: 1, stderr: 'a moment\n' } },
    { [`status ${FEATURE.path}`]: { code: 1, stderr: 'a moment\n' } }
  ]
  await Promise.all(
    failures.map(async (failure) => {
      const { standIn, orca } = launch({ ...TWO, ...failure })
      await orca.sees('the failure', (now) => now.tool.state === 'failed' || now.current.state === 'failed')
      standIn.answer(TWO)
      await orca.sees('the pod', (now) => now.tool.state === 'ready' && now.current.state === 'pod')
      await standIn.quiet()
    })
  )
  const { orca } = launch(TWO)
  orca.broken = true
  await orca.request('view.refresh')
  orca.broken = false
  await orca.sees('the pod', (now) => now.tool.state === 'ready' && now.current.state === 'pod')
})

test('says so if Orca does not list the open workspace', async () => {
  const { orca } = launch(TWO, { focused: { ...FIX, id: 'ws-501' } })
  orca.truncated = true
  await orca.request('view.refresh')
  assert.match(orca.view.current.message, /lists only a part/)
})

test('every command gets the home and the variables of the settings', async () => {
  const settings = { branchpodHome: work('pods'), environment: 'DOCKER_HOST=ssh://box' }
  const { standIn, orca } = launch({ ...TWO, up: recorded('up-created'), down: recorded('down-clean') }, { settings })
  await orca.sees('the pods', looked)
  await orca.request('pod.up', { path: FEATURE.path })
  await until('the up', () => orca.view.current.pod?.operation === null && standIn.callsOf('up').length === 1)
  await orca.request('down.ask', { pod: FEATURE_POD })
  await orca.answer()
  await until('the down', () => standIn.callsOf('down').length === 1)
  const calls = standIn.calls()
  for (const command of ['events', 'ls', 'status', 'usage', 'up', 'down']) assert.ok(standIn.callsOf(command).length > 0, command)
  for (const { home, docker } of calls) assert.deepEqual([home, docker], [work('pods'), 'ssh://box'])
})

test('runs nothing while a setting is wrong or not known', async () => {
  const { standIn, orca } = launch(TWO, { settings: { branchpodHome: 'pods' } })
  const { tool } = await orca.sees('the problem', (now) => now.tool.state === 'failed' && now)
  assert.match(tool.message, /Nothing is run until.*full path/)
  await assert.rejects(orca.commands.get('branchpod.up')!(), /full path/)
  await pause(300)
  assert.deepEqual(standIn.calls(), [])
  orca.set({})
  await orca.sees('the pods', looked)

  const other = launch(TWO)
  other.orca.broken = true
  await other.orca.sees('the problem', (now) => now.tool.state === 'failed')
  assert.deepEqual(other.standIn.calls(), [])
  other.orca.broken = false
  await other.orca.sees('the pods', looked)
})

test('what was looked up in the old home is not shown after another one was set', async () => {
  const { standIn, orca } = launch(TWO)
  await orca.sees('the pods', looked)
  await standIn.quiet()
  const looks = standIn.callsOf('ls').length
  standIn.answer({ ls: { ...recorded('ls-two'), held: true } })
  const old = orca.request('view.refresh')
  await until('the old look', () => standIn.callsOf('ls').length > looks)
  standIn.answer({ ls: recorded('ls-empty'), [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  const posts = orca.posts.length
  orca.set({ branchpodHome: work('pods') })
  standIn.release()
  await old
  await orca.sees('the new home', (now) => looked(now) && now.current.state === 'no_pod')
  assert.ok(orca.posts.slice(posts).every((one) => one.current.pod === null && one.others.length === 0))
})

test('another home ends the stream and the question of the old one', async () => {
  const { standIn, orca } = launch(TWO)
  standIn.emit(snapshot())
  await orca.sees('the stream', (now) => looked(now) && now.live.state === 'on')
  await orca.request('down.ask', { pod: FEATURE_POD })
  const old = standIn.calls().find(({ args }) => args[0] === 'events')
  orca.set({ branchpodHome: work('pods') })
  assert.equal(orca.view.confirm, null)
  assert.deepEqual(orca.view.others, [])
  await until('its end', () => !alive(old!.pid))
  await until('another stream', () => standIn.calls().some(({ args, home }) => args[0] === 'events' && home === work('pods')))
  await orca.sees('the pods', looked)
  assert.equal(standIn.callsOf('events').length, 2)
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
