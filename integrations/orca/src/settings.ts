// What a person sets for the plugin in Orca. Orca hands a plugin only a few variables of its environment, so
// those that decide which pods and which Docker branchpod works with have to be set here once more.
import type { Variables } from './branchpod.ts'

/** The keys of the settings in orca-plugin.json. */
export const HOME = 'branchpodHome'
export const ENVIRONMENT = 'environment'

const HOME_VARIABLE = 'BRANCHPOD_HOME'

function isFullPath(path: string, platform: string): boolean {
  return platform === 'win32' ? /^([a-z]:[\\/]|[\\/]{2})/i.test(path) : path.startsWith('/')
}

/** The variables for branchpod. Throws if a setting is not clear: with the wrong home or the wrong Docker, a
 *  `down` would delete what belongs to another pod. Values may be secret, so no message repeats one. */
export function readSettings(settings: Record<string, unknown>, platform: string = process.platform): Variables {
  const variables = new Map<string, string>()
  const add = (where: string, name: string, value: string): void => {
    const known = [...variables.keys()].some((one) =>
      platform === 'win32' ? one.toUpperCase() === name.toUpperCase() : one === name
    )
    if (known) throw new Error(`${where}: ${name} is set twice.`)
    if (/^(["']).*\1$/.test(value)) throw new Error(`${where}: write the value of ${name} without quotes.`)
    if (name.toUpperCase() === HOME_VARIABLE && value !== '' && !isFullPath(value, platform)) {
      throw new Error(`${where}: the branchpod home must be a full path.`)
    }
    variables.set(name, value)
  }

  const home = String(settings[HOME] ?? '').trim()
  if (home !== '') add('Branchpod home', HOME_VARIABLE, home)
  const lines = String(settings[ENVIRONMENT] ?? '').split('\n')
  lines.forEach((line, i) => {
    const plain = line.trim()
    if (plain === '' || plain.startsWith('#')) return
    const where = `Environment, line ${i + 1}`
    const [, name, value] = /^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$/.exec(plain) ?? []
    if (name === undefined || value === undefined) throw new Error(`${where} is not NAME=value.`)
    add(where, name, value)
  })
  return Object.fromEntries(variables)
}
