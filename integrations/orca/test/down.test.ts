import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { Fields } from '../src/contract.ts'
import { about, busyPod, FEATURE, FEATURE_POD, launch, looked, madeAgain, PLAIN, snapshot, started, TWO, type Orca } from './harness.ts'
import { alive, pause, recorded, until, work } from './recorded.ts'

test('down needs a confirmation that names the worktree and what is deleted', async () => {
  const { standIn, orca } = launch({ ...TWO, down: { ...recorded('down-clean'), held: true } })
  await orca.sees('the pods', looked)
  await assert.rejects(orca.answer(), /not asked for/)

  await orca.request('down.ask', { pod: FEATURE_POD })
  const { id, ...confirm } = orca.view.confirm!
  assert.deepEqual(confirm, {
    pod: FEATURE_POD,
    name: 'feature',
    worktree: FEATURE.path,
    files: ['.env'],
    commands: ['app'],
    note: null,
    warning: null
  })
  await assert.rejects(orca.answer('another question'), /Another question/)
  await orca.request('down.cancel')
  assert.equal(orca.view.confirm, null)
  await assert.rejects(orca.answer(id), /not asked for/)
  assert.deepEqual(standIn.callsOf('down'), [])

  await orca.request('down.ask', { pod: FEATURE_POD })
  await orca.answer()
  standIn.answer({ ls: recorded('ls-empty'), [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  standIn.release()
  const operation = await orca.sees('the end', ({ current }) => current.operation?.state === 'done' && current.operation)
  assert.match(operation.title, /pod of feature is down/)
  assert.deepEqual(standIn.callsOf('down'), [['down', FEATURE.path, '--json']])
  assert.equal(orca.view.confirm, null)
  await assert.rejects(orca.answer(), /not asked for/)
})

test('the down command only asks, and a confirmation does not last', async () => {
  const { standIn, orca } = launch(TWO, { times: { confirmMs: 150 } })
  assert.match(String(await orca.commands.get('branchpod.down')!()), /Nothing is deleted yet.*feature/)
  assert.equal(orca.view.confirm?.pod, FEATURE_POD)
  await orca.sees('its end', (now) => now.confirm === null)
  await assert.rejects(orca.answer(), /not asked for/)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('down is not offered while branchpod is at work or cannot say what goes', async () => {
  const { standIn, orca } = launch(TWO)
  await orca.sees('the pods', looked)
  standIn.answer({ [`status ${FEATURE.path}`]: busyPod() })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /at work/)
  standIn.answer({ [`status ${FEATURE.path}`]: { code: 1, stderr: 'broken\n' } })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /not known.*broken/)
  standIn.answer({ [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /not there any more/)
  await assert.rejects(orca.request('down.ask', { pod: 'gone' }), /not there any more/)
  assert.equal(orca.view.confirm, null)
})

/** Waits for the pods and asks for the `down` of that of feature-x. */
async function asked(answers = {}, times = {}) {
  const launched = launch({ ...TWO, down: recorded('down-clean'), ...answers }, { times })
  await launched.orca.sees('the pods', looked)
  await launched.orca.request('down.ask', { pod: FEATURE_POD })
  assert.ok(launched.orca.view.confirm)
  return launched
}

test('a pod that was made again is not taken down with the answer about the old one', async () => {
  const { standIn, orca } = await asked()
  standIn.answer({ [`status ${FEATURE.path}`]: madeAgain() })
  await orca.answer()
  assert.deepEqual(standIn.callsOf('down'), [])
  const { confirm } = orca.view
  assert.match(confirm?.note ?? '', /has changed/)
  assert.deepEqual([confirm?.files, confirm?.commands], [['.env', 'data'], ['app', 'database']])
  // Now it is the answer about this one.
  await orca.answer()
  await until('the down', () => standIn.callsOf('down').length === 1)
})

test('a pod that was made again with the same names is noticed, too', async () => {
  const { standIn, orca } = await asked()
  const status = structuredClone(recorded('status-healthy'))
  const app = (status.document.resources as Fields[]).find((one) => one.kind === 'command')
  app!.data = { stdout: 'another container' }
  standIn.answer({ [`status ${FEATURE.path}`]: status })
  await orca.answer()
  assert.match(orca.view.confirm?.note ?? '', /has changed/)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('a press on a question that was replaced does not answer the new one', async () => {
  // By the first of two presses, or by the palette or another window.
  const replace = [(orca: Orca) => orca.answer(), (orca: Orca) => orca.commands.get('branchpod.down')!()]
  await Promise.all(
    replace.map(async (by) => {
      const { standIn, orca } = await asked()
      const old = orca.view.confirm!.id
      standIn.answer({ [`status ${FEATURE.path}`]: madeAgain() })
      await by(orca)
      assert.match(orca.view.confirm?.note ?? '', /has changed/)
      await assert.rejects(orca.answer(old), /Another question.*Nothing was deleted/)
      assert.deepEqual(orca.view.confirm?.commands, ['app', 'database'])
      assert.deepEqual(standIn.callsOf('down'), [])
    })
  )
})

test('a question that takes the place of another one says so', async () => {
  const { standIn, orca } = await asked()
  const old = orca.view.confirm!.id
  await orca.commands.get('branchpod.down')!()
  assert.match(orca.view.confirm?.note ?? '', /place of an earlier one about this pod/)
  await assert.rejects(orca.answer(old), /Another question/)

  const other = orca.view.others[0]!
  const status = structuredClone(recorded('status-healthy'))
  ;(status.document.pod as Fields).id = other.id
  standIn.answer({ [`status ${other.worktree}`]: status })
  await orca.request('down.ask', { pod: other.id })
  assert.deepEqual([orca.view.confirm?.pod, orca.view.confirm?.name], [other.id, 'branch'])
  assert.match(orca.view.confirm?.note ?? '', /place of the one about feature/)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('a question that nobody can have read yet is not answered', async () => {
  const { standIn, orca } = await asked({}, { readMs: 60_000 })
  await assert.rejects(orca.answer(), /only just come/)
  assert.ok(orca.view.confirm)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('nothing is asked about a pod of the old home after another one was set', async () => {
  const { standIn, orca } = launch(TWO)
  await orca.sees('the pods', looked)
  await standIn.quiet()
  const looks = standIn.callsOf('status').length
  standIn.answer({ [`status ${FEATURE.path}`]: { ...recorded('status-healthy'), held: true } })
  const asking = orca.request('down.ask', { pod: FEATURE_POD })
  asking.catch(() => {})
  await until('the status', () => standIn.callsOf('status').length > looks)
  orca.set({ branchpodHome: work('pods') })
  standIn.release()
  await assert.rejects(asking, /settings.*changed/)
  assert.equal(orca.view.confirm, null)
})

test('the question goes when its pod is taken down, collected or brought up elsewhere', async () => {
  await Promise.all(
    ['pod.down', 'gc.cleaned', 'pod.up'].map(async (kind) => {
      const { standIn, orca } = await asked()
      standIn.emit(snapshot(), { ...about(kind), pod: { id: 'another-pod' } }, started('web'))
      await orca.sees('the stream', (now) => now.live.state === 'on')
      await standIn.quiet()
      assert.ok(orca.view.confirm)
      standIn.emit(about(kind))
      await orca.sees(kind, (now) => now.confirm === null)
      await assert.rejects(orca.answer(), /not asked for/)
      assert.deepEqual(standIn.callsOf('down'), [])
    })
  )
})

test('the question goes when its pod is gone for a while, also without events', async () => {
  const { standIn, orca } = await asked({ events: { code: 2 } })
  standIn.answer({ ls: recorded('ls-empty'), [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  await orca.request('view.refresh')
  standIn.answer({ ls: recorded('ls-two'), [`status ${FEATURE.path}`]: madeAgain() })
  await orca.request('view.refresh')
  assert.equal(orca.view.current.state, 'pod')
  assert.equal(orca.view.confirm, null)
})

test('a pod that is busy, gone or not known when the answer comes is not taken down', async () => {
  const { standIn, orca } = await asked()
  standIn.answer({ [`status ${FEATURE.path}`]: busyPod() })
  await assert.rejects(orca.answer(), /at work/)
  assert.match(orca.view.confirm?.note ?? '', /has changed/)
  standIn.answer({ [`status ${FEATURE.path}`]: { code: 1, stderr: 'broken\n' } })
  await assert.rejects(orca.answer(), /not known.*broken/)
  assert.ok(orca.view.confirm)
  standIn.answer({ [`status ${FEATURE.path}`]: recorded('status-no-pod') })
  await assert.rejects(orca.answer(), /not there any more/)
  assert.equal(orca.view.confirm, null)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('a pod that changes while the answer is checked is not taken down', async () => {
  const { standIn, orca } = await asked()
  standIn.emit(snapshot())
  await orca.sees('the stream', (now) => now.live.state === 'on')
  await standIn.quiet()
  standIn.answer({ [`status ${FEATURE.path}`]: { ...recorded('status-healthy'), held: true } })
  const answered = orca.answer()
  answered.catch(() => {})
  standIn.emit(about('pod.up'))
  await orca.sees('no question', (now) => now.confirm === null)
  standIn.release()
  await assert.rejects(answered, /has changed/)
  assert.deepEqual(standIn.callsOf('down'), [])
})

test('an answer that is pressed twice runs one down', async () => {
  const { standIn, orca } = await asked({ down: { ...recorded('down-clean'), held: true } })
  await Promise.all([1, 2].map(() => orca.answer()))
  await orca.sees('the down', ({ current }) => current.pod?.operation?.state === 'running')
  await pause(300)
  standIn.release()
  await until('its end', () => standIn.calls().every(({ pid, args }) => args[0] === 'events' || !alive(pid)))
  assert.equal(standIn.callsOf('down').length, 1)
})

test('while the plugin is at work on a pod, a refusal is told and the question stays', async () => {
  const { standIn, orca } = await asked({ up: { ...recorded('up-created'), held: true } })
  await orca.request('pod.up', { path: FEATURE.path })
  await assert.rejects(orca.answer(), /still bringing feature up/)
  assert.ok(orca.view.confirm)
  await assert.rejects(orca.request('pod.up', { path: FEATURE.path }), /still bringing feature up/)
  await assert.rejects(orca.request('down.ask', { pod: FEATURE_POD }), /still bringing feature up/)
  await until('the up', () => standIn.callsOf('up').length === 1)
  assert.deepEqual(standIn.callsOf('down'), [])
  standIn.release()
})

test('the question about an unfinished pod warns of another home', async () => {
  const status = structuredClone(recorded('status-unfinished'))
  ;(status.document.pod as Fields).id = FEATURE_POD
  const { orca } = await asked({ [`status ${FEATURE.path}`]: status })
  assert.match(orca.view.confirm?.warning ?? '', /another BRANCHPOD_HOME or another Docker/)
})

test('the result of a down stays when the pod of another worktree is gone', async () => {
  const { standIn, orca } = launch({ ...TWO, ls: recorded('ls-orphaned'), down: recorded('down-clean') }, { focused: PLAIN })
  const pod = await orca.sees('the orphaned pod', (now) => now.others.find((one) => one.state === 'orphaned'))
  const status = structuredClone(recorded('status-healthy'))
  ;(status.document.pod as Fields).id = pod.id
  standIn.answer({ [`status ${pod.worktree}`]: status })
  await orca.request('down.ask', { pod: pod.id })
  standIn.answer({ ls: recorded('ls-empty') })
  await orca.answer()
  const [result] = await orca.sees('the result', (now) => now.results.some((one) => one.state === 'done') && now.results)
  await orca.request('operation.dismiss', { path: result!.path })
  assert.deepEqual(orca.view.results, [])
})

test('what a down has left is said', async () => {
  const { orca } = launch({ ...TWO, down: recorded('down-left') })
  await orca.sees('the pods', looked)
  await orca.request('down.ask', { pod: FEATURE_POD })
  await orca.answer()
  const operation = await orca.sees('the end', ({ current }) => current.pod?.operation?.state === 'failed' && current.pod.operation)
  assert.match(operation.details.join('\n'), /command app: .*exit status: 1/)
})
