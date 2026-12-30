// Shows the panel of this plugin. No method of the host does that, so the program of Orca does.
import { execFile } from 'node:child_process'
import { isAbsolute } from 'node:path'
import { fileURLToPath } from 'node:url'
import { environment, type Program } from './branchpod.ts'
import { fields, list, text } from './contract.ts'

/** As in the manifest. */
const ID = 'branchpod'
const PANEL = 'pods'

/** Orca tells a worker the full path of its own program. Whatever `orca` is on the PATH may belong to another Orca. */
export function orcaProgram(env: NodeJS.ProcessEnv = process.env): Program | null {
  const path = env.ORCA_CLI_COMMAND
  return path !== undefined && isAbsolute(path) ? [path] : null
}

/** The key of the plugin in `directory`, from what `orca plugin list` says. It begins with the publisher, which depends on
 *  where the plugin was installed from. */
export function ownKey(listed: unknown, directory: string): string {
  const plugins = list(fields(fields(listed).result).plugins).flatMap(({ pluginKey, isDev }) => {
    const key = text(pluginKey)
    return key?.endsWith(`.${ID}`) ? [{ key, isDev: isDev === true }] : []
  })
  // There may be an installed one and one under development. Orca keeps the first in a directory that has the key as its name.
  const names = directory.split(/[\\/]/)
  const own = plugins.find(({ key }) => names.includes(key)) ?? plugins.find(({ isDev }) => isDev)
  if (!own) throw new Error('Orca does not list this plugin.')
  return own.key
}

function ask([program, ...before]: Program, args: string[], signal: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    const options = { env: environment({}), windowsHide: true, signal }
    execFile(program, [...before, ...args], options, (error, stdout, stderr) => {
      if (error) reject(new Error(signal.aborted ? 'orca took too long.' : stderr.trim() || error.message))
      else resolve(stdout)
    })
  })
}

const HERE = fileURLToPath(new URL('..', import.meta.url))

/** Rejects with the reason if the panel is not shown. */
export async function showPanel(program: Program | null, signal: AbortSignal, directory = HERE): Promise<void> {
  if (!program) throw new Error('Orca did not tell where its program is.')
  const key = ownKey(JSON.parse(await ask(program, ['plugin', 'list', '--json'], signal)), directory)
  await ask(program, ['plugin', 'open', key, '--panel', PANEL], signal)
}
