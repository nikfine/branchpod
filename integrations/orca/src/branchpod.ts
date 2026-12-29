// Runs branchpod: always a program and an argument array, never a shell.
import { spawn, type ChildProcess } from 'node:child_process'
import { createInterface } from 'node:readline'
import { parseDocument, readFailure, SchemaError, type Fields } from './contract.ts'

/** The program and the arguments that come before those of branchpod (none, except in tests). */
export type Program = readonly [string, ...string[]]

export const NEEDED = 'branchpod 0.5.0 or newer'

/** branchpod exits with it for a command or an option that it does not know. */
const USAGE_ERROR = 2

/** Why there is no answer. `usage`: it does not know the command, so it is too old. */
export type Problem = { state: 'missing' | 'usage' | 'schema' | 'failed'; message: string }

export type Answer =
  | { ok: true; code: number | null; document: Fields }
  | { ok: false; problem: Problem }

/** Variables that a person has set for branchpod, added to those that Orca hands on. */
export type Variables = Readonly<Record<string, string>>

/** What makes Orca's own program run the worker. The services of a pod must not inherit it. */
const OF_THE_WORKER = ['ELECTRON_RUN_AS_NODE', 'BUN_BE_BUN', 'BUN_OPTIONS']

export function environment(
  variables: Variables,
  base: NodeJS.ProcessEnv = process.env,
  platform: string = process.platform
): NodeJS.ProcessEnv {
  const env = { ...base }
  const windows = platform === 'win32'
  const keyOf = (name: string): string | undefined =>
    Object.keys(env).find((key) => (windows ? key.toUpperCase() === name.toUpperCase() : key === name))
  for (const name of OF_THE_WORKER) delete env[name]
  // Orca leaves it out, and Docker looks there for `docker compose`.
  if (windows && keyOf('ProgramFiles') === undefined) {
    env.ProgramFiles = `${env[keyOf('SystemDrive') ?? ''] ?? 'C:'}\\Program Files`
  }
  for (const [name, value] of Object.entries(variables)) env[keyOf(name) ?? name] = value
  return env
}

function start([program, ...before]: Program, args: readonly string[], variables: Variables = {}): ChildProcess {
  const env = environment(variables)
  // Not in the worktree: Windows would look for the program there first, and could not remove a
  // directory that a process works in.
  return spawn(program, [...before, ...args], { env, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] })
}

function notStarted(error: NodeJS.ErrnoException): Problem {
  return error.code === 'ENOENT'
    ? {
        state: 'missing',
        message: `The command branchpod was not found on the PATH that Orca has. Install ${NEEDED}, then restart Orca.`
      }
    : { state: 'failed', message: `branchpod could not be started: ${error.message}` }
}

const tooOld = (command: string): Problem => ({
  state: 'usage',
  message: `The installed branchpod does not know \`${command}\` as this plugin uses it. Install ${NEEDED}.`
})

/** The end of what a command wrote to stderr: for people, never parsed. */
function lastLine(stderr: string): string {
  return stderr.trimEnd().split('\n').at(-1)?.trim() ?? ''
}

function read(command: string, code: number | null, stdout: string, stderr: string): Answer {
  if (code === USAGE_ERROR && stdout.trim() === '') return { ok: false, problem: tooOld(command) }
  try {
    return { ok: true, code, document: parseDocument(stdout) }
  } catch (error) {
    if (error instanceof SchemaError) return { ok: false, problem: { state: 'schema', message: error.message } }
    const how = code === null ? 'was killed' : `ended with code ${code} and no document`
    const message = `\`branchpod ${command}\` ${how}. ${lastLine(stderr)}`.trimEnd()
    return { ok: false, problem: { state: 'failed', message } }
  }
}

export type RunOptions = {
  variables?: Variables
  /** Kills the command. Only for those that just look. */
  signal?: AbortSignal
  /** The newest line of its progress. */
  onProgress?: (line: string) => void
}

/** After the end of a command, wait this long for the end of its output: a daemon that a command of the
 *  config left running may hold it open for ever. The document is there by then. */
const OUTPUT_GRACE_MS = 1000

/** Runs a command that prints one document. Never rejects. */
export function run(program: Program, args: readonly string[], options: RunOptions = {}): Promise<Answer> {
  return new Promise((resolve) => {
    const child = start(program, args, options.variables)
    let stdout = ''
    let stderr = ''
    const kill = (): void => void child.kill()
    if (options.signal?.aborted) kill()
    options.signal?.addEventListener('abort', kill, { once: true })
    let grace: ReturnType<typeof setTimeout> | undefined
    const finish = (answer: Answer): void => {
      clearTimeout(grace)
      options.signal?.removeEventListener('abort', kill)
      child.stdout?.destroy()
      child.stderr?.destroy()
      resolve(answer)
    }
    child.stdout?.setEncoding('utf8').on('data', (data: string) => (stdout += data))
    child.stderr?.setEncoding('utf8').on('data', (data: string) => {
      stderr = (stderr + data).slice(-8192)
      const line = lastLine(stderr)
      if (line !== '') options.onProgress?.(line)
    })
    child.on('error', (error) => finish({ ok: false, problem: notStarted(error) }))
    const end = (code: number | null): void => finish(read(args[0] ?? '', code, stdout, stderr))
    child.on('exit', (code) => (grace = setTimeout(() => end(code), OUTPUT_GRACE_MS)))
    child.on('close', end)
  })
}

export type Stream = { stop(): void }

export type StreamHandlers = {
  onEvent(event: Fields): void
  /** It ended. With `retryMs` it is started again after that; without, only by a new `follow`. */
  onEnd(problem: Problem, retryMs: number | null): void
}

export type Delays = { firstMs: number; maxMs: number; steadyMs: number }

/** `steadyMs`: a stream that lasted so long starts over with the shortest delay. */
const DELAYS: Delays = { firstMs: 1000, maxMs: 60_000, steadyMs: 60_000 }

/** Keeps one `branchpod events --json` running until `stop`. If the worker is killed and cannot stop it,
 *  branchpod ends by itself: nobody reads its next heartbeat. */
export function follow(
  program: Program,
  handlers: StreamHandlers,
  { delays = DELAYS, variables }: { delays?: Delays | undefined; variables?: Variables } = {}
): Stream {
  let child: ChildProcess | null = null
  let timer: ReturnType<typeof setTimeout> | undefined
  let delay = delays.firstMs
  let stopped = false
  const stop = (): void => {
    stopped = true
    clearTimeout(timer)
    process.off('exit', stop)
    child?.kill()
  }
  // Also when the worker crashes: `deactivate` is not called then.
  process.once('exit', stop)

  const connect = (): void => {
    const current = start(program, ['events', '--json'], variables)
    child = current
    const since = Date.now()
    let stderr = ''
    let problem: Problem | null = null
    let ended = false
    const end = (code: number | null): void => {
      if (ended || stopped) return
      ended = true
      if (code === USAGE_ERROR) problem ??= tooOld('events')
      problem ??= {
        state: 'failed',
        message: `\`branchpod events\` ended (${code === null ? 'killed' : `code ${code}`}). ${lastLine(stderr)}`.trimEnd()
      }
      // Trying again helps with nothing else.
      if (problem.state !== 'failed') {
        process.off('exit', stop)
        handlers.onEnd(problem, null)
        return
      }
      if (Date.now() - since >= delays.steadyMs) delay = delays.firstMs
      timer = setTimeout(connect, delay)
      handlers.onEnd(problem, delay)
      delay = Math.min(delay * 2, delays.maxMs)
    }
    current.stderr?.setEncoding('utf8').on('data', (data: string) => (stderr = (stderr + data).slice(-8192)))
    current.on('error', (error) => {
      problem = notStarted(error)
      end(null)
    })
    current.on('close', end)
    if (!current.stdout) return
    createInterface({ input: current.stdout, crlfDelay: Infinity }).on('line', (line) => {
      if (stopped || problem) return
      try {
        const event = parseDocument(line)
        const failure = readFailure(event)
        if (failure) problem = { state: 'failed', message: failure.message }
        else handlers.onEvent(event)
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        problem = { state: error instanceof SchemaError ? 'schema' : 'failed', message }
        current.kill()
      }
    })
  }
  connect()
  return { stop }
}
