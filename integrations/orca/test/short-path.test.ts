import assert from 'node:assert/strict'
import { test } from 'node:test'
import { shortPath } from '../src/short-path.ts'

test('a path keeps its end, in whole directories', () => {
  const cases = [
    ['C:\\Users\\someone\\orca\\workspaces\\project\\28-a-plugin', '…\\workspaces\\project\\28-a-plugin'],
    ['C:\\Users\\Жанна\\orca\\рабочие места\\проект\\ветка-é', '…\\orca\\рабочие места\\проект\\ветка-é'],
    ['C:/Users/someone/orca/workspaces/project/28-a-plugin', '…\\workspaces\\project\\28-a-plugin'],
    ['/home/someone/orca/workspaces/проект/ветка-é/', '…/orca/workspaces/проект/ветка-é'],
    ['/home/someone/orca/workspaces/one/with\\backslash', '…/orca/workspaces/one/with\\backslash']
  ] as const
  for (const [path, short] of cases) assert.equal(shortPath(path), short)
})

test('a path that fits stays as it is', () => {
  for (const path of ['C:\\work\\ветка', '/srv/a', '/', `/${'я'.repeat(35)}`]) assert.equal(shortPath(path), path)
})

test('never longer than asked for, also with a last name that is too long by itself', () => {
  assert.equal(shortPath('/work/a-branch-with-a-long-name', 10), '…long-name')
  // Not in the middle of a character.
  assert.equal(shortPath(`/work/${'🌱'.repeat(20)}`, 5), '…🌱🌱🌱🌱')
  assert.equal(shortPath(`/work/${'e\u0301'.repeat(10)}`, 4), '…e\u0301')
  const path = '/one/two/three/four/five'
  for (let longest = 3; longest < 30; longest++) assert.ok([...shortPath(path, longest)].length <= longest, String(longest))
})
