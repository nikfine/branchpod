import assert from 'node:assert/strict'
import { test } from 'node:test'
import { isLocal, matchPods, pathKey } from '../src/paths.ts'

const none = async (): Promise<null> => null

test('on Windows, separators, letter case and the long form do not matter', () => {
  const key = pathKey('C:\\Work\\Ветка-É', 'win32')
  for (const path of ['c:/work/ветка-é', 'C:\\work\\ВЕТКА-é\\', '\\\\?\\C:\\Work\\Ветка-É', 'C:/Work/Ветка-É/']) {
    assert.equal(pathKey(path, 'win32'), key, path)
  }
  assert.equal(pathKey('\\\\?\\UNC\\server\\share\\a', 'win32'), pathKey('//server/share/a', 'win32'))
  assert.notEqual(pathKey('C:\\work\\a', 'win32'), pathKey('C:\\work\\ab', 'win32'))
})

test('elsewhere, letter case matters, and macOS takes both forms of an accented letter', () => {
  assert.notEqual(pathKey('/work/A', 'linux'), pathKey('/work/a', 'linux'))
  assert.equal(pathKey('/work/a/', 'linux'), '/work/a')
  assert.equal(pathKey('/', 'linux'), '/')
  assert.equal(pathKey('/work/e\u0301', 'darwin'), pathKey('/work/\u00e9', 'darwin'))
  assert.notEqual(pathKey('/work/e\u0301', 'linux'), pathKey('/work/\u00e9', 'linux'))
})

test('workspaces of other hosts and of WSL are not local', () => {
  assert.ok(isLocal({ path: '/work/a', hostId: null }, 'linux'))
  assert.ok(isLocal({ path: 'C:\\work\\a', hostId: 'local' }, 'win32'))
  assert.ok(!isLocal({ path: '/work/a', hostId: 'ssh:box' }, 'linux'))
  for (const path of ['/home/a', '\\\\wsl.localhost\\Ubuntu\\home\\a', '//wsl$/Ubuntu/home/a']) {
    assert.ok(!isLocal({ path, hostId: 'local' }, 'win32'), path)
  }
})

test('pods find their workspaces, whatever the spelling', async () => {
  const pods = [
    { id: 'a', worktree: 'C:\\Work\\Ветка' },
    { id: 'b', worktree: 'C:\\Work\\b' },
    { id: 'c', worktree: null }
  ]
  const workspaces = [
    { id: '1', name: 'branch', path: 'c:/work/ветка' },
    { id: '2', name: 'other', path: 'C:\\Work\\other' }
  ]
  const matched = await matchPods(pods, workspaces, none, 'win32')
  assert.deepEqual([...matched].map(([id, workspace]) => [id, workspace.id]), [['a', '1']])
})

test('the file system is asked only about workspaces that spelling does not match', async () => {
  const asked: string[] = []
  const resolve = async (path: string): Promise<string> => {
    asked.push(path)
    return path.replace('/link/', '/work/')
  }
  const pods = [
    { id: 'a', worktree: '/work/a' },
    { id: 'b', worktree: '/work/b' }
  ]
  const workspaces = [
    { id: '1', name: 'a', path: '/work/a' },
    { id: '2', name: 'b', path: '/link/b' }
  ]
  const matched = await matchPods(pods, workspaces, resolve, 'linux')
  assert.equal(matched.get('b')?.id, '2')
  assert.deepEqual(asked, ['/link/b'])

  asked.length = 0
  await matchPods(pods.slice(0, 1), workspaces, resolve, 'linux')
  assert.deepEqual(asked, [])
})
