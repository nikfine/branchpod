// Puts the number of a port on the clipboard. Orca lets no plugin do that, so a program of the system does.
import { spawn } from 'node:child_process'
import { environment, type Program, type Variables } from './branchpod.ts'

/** Stands for the number among the arguments of a program. */
const PORT = '{port}'

/** By full path, so that nothing else of that name is run. The first one that does it is enough. */
export function systemPrograms(platform: string = process.platform, env: NodeJS.ProcessEnv = process.env): Program[] {
  if (platform === 'win32') return [[`${env.SystemRoot ?? 'C:\\Windows'}\\System32\\clip.exe`]]
  if (platform === 'darwin') return [['/usr/bin/pbcopy']]
  return [
    // Without the type it runs another program to find out, and without the text as an argument it runs `cat` to read its
    // input. It looks for both on the PATH.
    ['/usr/bin/wl-copy', '--type', 'text/plain', PORT],
    ['/usr/bin/xclip', '-selection', 'clipboard']
  ]
}

/** What went wrong, or `null`. */
function feed([program, ...args]: Program, input: string, variables: Variables, signal: AbortSignal): Promise<string | null> {
  return new Promise((resolve) => {
    const given = args.map((arg) => (arg === PORT ? input : arg))
    const env = environment(variables)
    // Without its output: those of Linux leave a process behind that has the text for as long as it is on the clipboard,
    // and it would hold a pipe open.
    const child = spawn(program, given, { env, windowsHide: true, stdio: ['pipe', 'ignore', 'ignore'], signal })
    child.on('error', (error: NodeJS.ErrnoException) => {
      if (error.name === 'AbortError') resolve('took too long')
      else resolve(error.code === 'ENOENT' ? 'was not found' : `could not be started: ${error.message}`)
    })
    child.on('exit', (code) => resolve(code === 0 ? null : code === null ? 'was killed' : `ended with code ${code}`))
    // One that ends without reading tells why with its code.
    child.stdin.on('error', () => {})
    child.stdin.end(input)
  })
}

/** Copies the number and nothing else. `ms` is for each program. Tells what went wrong, or `null`. */
export async function copyPort(
  port: number,
  programs: readonly Program[],
  { variables = {}, ms, signal }: { variables?: Variables; ms: number; signal: AbortSignal }
): Promise<string | null> {
  const problems: string[] = []
  for (const program of programs) {
    const problem = await feed(program, String(port), variables, AbortSignal.any([signal, AbortSignal.timeout(ms)]))
    if (problem === null) return null
    problems.push(`${program[0]} ${problem}`)
  }
  return `${problems.join(', ')}.`
}
