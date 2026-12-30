import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { ENVIRONMENT, HOME, readSettings } from '../src/settings.ts'

const read = (home: string, environment = '', platform = 'linux') =>
  readSettings({ [HOME]: home, [ENVIRONMENT]: environment }, platform)

test('the settings are those of the manifest', () => {
  const manifest = JSON.parse(readFileSync(new URL('../orca-plugin.json', import.meta.url), 'utf8'))
  assert.deepEqual(
    manifest.contributes.settings.map((one: { key: string }) => one.key),
    [HOME, ENVIRONMENT]
  )
})

test('reads the home and the variables', () => {
  assert.deepEqual(readSettings({}, 'linux'), {})
  assert.deepEqual(read(' /srv/pods ', '# my Docker\n\nDOCKER_HOST = ssh://box?a=b\r\nBP_MAX_PODS=4\nEMPTY='), {
    BRANCHPOD_HOME: '/srv/pods',
    DOCKER_HOST: 'ssh://box?a=b',
    BP_MAX_PODS: '4',
    EMPTY: ''
  })
  for (const home of ['D:\\Поды', 'd:/pods', '\\\\server\\c$\\pods', 'D:\\100% mine']) {
    assert.equal(read(home, '', 'win32').BRANCHPOD_HOME, home)
  }
  // Only the home has to be a path, and only Linux looks for it there.
  assert.equal(read('', 'BP_NOTE=$HOME').BP_NOTE, '$HOME')
  assert.equal(read('', 'XDG_DATA_HOME=data', 'win32').XDG_DATA_HOME, 'data')
})

test('refuses what is not clear, and repeats no value', () => {
  const cases: [string, string, string, RegExp][] = [
    ['pods', '', 'linux', /full path/],
    ['~/pods', '', 'linux', /full path/],
    ['\\pods', '', 'win32', /full path/],
    ['', 'BRANCHPOD_HOME=pods', 'linux', /line 1: .*full path/],
    ['', 'XDG_DATA_HOME=data', 'linux', /line 1: XDG_DATA_HOME must be a full path/],
    ['C:\\Users\\%USERNAME%\\pods', '', 'win32', /without variables/],
    ['/home/$USER/pods', '', 'linux', /without variables/],
    ['/home/${USER}/pods', '', 'linux', /without variables/],
    ['/a', 'BRANCHPOD_HOME=/b', 'linux', /line 1: BRANCHPOD_HOME is set twice/],
    ['', 'Docker_Host=a\nDOCKER_HOST=b', 'win32', /line 2: DOCKER_HOST is set twice/],
    ['', 'A=1\nexport TOKEN=secret', 'linux', /line 2 is not NAME=value/],
    ['', 'TOKEN="secret"', 'linux', /TOKEN without quotes/]
  ]
  for (const [home, environment, platform, message] of cases) {
    assert.throws(
      () => read(home, environment, platform),
      (error: Error) => message.test(error.message) && !error.message.includes('secret')
    )
  }
})
