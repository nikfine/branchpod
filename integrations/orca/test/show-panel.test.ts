// With a program that stands in for that of Orca. None of these tests runs the real one.
import assert from 'node:assert/strict'
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { after, test } from 'node:test'
import type { Program } from '../src/branchpod.ts'
import { orcaProgram, ownKey, showPanel } from '../src/show-panel.ts'
import { launch, looked, TWO } from './harness.ts'
import { alive, until } from './recorded.ts'

const directory = mkdtempSync(join(tmpdir(), 'branchpod-orca-panel-'))
after(() => rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }))

const manifest = JSON.parse(readFileSync(new URL('../orca-plugin.json', import.meta.url), 'utf8'))
const listed = (...plugins: object[]) => ({ ok: true, result: { plugins } })
const DEV = { pluginKey: 'local.branchpod', isDev: true }
const INSTALLED = { pluginKey: 'someone.branchpod', isDev: false }
const OTHERS = [{ pluginKey: 'someone.theme', isDev: false }, { pluginKey: 'local.not-branchpod', isDev: true }]

let files = 0
/** Answers `list` with `plugins` and `open` as told, and notes its arguments and process id in `file`. */
function standIn({ plugins = [DEV] as object[], open = '' } = {}): { program: Program; calls(): { args: string[]; pid: number; electron: boolean }[] } {
  const file = join(directory, String(files++))
  const code = `const [file, list, ...args] = process.argv.slice(1)
    fs.appendFileSync(file, JSON.stringify({ args, pid: process.pid, electron: 'ELECTRON_RUN_AS_NODE' in process.env }) + '\\n')
    if (args[1] === 'list') process.stdout.write(list)
    else { ${open} }`
  const calls = () =>
    existsSync(file) ? readFileSync(file, 'utf8').split('\n').flatMap((line) => (line === '' ? [] : [JSON.parse(line)])) : []
  return { program: [process.execPath, '-e', code, file, JSON.stringify(listed(...plugins))], calls }
}
const LIST = ['plugin', 'list', '--json']
const OPEN = ['plugin', 'open', 'local.branchpod', '--panel', 'pods']

test('the program is the one that Orca names, never one that has to be searched for', () => {
  const path = resolve('orca')
  assert.deepEqual(orcaProgram({ ORCA_CLI_COMMAND: path, PATH: '/bin' }), [path])
  for (const env of [{}, { PATH: '/bin' }, { ORCA_CLI_COMMAND: '' }, { ORCA_CLI_COMMAND: 'orca' }]) {
    assert.equal(orcaProgram(env), null)
  }
})

test('finds the key of the plugin that runs, whoever published it', () => {
  const [development, installed] = ['/src/integrations/orca', 'C:\\Users\\a\\orca\\plugins\\someone.branchpod\\0a1b\\']
  assert.equal(ownKey(listed(...OTHERS, DEV), development), 'local.branchpod')
  assert.equal(ownKey(listed(...OTHERS, INSTALLED), installed), 'someone.branchpod')
  // Both are there.
  for (const both of [[DEV, INSTALLED], [INSTALLED, DEV]]) {
    assert.equal(ownKey(listed(...both), development), 'local.branchpod')
    assert.equal(ownKey(listed(...both), installed), 'someone.branchpod')
  }
  // Rather none than that of another one.
  for (const none of [listed(...OTHERS), listed(INSTALLED), {}, null]) {
    assert.throws(() => ownKey(none, development), /does not list this plugin/)
  }
})

test('asks for the panel of the manifest, and passes on nothing of what runs the worker', async () => {
  assert.equal(manifest.id, 'branchpod')
  assert.deepEqual(manifest.contributes.panels.map((one: { id: string }) => one.id), ['pods'])
  assert.equal(manifest.contributes.statusBarItems[0].command, 'branchpod.open')
  const { program, calls } = standIn()
  process.env.ELECTRON_RUN_AS_NODE = '1'
  try {
    await showPanel(program, new AbortController().signal)
  } finally {
    delete process.env.ELECTRON_RUN_AS_NODE
  }
  assert.deepEqual(calls().map(({ args, electron }) => [args, electron]), [[LIST, false], [OPEN, false]])
})

test('the command shows the panel and looks again; nothing else runs orca', async () => {
  const { program, calls } = standIn()
  const { standIn: branchpod, orca } = launch(TWO, { cli: program, times: { openMs: 20_000 } })
  await orca.sees('the pods', looked)
  await orca.commands.get('branchpod.refresh')!()
  await branchpod.quiet()
  assert.deepEqual(calls(), [])
  const looks = branchpod.callsOf('ls').length

  assert.match(String(await orca.commands.get('branchpod.open')!()), /panel is open/)
  assert.deepEqual(calls().map(({ args }) => args), [LIST, OPEN])
  await until('another look', () => branchpod.callsOf('ls').length > looks)
  assert.deepEqual(orca.logs, [])
})

test('if the panel is not shown, the command looks again, counts the pods and logs why', async () => {
  const failing = standIn({ open: `process.stderr.write('Open a workspace in Orca.\\n'); process.exitCode = 1` })
  const cases: [Program | null, RegExp][] = [
    [failing.program, /could not be shown: Open a workspace in Orca\.$/],
    [standIn({ plugins: OTHERS }).program, /does not list this plugin/],
    [[process.execPath, '-e', 'console.log("no document")'], /JSON/],
    [[join(directory, 'missing')], /ENOENT/],
    [null, /did not tell where its program is/]
  ]
  await Promise.all(
    cases.map(async ([cli, reason]) => {
      const { orca } = launch(TWO, { cli, times: { openMs: 20_000 } })
      assert.match(String(await orca.commands.get('branchpod.open')!()), /^\d pods.*feature: healthy/s)
      assert.equal(orca.logs.length, 1)
      assert.match(orca.logs[0]!, reason)
    })
  )
})

test('orca is ended when it takes too long, and when the worker stops', async () => {
  const slow = standIn({ open: 'setTimeout(() => {}, 30_000)' })
  const first = launch(TWO, { cli: slow.program, times: { openMs: 3000 } })
  assert.match(String(await first.orca.commands.get('branchpod.open')!()), /^\d pods/)
  assert.match(first.orca.logs.join(), /took too long/)

  const stopped = standIn({ open: 'setTimeout(() => {}, 30_000)' })
  const second = launch(TWO, { cli: stopped.program, times: { openMs: 20_000 } })
  await second.orca.sees('the pods', looked)
  const command = second.orca.commands.get('branchpod.open')!()
  await until('the program', () => stopped.calls().length === 2)
  second.worker.stop()
  await command
  await until('both to end', () => [...slow.calls(), ...stopped.calls()].every(({ pid }) => !alive(pid)))
})
