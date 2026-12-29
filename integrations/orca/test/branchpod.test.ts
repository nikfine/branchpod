import assert from 'node:assert/strict'
import childProcess, { spawn } from 'node:child_process'
import { syncBuiltinESMExports } from 'node:module'
import { afterEach, test } from 'node:test'
import { environment, follow, run, type Problem, type Stream } from '../src/branchpod.ts'
import type { Fields } from '../src/contract.ts'
import { alive, document, event, events, pause, recorded, StandIn, until, type Answers } from './recorded.ts'

const standIns: StandIn[] = []
const streams: Stream[] = []
function standIn(answers: Answers = {}): StandIn {
  const one = new StandIn(answers)
  standIns.push(one)
  return one
}
afterEach(async () => {
  for (const stream of streams.splice(0)) stream.stop()
  for (const one of standIns.splice(0)) {
    await until('the stand-ins to end', () => one.calls().every(({ pid }) => !alive(pid)))
    one.remove()
  }
})

const DELAYS = { firstMs: 20, maxMs: 80, steadyMs: 60_000 }

function followed(one: StandIn) {
  const got = { events: [] as Fields[], ends: [] as { problem: Problem; retryMs: number | null }[] }
  const stream = follow(
    one.program,
    {
      onEvent: (value) => got.events.push(value),
      onEnd: (problem, retryMs) => got.ends.push({ problem, retryMs })
    },
    { delays: DELAYS }
  )
  streams.push(stream)
  return { ...got, stream }
}

test('gives the document and the code of a command, also of one that failed', async () => {
  const one = standIn({ ls: recorded('ls-two'), up: { ...recorded('up-limit'), stderr: 'error: no\n' } })
  const listed = await run(one.program, ['ls', '--json'])
  assert.deepEqual(listed, { ok: true, code: 0, document: document('ls-two') })
  const up = await run(one.program, ['up', '/work/a b; c"', '--json'])
  assert.ok(up.ok && up.code === 6)
  // Arguments arrive as they are: there is no shell.
  assert.deepEqual(one.callsOf('up'), [['up', '/work/a b; c"', '--json']])
})

test('tells the progress of a command', async () => {
  const one = standIn({ up: { ...recorded('up-created'), stderr: 'creating\nstarting web\n' } })
  const lines: string[] = []
  await run(one.program, ['up'], { onProgress: (line) => lines.push(line) })
  assert.equal(lines.at(-1), 'starting web')
})

test('tells a missing, a too old, a too new and a broken branchpod apart', async () => {
  const one = standIn({
    ls: { code: 0, document: { schema: 2 } },
    usage: { code: 101, stderr: 'it panicked\n' },
    status: { code: 0, stdout: 'not json' }
  })
  const problem = async (program: typeof one.program, command: string): Promise<Problem> => {
    const answer = await run(program, [command, '--json'])
    assert.ok(!answer.ok)
    return answer.problem
  }
  const missing = await problem(['branchpod-that-is-not-there'], 'ls')
  assert.equal(missing.state, 'missing')
  assert.match(missing.message, /Install branchpod 0\.5\.0 or newer/)
  const old = await problem(one.program, 'newer')
  assert.equal(old.state, 'usage')
  assert.match(old.message, /`newer`.*Install branchpod 0\.5\.0 or newer/)
  const schema = await problem(one.program, 'ls')
  assert.equal(schema.state, 'schema')
  assert.match(schema.message, /schema 2.*schema 1.*Update the plugin/)
  const broken = await problem(one.program, 'usage')
  assert.equal(broken.state, 'failed')
  assert.match(broken.message, /code 101.*it panicked/)
  assert.equal((await problem(one.program, 'status')).state, 'failed')
})

test('a command that takes too long is ended', async () => {
  const one = standIn({ ls: { ...recorded('ls-two'), held: true } })
  const answer = await run(one.program, ['ls'], { signal: AbortSignal.timeout(300) })
  assert.ok(!answer.ok && answer.problem.state === 'failed')
})

test('what runs the worker in Orca does not reach branchpod', async () => {
  process.env.ELECTRON_RUN_AS_NODE = '1'
  try {
    const print = 'console.log(JSON.stringify({ schema: 1, has: "ELECTRON_RUN_AS_NODE" in process.env }))'
    const answer = await run([process.execPath, '-e', print], [])
    assert.ok(answer.ok)
    assert.equal(answer.document.has, false)
  } finally {
    delete process.env.ELECTRON_RUN_AS_NODE
  }
})

test('Windows gets the directory where Docker looks for compose, unless Orca hands it on', () => {
  const orca = { Path: 'C:\\bin', SYSTEMDRIVE: 'D:' }
  assert.equal(environment({}, orca, 'win32').ProgramFiles, 'D:\\Program Files')
  assert.equal(environment({}, {}, 'win32').ProgramFiles, 'C:\\Program Files')
  const own = environment({}, { ...orca, PROGRAMFILES: 'E:\\Programs' }, 'win32')
  assert.deepEqual(own, { ...orca, PROGRAMFILES: 'E:\\Programs' })
  assert.deepEqual(environment({}, { PATH: '/bin' }, 'linux'), { PATH: '/bin' })
})

test('what a person has set replaces what Orca hands on, by the rules of the system', () => {
  const set = { PATH: '/mine', DOCKER_HOST: 'ssh://box' }
  assert.deepEqual(environment(set, { Path: '/orca', ProgramFiles: 'C:\\P' }, 'win32'), {
    Path: '/mine',
    ProgramFiles: 'C:\\P',
    DOCKER_HOST: 'ssh://box'
  })
  assert.deepEqual(environment(set, { Path: '/orca' }, 'linux'), { Path: '/orca', ...set })
})

test('no process opens a window, uses a shell or is left behind on purpose', async (t) => {
  const spawned = t.mock.method(childProcess, 'spawn')
  syncBuiltinESMExports()
  try {
    const one = standIn({ ls: recorded('ls-two') })
    await run(one.program, ['ls'])
    one.emit(event('heartbeat'))
    const got = followed(one)
    await until('the stream', () => got.events.length > 0)
    const options = spawned.mock.calls.map((call) => call.arguments[2] as childProcess.SpawnOptions)
    assert.equal(options.length, 2)
    for (const { windowsHide, shell, detached } of options) {
      assert.deepEqual([windowsHide, shell, detached], [true, undefined, undefined])
    }
  } finally {
    spawned.mock.restore()
    syncBuiltinESMExports()
  }
})

test('follows the stream', async () => {
  const one = standIn()
  const some = events().filter((value) => !value.error)
  one.emit(...some)
  const got = followed(one)
  await until('all events', () => got.events.length === some.length)
  assert.deepEqual(got.events, some)
  one.emit({ ...event('heartbeat'), more: true })
  await until('the event that was added', () => got.events.length > some.length)
  assert.deepEqual(one.callsOf('events'), [['events', '--json']])
})

test('starts a stream that died again, with a growing delay', async () => {
  const one = standIn()
  one.endEvents(1)
  const got = followed(one)
  await until('five ends', () => got.ends.length === 5)
  assert.deepEqual(got.ends.slice(0, 5).map((end) => end.retryMs), [20, 40, 80, 80, 80])
  assert.match(got.ends[0]?.problem.message ?? '', /`branchpod events` ended \(code 1\)/)
})

test('an error document says why the stream ended', async () => {
  const one = standIn()
  const last = events().at(-1)
  assert.ok(last?.error)
  one.emit(last)
  one.endEvents(1)
  const got = followed(one)
  const end = await until('the end', () => got.ends[0])
  assert.equal(end.problem.message, (last.error as Fields).message)
  assert.deepEqual(got.events, [])
})

test('does not try again without events, without branchpod or with another schema', async () => {
  // As 0.4.0 answers.
  const old = standIn({ events: { code: 2, stderr: "error: unrecognized subcommand 'events'\n" } })
  const newer = standIn()
  newer.emit({ schema: 2, event: 'snapshot' })
  for (const [one, state] of [[old, 'usage'], [newer, 'schema']] as const) {
    const got = followed(one)
    const end = await until(state, () => got.ends[0])
    assert.equal(end.problem.state, state)
    assert.equal(end.retryMs, null)
    await pause(200)
    assert.equal(one.callsOf('events').length, 1)
  }
  const ends: (number | null)[] = []
  streams.push(follow(['branchpod-that-is-not-there'], { onEvent() {}, onEnd: (_, retryMs) => ends.push(retryMs) }, { delays: DELAYS }))
  await until('the end', () => ends.length > 0)
  await pause(100)
  assert.deepEqual(ends, [null])
})

test('a stream does not outlive a worker that was killed', async () => {
  const one = standIn()
  const branchpod = JSON.stringify(new URL('../src/branchpod.ts', import.meta.url).href)
  const code = `const { follow } = await import(${branchpod})
    follow(${JSON.stringify(one.program)}, { onEvent() {}, onEnd() {} })`
  const worker = spawn(process.execPath, ['--input-type=module', '-e', code], { stdio: 'ignore' })
  const { pid } = await until('the stream', () => one.calls()[0])
  worker.kill('SIGKILL')
  await until('the end of the worker', () => worker.signalCode !== null || worker.exitCode !== null)
  // branchpod notices at its next heartbeat.
  one.emit(event('heartbeat'))
  await until('the end of the stream', () => !alive(pid))
})

test('stop ends the process and any further try', async () => {
  const running = standIn()
  running.emit(event('heartbeat'))
  const got = followed(running)
  await until('the stream', () => got.events.length > 0)
  const [call] = running.calls()
  assert.ok(call && alive(call.pid))
  got.stream.stop()
  await until('its end', () => !alive(call.pid))

  const dying = standIn()
  dying.endEvents(1)
  const other = followed(dying)
  await until('its end', () => other.ends.length > 0)
  other.stream.stop()
  const calls = dying.calls().length
  await pause(300)
  assert.ok(dying.calls().length <= calls + 1)
  assert.equal(got.ends.length, 0)
})
