// With programs that note what they get. None of these tests touches the clipboard of the system.
import assert from 'node:assert/strict'
import childProcess from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { syncBuiltinESMExports } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, test } from 'node:test'
import type { Program } from '../src/branchpod.ts'
import { copyPort, systemPrograms } from '../src/clipboard.ts'
import { FEATURE_POD, launch, looked, TWO } from './harness.ts'
import { alive, until } from './recorded.ts'

const directory = mkdtempSync(join(tmpdir(), 'branchpod-orca-clipboard-'))
after(() => rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }))

let files = 0
const newFile = (): string => join(directory, String(files++))
const node = (code: string, ...args: string[]): Program => [process.execPath, '-e', code, ...args]
/** Adds what it gets, in brackets, to the file. */
const noting = (file: string): Program =>
  node(`const all = fs.readFileSync(0, 'latin1'); fs.appendFileSync(process.argv[1], '[' + all + ']')`, file)
const MISSING: Program = [join(directory, 'missing')]
const HANGING = node('setTimeout(() => {}, 30_000)')

const signal = new AbortController().signal
const copy = (programs: Program[], ms = 20_000): Promise<string | null> => copyPort(8010, programs, { ms, signal })

test('the programs are those of the system, by their full paths', () => {
  assert.deepEqual(systemPrograms('win32', { SystemRoot: 'D:\\Win' }), [['D:\\Win\\System32\\clip.exe']])
  assert.deepEqual(systemPrograms('win32', {}), [['C:\\Windows\\System32\\clip.exe']])
  assert.deepEqual(systemPrograms('darwin'), [['/usr/bin/pbcopy']])
  assert.deepEqual(systemPrograms('linux'), [
    ['/usr/bin/wl-copy', '--type', 'text/plain', '{port}'],
    ['/usr/bin/xclip', '-selection', 'clipboard']
  ])
})

test('a program that takes the text as an argument gets the number there', async () => {
  const file = newFile()
  const program = node('fs.writeFileSync(process.argv[1], JSON.stringify(process.argv.slice(2)))', file, '--type', '{port}')
  assert.equal(await copy([program]), null)
  assert.equal(readFileSync(file, 'utf8'), '["--type","8010"]')
})

test('a program gets the number, without an end of line, and no shell or window', async (t) => {
  const spawned = t.mock.method(childProcess, 'spawn')
  syncBuiltinESMExports()
  try {
    const file = newFile()
    assert.equal(await copy([noting(file)]), null)
    assert.equal(readFileSync(file, 'latin1'), '[8010]')
    const { windowsHide, shell, detached } = spawned.mock.calls[0]!.arguments[2] as childProcess.SpawnOptions
    assert.deepEqual([windowsHide, shell, detached], [true, undefined, undefined])
  } finally {
    spawned.mock.restore()
    syncBuiltinESMExports()
  }
})

test('the next program is run only if the one before did not do it', async () => {
  const [first, second] = [newFile(), newFile()]
  assert.equal(await copy([MISSING, node('process.exit(3)'), noting(first), noting(second)]), null)
  assert.equal(readFileSync(first, 'latin1'), '[8010]')
  assert.ok(!existsSync(second))
})

test('tells why it was not copied', async () => {
  const problem = await copy([MISSING, node('process.exit(3)')])
  assert.match(problem ?? '', /missing was not found, .* ended with code 3\.$/)
  const from = performance.now()
  assert.match((await copy([HANGING], 300)) ?? '', /took too long\.$/)
  assert.ok(performance.now() - from < 10_000)
})

test('does not wait for a process that the program leaves behind', async () => {
  const file = newFile()
  const leaving = node(
    `fs.readFileSync(0)
    const left = child_process.spawn(process.execPath, ['-e', 'setTimeout(() => {}, 30_000)'], { stdio: 'inherit', detached: true, windowsHide: true })
    fs.writeFileSync(process.argv[1], String(left.pid))
    left.unref()`,
    file
  )
  assert.equal(await copy([leaving]), null)
  const left = Number(readFileSync(file, 'utf8'))
  assert.ok(alive(left))
  process.kill(left)
})

test('the worker copies the port that it knows by that name, and only when asked', async () => {
  const file = newFile()
  const { orca } = launch(TWO, { clipboard: [noting(file)], times: { copyMs: 20_000 } })
  const other = await orca.sees('the pods', (now) => looked(now) && now.others[0])
  await orca.request('view.refresh')
  for (const input of [{ pod: 'made-up', name: 'web' }, { pod: FEATURE_POD, name: '8010' }]) {
    await assert.rejects(orca.request('port.copy', input), { code: 'conflict', message: /not there any more/ })
  }
  assert.ok(!existsSync(file))

  await orca.request('port.copy', { pod: FEATURE_POD, name: 'web', port: 1 })
  await orca.request('port.copy', { pod: other.id, name: 'api' })
  assert.equal(readFileSync(file, 'latin1'), '[8010][9003]')
})

test('the port that was pressed last is the one that stays', async () => {
  const file = newFile()
  // The first one is slow.
  const slow = node(
    `const all = fs.readFileSync(0, 'latin1')
    setTimeout(() => fs.appendFileSync(process.argv[1], '[' + all + ']'), all === '8010' ? 500 : 0)`,
    file
  )
  const { orca } = launch(TWO, { clipboard: [slow], times: { copyMs: 20_000 } })
  await orca.sees('the pods', looked)
  await Promise.all(['web', 'api'].map((name) => orca.request('port.copy', { pod: FEATURE_POD, name })))
  assert.equal(readFileSync(file, 'latin1'), '[8010][9010]')
})

test('the worker says why a port was not copied, and copies the next one', async () => {
  const file = newFile()
  const failing = node(
    `const all = fs.readFileSync(0, 'latin1')
    if (all === '8010') process.exit(1)
    fs.appendFileSync(process.argv[1], all)`,
    file
  )
  const { orca } = launch(TWO, { clipboard: [failing], times: { copyMs: 20_000 } })
  await orca.sees('the pods', looked)
  const failed = orca.request('port.copy', { pod: FEATURE_POD, name: 'web' })
  await assert.rejects(failed, { code: 'conflict', message: /ended with code 1/ })
  await orca.request('port.copy', { pod: FEATURE_POD, name: 'api' })
  assert.equal(readFileSync(file, 'latin1'), '9010')
})

test('a program that hangs ends with the worker', async () => {
  const file = newFile()
  const hanging = node(`fs.writeFileSync(process.argv[1], String(process.pid)); setTimeout(() => {}, 30_000)`, file)
  const { orca, worker } = launch(TWO, { clipboard: [hanging], times: { copyMs: 20_000 } })
  await orca.sees('the pods', looked)
  const request = orca.request('port.copy', { pod: FEATURE_POD, name: 'web' })
  const pid = await until('the program', () => existsSync(file) && Number(readFileSync(file, 'utf8')))
  worker.stop()
  await assert.rejects(request)
  await until('its end', () => !alive(pid))
})
