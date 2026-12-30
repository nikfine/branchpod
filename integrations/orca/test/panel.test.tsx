// Needs Orca: `orca plugin test integrations/orca`.
import { assert, hostError, mockHost, mount, mountWorker, stored, test, type TestElement, type TestPanel } from 'orca/testing'
import * as panel from '../src/panel.tsx'
import type { View } from '../src/protocol.ts'
import * as worker from '../src/worker.ts'
import { work } from './recorded.ts'
import { views } from './views.ts'

/** The requests of the panel, except for the first one. */
type Asked = { name: string; input: unknown }[]

async function open(view: View, requests: Record<string, unknown> = {}, cards = {}, version = 2): Promise<{ drawn: TestPanel; asked: Asked }> {
  const asked: Asked = []
  const note = (name: string) => (input: unknown) => {
    asked.push({ name, input })
    return null
  }
  const names = ['pod.up', 'down.ask', 'down.cancel', 'down.confirm', 'operation.dismiss', 'logs.open', 'workspace.open', 'port.copy']
  const host = mockHost({
    requests: { ...Object.fromEntries(names.map((name) => [name, note(name)])), 'view.get': view, ...requests }
  })
  return { drawn: await mount(panel, { host, persisted: { plugin: { cards: stored(cards, version) } } }), asked }
}

const text = (drawn: TestPanel): string => JSON.stringify(drawn.tree())
/** The one that takes a pod down has only a character as its text. */
const STOP = '■'
const buttons = (drawn: TestPanel): string[] =>
  drawn.findAll({ type: 'Button' }).map((one) => (one.text === STOP ? String(one.props.tooltip) : one.text))
function stopOf(drawn: TestPanel, name: string): TestElement {
  const found = drawn.findAll({ type: 'Button', text: STOP }).find((one) => one.props.tooltip === `Take down ${name}…`)
  assert.ok(found, name)
  return found
}
type Node = ReturnType<TestPanel['tree']>
const icons = (drawn: TestPanel): string[] => drawn.findAll({ type: 'IconButton' }).map((one) => one.label ?? '')
const other = views.other_degraded.others[0]!
const LONG = other.name
/** As if a person had expanded the card of the other pod. */
const EXPANDED = { [other.id]: true }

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
    degraded: /degraded.*service worker: exited.*branchpod up.*exited, code 3/,
    busy: /busy.*at work on this pod/,
    unfinished: /unfinished.*would delete \.env.*teardown of app/,
    not_listed: /lists only a part/,
    up_incomplete: /only half up.*would delete \.env.*teardown of app/,
    confirming_again: /has changed since you were asked.*another BRANCHPOD_HOME/,
    confirming_not_live: /no live events now.*looks the same.*moment before the teardown.*another BRANCHPOD_HOME.*went well/,
    orphaned: /orphaned/,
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
    offered[name] = [...buttons(drawn), ...icons(drawn)]
    for (const one of offered[name]) all.add(one.replace(/ \d+$/, ''))
    await drawn.unmount()
  }
  const has = (name: keyof typeof views, button: string): boolean => offered[name]?.includes(button) ?? false
  assert.ok(has('no_pod', 'Bring up a pod'))
  assert.ok(has('degraded', 'Bring up feature again'))
  for (const name of ['unfinished', 'left', 'healthy', 'orphaned', 'no_config', 'not_local'] as const) {
    assert.ok(!has(name, 'Bring up a pod') && !has(name, 'Bring up feature again'), name)
  }
  const verbs = [...all].map((one) => one.replace(/(Bring up|Take down|Expand|Collapse) (?!a pod).*?( again|…|)$/, '$1 *$2'))
  assert.deepEqual([...new Set(verbs)].sort(), [
    'Bring up * again',
    'Bring up a pod',
    'Cancel',
    'Collapse *',
    'Dismiss',
    'Expand *',
    'Open the log of web in a terminal',
    'Open the log of worker in a terminal',
    'Refresh',
    'Take down *',
    'Take down *…',
    'api',
    'web'
  ])
})

test('nothing can be pressed for a pod while branchpod is at work on it', async () => {
  const { drawn } = await open(views.busy)
  assert.equal(stopOf(drawn, 'feature').disabled, true)
  const other = await open(views.bringing_up)
  assert.equal(other.drawn.find({ text: 'Bring up a pod' })?.disabled, true)
})

test('down is confirmed at the pod, with the worktree and what is deleted', async () => {
  const { drawn, asked } = await open(views.healthy)
  await drawn.press(stopOf(drawn, 'feature'))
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

test('a healthy pod has only a dot, any other state a word, too, and the toolbar has the state as its name', async () => {
  const states = { healthy: 'success', degraded: 'warning', unfinished: 'warning', busy: 'accent', orphaned: 'warning' }
  for (const [name, tone] of Object.entries(states)) {
    const view = structuredClone(views[name as keyof typeof states])
    if (name === 'orphaned') Object.assign(view.current, { pod: null, state: 'no_pod' })
    view.others = view.others.filter((one) => name === 'orphaned' && one.state === name).slice(0, 1)
    const { drawn } = await open(view)
    assert.equal(drawn.find({ type: 'Text', text: '●' })?.props.tone, tone, name)
    assert.equal(drawn.find({ type: 'Text', text: name }) !== null, name !== 'healthy', name)
    const pod = view.current.pod ?? view.others[0]!
    assert.ok(drawn.find({ type: 'Toolbar', label: `${pod.name}: ${name}` }), name)
    await drawn.unmount()
  }
  const orphan = views.orphaned.others.find((one) => one.state === 'orphaned')!
  const { drawn } = await open(views.orphaned, {}, { [orphan.id]: true })
  assert.match(text(drawn), /worktree is gone/)
  // What is at work comes before what is unfinished.
  const view = structuredClone(views.busy)
  view.current.pod!.unfinished = 'down'
  assert.ok((await open(view)).drawn.find({ type: 'Toolbar', label: 'feature: busy' }))
})

test('a pod without a known worktree or state offers nothing but its details', async () => {
  for (const change of [{ worktree: null }, { state: 'unknown' }]) {
    const view = structuredClone(views.other_degraded)
    Object.assign(view.others[0]!, change)
    view.current.pod = null
    const { drawn } = await open(view)
    assert.deepEqual(icons(drawn), ['Refresh', `Expand ${LONG}`])
    assert.deepEqual(buttons(drawn), [])
    await drawn.unmount()
  }
})

test('at first only the card of the open workspace is expanded', async () => {
  const { drawn } = await open(views.other_degraded)
  assert.ok(drawn.find({ label: 'Collapse feature' }))
  assert.ok(drawn.find({ label: `Expand ${LONG}` }))
  assert.ok(drawn.find({ text: 'web 8010' }))
  assert.match(text(drawn), /degraded/)
  assert.doesNotMatch(text(drawn), /service worker: exited/)

  await drawn.press({ label: `Expand ${LONG}` })
  assert.match(text(drawn), /service worker: exited.*branchpod up/)
  await drawn.press({ label: `Collapse ${LONG}` })
  assert.doesNotMatch(text(drawn), /service worker: exited/)
})

test('a chosen card stays so in another workspace and over a restart, until its pod is gone', async () => {
  const { drawn } = await open(views.other_degraded, {}, { gone: true })
  await drawn.press({ label: 'Collapse feature' })
  const id = views.other_degraded.current.pod!.id
  assert.deepEqual(drawn.persisted.plugin.cards, { [id]: false })
  assert.equal(drawn.find({ text: 'web 8010' }), null)

  // The other workspace is opened, then the first one again.
  const { current, others } = views.other_degraded
  await drawn.post('view.changed', { ...views.other_degraded, current: { ...current, pod: others[0]! }, others: [current.pod!] })
  assert.ok(drawn.find({ label: `Collapse ${LONG}` }))
  assert.ok(drawn.find({ label: 'Expand feature' }))
  await drawn.post('view.changed', views.other_degraded)
  assert.ok(drawn.find({ label: 'Expand feature' }))

  const again = await open(views.other_degraded, {}, { [id]: false })
  assert.ok(again.drawn.find({ label: 'Expand feature' }))
})

/** The other pod becomes that of the open workspace. */
function switched(): View {
  const { current, others } = views.other_degraded
  return { ...views.other_degraded, current: { ...current, pod: others[0]! }, others: [current.pod!] }
}

test('the card of the open workspace is expanded also if the workspace is known only later, and after a switch', async () => {
  const { drawn } = await open(views.starting)
  await drawn.post('view.changed', views.other_degraded)
  assert.ok(drawn.find({ label: 'Collapse feature' }))
  await drawn.post('view.changed', switched())
  assert.ok(drawn.find({ label: `Collapse ${LONG}` }))
  assert.ok(drawn.find({ label: 'Expand feature' }))
})

test('a card that was only looked into and put back is expanded when its workspace is opened', async () => {
  const { drawn } = await open(views.other_degraded)
  await drawn.press({ label: `Expand ${LONG}` })
  await drawn.press({ label: `Collapse ${LONG}` })
  assert.deepEqual(drawn.persisted.plugin.cards, {})
  await drawn.post('view.changed', switched())
  assert.ok(drawn.find({ label: `Collapse ${LONG}` }))
})

test('what version 1 has kept does not count, as it had such cards, too', async () => {
  const id = views.other_degraded.current.pod!.id
  const { drawn } = await open(views.other_degraded, {}, { [id]: false, [other.id]: false }, 1)
  assert.ok(drawn.find({ label: 'Collapse feature' }))
  assert.ok(drawn.find({ label: `Expand ${LONG}` }))
})

test('a collapsed card shows a question, a command at work and a failure', async () => {
  const asked = await open(views.other_confirming)
  assert.ok(asked.drawn.find({ label: 'Expand feature' }))
  assert.ok(asked.drawn.find({ text: 'Take down feature' }))
  assert.match(text(asked.drawn), /deleted from the worktree.*\.env/)

  const left = await open(views.other_down_left)
  assert.ok(left.drawn.find({ label: 'Expand feature' }))
  assert.match(text(left.drawn), /is left.*command app/)

  const view = structuredClone(views.other_degraded)
  view.others[0]!.operation = views.bringing_up.current.operation
  const working = await open(view)
  assert.ok(working.drawn.find({ label: `Expand ${LONG}` }))
  assert.match(text(working.drawn), /starting web/)
  assert.equal(stopOf(working.drawn, LONG).disabled, true)
})

test('the path of another pod opens its workspace, and the worker is told only the pod', async () => {
  const { drawn, asked } = await open(views.other_degraded, {}, EXPANDED)
  await drawn.press({ type: 'Button', text: /ветка-é$/ })
  assert.deepEqual(asked, [{ name: 'workspace.open', input: { pod: other.id } }])
  assert.equal(drawn.find({ type: 'Button', text: /ветка-é$/ })?.props.tooltip, `Open ${other.worktree}`)
})

test('the path is plain text for the open workspace and for a pod without one', async () => {
  const { drawn } = await open(views.other_unmatched, {}, EXPANDED)
  const paths = [/feature-x$/, /ветка-é$/]
  for (const path of paths) {
    assert.equal(drawn.find({ type: 'Button', text: path }), null)
    assert.ok(drawn.findAll({ type: 'Text', text: path }).some((one) => one.props.truncate === true))
  }
})

test('a workspace that cannot be opened says why', async () => {
  const refuse = () => {
    throw hostError('not_found', 'there is no such workspace')
  }
  const { drawn } = await open(views.other_degraded, { 'workspace.open': refuse }, EXPANDED)
  await drawn.press({ type: 'Button', text: /ветка-é$/ })
  assert.match(text(drawn), /did not work.*no such workspace/)
})

test('the stop button is filled, looks like an icon and has a name', async () => {
  const { drawn } = await open(views.healthy)
  const { size, variant, tone } = stopOf(drawn, 'feature').props
  assert.deepEqual([size, variant, tone], ['xs', 'ghost', undefined])
  // Without the variant selector that makes an emoji of it.
  assert.equal(stopOf(drawn, 'feature').text, '\u25a0')
  assert.ok(drawn.find({ type: 'Toolbar', label: 'Take down feature…' }))
})

test('the stop button stands right after the name, before all that comes and goes with the state', async () => {
  for (const [name, after] of [['healthy', []], ['degraded', ['play']], ['busy', []]] as const) {
    const { drawn } = await open(views[name])
    const drawnInOrder = (node: Node): string[] => {
      if (node === null || typeof node === 'string') return node === null ? [] : [node]
      return node.type === 'IconButton' ? [String(node.props?.icon)] : (node.children ?? []).flatMap(drawnInOrder)
    }
    const all = drawnInOrder(drawn.tree())
    const from = all.indexOf('●')
    assert.deepEqual(all.slice(from, from + 4 + after.length), ['●', 'feature', STOP, ...after, 'expand'], name)
    await drawn.unmount()
  }
})

test('the word for the state has a line of its own right below the name, in a collapsed card, too', async () => {
  const has = (node: Node, words: string): boolean => JSON.stringify(node).includes(`"${words}"`)
  /** Of the innermost element with the name of the pod in its first child, what follows that child. */
  const below = (node: Node, name: string): Node[] | null => {
    if (node === null || typeof node === 'string') return null
    const children = node.children ?? []
    const [inner] = children.flatMap((one) => below(one, name) ?? [])
    if (inner !== undefined) return [inner]
    return node.type === 'Stack' && children[0] !== undefined && has(children[0], name) && has(children[0], '●') ? children.slice(1, 2) : null
  }
  const wordBelow = (drawn: TestPanel, name: string): unknown => {
    const [next] = below(drawn.tree(), name) ?? []
    return next && typeof next !== 'string' && next.type === 'Text' ? next.children : null
  }
  for (const name of ['degraded', 'busy', 'unfinished'] as const) {
    const { drawn } = await open(views[name])
    assert.deepEqual(wordBelow(drawn, 'feature'), [name])
    await drawn.press({ label: 'Collapse feature' })
    assert.deepEqual(wordBelow(drawn, 'feature'), [name])
    await drawn.unmount()
  }
  const { drawn } = await open(views.other_degraded)
  assert.deepEqual(wordBelow(drawn, LONG), ['degraded'])
  assert.equal(wordBelow(drawn, 'feature'), null)
})

test('the chevron points right while a card is collapsed, and down when it is expanded', async () => {
  const { drawn } = await open(views.other_degraded)
  const icon = (label: string) => drawn.find({ type: 'IconButton', label })?.props.icon
  assert.equal(icon(`Expand ${LONG}`), 'next')
  await drawn.press({ label: `Expand ${LONG}` })
  assert.equal(icon(`Collapse ${LONG}`), 'expand')
  assert.equal(icon('Collapse feature'), 'expand')
})

test('the controls of a card keep their keys, whatever comes and goes around them', async () => {
  const keys = (drawn: TestPanel) => {
    const stop = drawn.findAll({ type: 'Toolbar', label: 'Take down feature…' })
    return [...stop, ...drawn.findAll({ type: 'IconButton', label: / feature( again)?$/ })].map((one) => one.key)
  }
  const { drawn } = await open(views.healthy)
  assert.deepEqual(keys(drawn), ['stop', 'toggle'])
  await drawn.post('view.changed', views.degraded)
  assert.deepEqual(keys(drawn), ['stop', 'up', 'toggle'])
})

test('while a question is open, its pod has no buttons besides those of the question', async () => {
  const view = structuredClone(views.confirming)
  view.current.pod!.state = 'degraded'
  const { drawn } = await open(view)
  assert.ok(!buttons(drawn).includes('Take down feature…'))
  assert.ok(!icons(drawn).includes('Bring up feature again'))
  assert.ok(buttons(drawn).includes('Take down feature'))
})

test('the second press of a double click does nothing on another card', async () => {
  let refuse = true
  const asked: unknown[] = []
  const { drawn } = await open(views.other_degraded, {
    'down.ask': (input: unknown) => {
      asked.push(input)
      if (refuse) throw hostError('conflict', 'branchpod is at work on feature.')
      return null
    },
    'pod.up': (input: unknown) => {
      asked.push(input)
      return null
    }
  })
  const feature = { pod: views.other_degraded.current.pod!.id }
  await drawn.press(stopOf(drawn, 'feature'))
  assert.match(text(drawn), /did not work/)
  refuse = false
  // The box goes, and the cards move.
  await drawn.press(stopOf(drawn, 'feature'))
  assert.ok(!text(drawn).includes('did not work'))
  await drawn.press({ label: `Bring up ${LONG} again` })
  await drawn.press(stopOf(drawn, LONG))
  assert.deepEqual(asked, [feature, feature])

  await new Promise((resolve) => setTimeout(resolve, 650))
  await drawn.press(stopOf(drawn, LONG))
  assert.deepEqual(asked, [feature, feature, { pod: other.id }])
})

test('a quick press after a refresh counts', async () => {
  const { drawn, asked } = await open(views.other_degraded, { 'view.refresh': views.other_degraded })
  await drawn.press({ label: 'Refresh' })
  await drawn.press(stopOf(drawn, LONG))
  assert.deepEqual(asked, [{ name: 'down.ask', input: { pod: other.id } }])
})

test('Orca tells the cards apart by their pods', async () => {
  const { drawn } = await open(views.other_degraded)
  const keys = drawn.findAll({ type: 'Card' }).map((card) => card.key ?? '')
  const pods = [views.other_degraded.current.pod!, ...views.other_degraded.others].map((pod) => pod.id)
  assert.equal(keys.length, pods.length)
  for (const [i, pod] of pods.entries()) assert.ok(keys[i]?.includes(pod), `${pod}: ${keys[i]}`)
})

test('a long name is cut and cannot push the buttons away', async () => {
  const { drawn } = await open(views.other_degraded)
  assert.equal(drawn.find({ type: 'Text', text: LONG })?.props.truncate, true)
  const fixed = (node: Node): string[] => {
    if (node === null || typeof node === 'string') return []
    if (node.type === 'Box' && node.props?.shrink === false) return [JSON.stringify(node)]
    return (node.children ?? []).flatMap(fixed)
  }
  for (const label of [`Take down ${LONG}…`, `Bring up ${LONG} again`, `Expand ${LONG}`]) {
    assert.ok(fixed(drawn.tree()).some((box) => box.includes(label)), label)
  }
})

test('up, logs and results are passed to the worker', async () => {
  const { drawn, asked } = await open(views.up_refused)
  await drawn.press({ text: 'Bring up a pod' })
  await drawn.press({ text: 'Dismiss' })
  assert.deepEqual(asked, [
    { name: 'pod.up', input: { path: work('fix') } },
    { name: 'operation.dismiss', input: { path: work('fix') } }
  ])
  const healthy = await open(views.healthy)
  await healthy.drawn.press({ label: 'Open the log of web in a terminal' })
  assert.deepEqual(healthy.asked, [{ name: 'logs.open', input: { pod: views.healthy.current.pod!.id, service: 'web' } }])
  const degraded = await open(views.degraded)
  await degraded.drawn.press({ label: 'Bring up feature again' })
  assert.deepEqual(degraded.asked, [{ name: 'pod.up', input: { path: work('feature-x') } }])
})

/** The icon and the tooltip of the button of a port. */
function portOf(drawn: TestPanel, port: string): unknown[] {
  const button = drawn.find({ type: 'Button', text: port })
  return [button?.props.icon, button?.props.tooltip]
}

test('a press on a port copies it, and the button says so for a while', async () => {
  const { drawn, asked } = await open(views.healthy)
  const pod = views.healthy.current.pod!.id
  assert.deepEqual(portOf(drawn, 'web 8010'), ['copy', 'Copy 8010'])
  await drawn.press({ text: 'web 8010' })
  // By its name: the worker has the number.
  assert.deepEqual(asked, [{ name: 'port.copy', input: { pod, name: 'web' } }])
  assert.deepEqual(portOf(drawn, 'web 8010'), ['check', 'Copied 8010'])
  assert.deepEqual(portOf(drawn, 'api 9010'), ['copy', 'Copy 9010'])

  // The time of the first one does not end that of the second.
  await new Promise((resolve) => setTimeout(resolve, 1200))
  await drawn.settled()
  await drawn.press({ text: 'api 9010' })
  assert.deepEqual(portOf(drawn, 'web 8010'), ['copy', 'Copy 8010'])
  await new Promise((resolve) => setTimeout(resolve, 1200))
  await drawn.settled()
  assert.deepEqual(portOf(drawn, 'api 9010'), ['check', 'Copied 9010'])
  await new Promise((resolve) => setTimeout(resolve, 1200))
  await drawn.settled()
  assert.deepEqual(portOf(drawn, 'api 9010'), ['copy', 'Copy 9010'])
  assert.deepEqual(drawn.errors, [])
})

test('a port that was not copied is named, and its button does not say otherwise', async () => {
  let refuse = false
  const { drawn } = await open(views.healthy, {
    'port.copy': () => {
      if (refuse) throw hostError('conflict', '/usr/bin/xclip was not found.')
      return null
    }
  })
  await drawn.press({ text: 'web 8010' })
  refuse = true
  await drawn.press({ text: 'web 8010' })
  assert.match(text(drawn), /did not work.*Port 8010 was not copied\. .*xclip was not found/)
  assert.deepEqual(portOf(drawn, 'web 8010'), ['copy', 'Copy 8010'])
})

test('a refused press says why, until the next one', async () => {
  let refuse = true
  const { drawn } = await open(views.healthy, {
    'down.ask': () => {
      if (refuse) throw hostError('conflict', 'branchpod is at work on feature.')
      return null
    }
  })
  await drawn.press(stopOf(drawn, 'feature'))
  assert.match(text(drawn), /did not work.*at work on feature/)
  refuse = false
  await drawn.press(stopOf(drawn, 'feature'))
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
