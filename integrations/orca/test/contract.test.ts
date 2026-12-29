import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  applyEvent,
  parseDocument,
  readFailure,
  readList,
  readStatus,
  readUsage,
  SchemaError,
  type StreamedPods
} from '../src/contract.ts'
import { document, event, events, work } from './recorded.ts'

test('reads the pods of ls', () => {
  assert.deepEqual(readList(document('ls-empty')), [])
  const pods = readList(document('ls-two'))
  assert.equal(pods.length, 2)
  const pod = pods.find((one) => one.worktree === work('feature-x'))
  assert.equal(pod?.state, 'healthy')
  assert.deepEqual(pod?.ports, [
    { name: 'api', port: 9010 },
    { name: 'web', port: 8010 }
  ])
  assert.deepEqual(
    readList(document('ls-orphaned')).map((one) => one.state),
    ['healthy', 'orphaned']
  )
})

test('reads the services, the problems and what down deletes from status', () => {
  const healthy = readStatus(document('status-healthy'))
  assert.equal(healthy.health, 'healthy')
  assert.deepEqual(healthy.services, [
    { name: 'web', state: 'running', exit: null },
    { name: 'worker', state: 'running', exit: null }
  ])
  assert.deepEqual(healthy.files, ['.env'])
  assert.deepEqual(healthy.commands, ['app'])

  const degraded = readStatus(document('status-degraded'))
  assert.deepEqual(degraded.problems, ['service worker: exited'])
  assert.equal(degraded.services[1]?.exit, 'code 3')
  assert.match(degraded.hint ?? '', /branchpod up/)

  assert.equal(readStatus(document('status-no-pod')).pod, null)
  assert.equal(readStatus(document('status-busy')).health, 'busy')
  assert.equal(readStatus(document('status-unfinished')).unfinished, 'up')
})

test('what a down has deleted already is not named again', () => {
  const left = readStatus(document('status-left'))
  assert.equal(left.unfinished, 'down')
  assert.deepEqual(left.files, [])
  assert.deepEqual(left.commands, ['app'])
  assert.match(left.problems[0] ?? '', /^command app: failed \(.*exit status: 1\)$/)
})

test('a link is not named among the files that are deleted', () => {
  const resources = [
    { kind: 'file', name: 'vendor', status: 'live', data: { type: 'link' } },
    { kind: 'file', name: '.env', status: 'live', data: { type: 'file' } },
    { kind: 'file', name: 'newer', status: 'live', data: {} }
  ]
  assert.deepEqual(readStatus({ schema: 1, resources }).files, ['.env', 'newer'])
})

test('reads the limits of usage', () => {
  assert.equal(readUsage(document('usage-free'))?.reason, null)
  const full = readUsage(document('usage-full'))
  assert.equal(full?.reason, 'max_pods')
  assert.equal(full?.pods, full?.max)
  assert.equal(readUsage(document('usage-no-config')), null)
})

test('reads the code of a failure', () => {
  assert.equal(readFailure(document('up-created')), null)
  const codes = {
    'usage-no-config': 'no_config',
    'usage-config-invalid': 'config_invalid',
    'usage-not-a-worktree': 'not_a_worktree',
    'up-limit': 'limit_reached',
    'up-incomplete': 'incomplete'
  }
  for (const [name, code] of Object.entries(codes)) assert.equal(readFailure(document(name))?.code, code)
})

test('another schema and what is no document are told apart', () => {
  assert.throws(() => parseDocument('{"schema":2,"pods":[]}'), SchemaError)
  assert.throws(() => parseDocument('{"pods":[]}'), (error) => !(error instanceof SchemaError))
  assert.throws(() => parseDocument('pods: 2'), (error) => !(error instanceof SchemaError))
})

test('documents with missing and unknown fields are read', () => {
  assert.deepEqual(readList({ schema: 1, pods: [{ id: 'a', new: 1 }, { worktree: '/a' }, null] }), [
    { id: 'a', worktree: null, state: 'unknown', ports: [], error: null }
  ])
  assert.deepEqual(readList({ schema: 1 }), [])
  assert.deepEqual(readStatus({ schema: 1 }).services, [])
})

test('follows the recorded stream', () => {
  let pods: StreamedPods = new Map()
  const seen = new Set<string>()
  for (const one of events()) {
    const before = pods
    pods = applyEvent(pods, one)
    if (one.event === 'heartbeat' || one.error) assert.equal(pods, before)
    for (const pod of pods.values()) for (const { name, state } of pod.services) seen.add(`${name} ${state}`)
  }
  for (const state of ['worker running', 'worker exited', 'worker stopped']) assert.ok(seen.has(state), state)
})

test('a busy pod of a snapshot is not unfinished', () => {
  const [snapshot] = events('events-while-busy.jsonl')
  assert.ok(snapshot)
  const pods = applyEvent(new Map(), snapshot)
  assert.equal(pods.size, 2)
  for (const pod of pods.values()) assert.equal(pod.unfinished, null)
})

test('an event of an unknown kind changes nothing, and an unknown field does no harm', () => {
  const started = event('service.started')
  const pods = applyEvent(new Map(), { ...started, new: { a: 1 } })
  assert.equal(pods.size, 1)
  assert.equal(applyEvent(pods, { ...started, event: 'service.paused' }), pods)
  assert.equal(applyEvent(pods, { schema: 1, event: 'service.started' }), pods)
})
