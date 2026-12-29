// The recorded documents and events of branchpod, and a branchpod that answers with them.
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import type { Program } from '../src/branchpod.ts'
import type { Fields } from '../src/contract.ts'

export type Recorded = { code: number; document: Fields }

/** The path of a recorded worktree. A path without a drive is not one of this computer on Windows. */
export const work = (name: string): string => (process.platform === 'win32' ? `C:/work/${name}` : `/work/${name}`)

function load(name: string): string {
  const text = readFileSync(new URL(`../fixtures/${name}`, import.meta.url), 'utf8')
  return text.replaceAll('/work/', work(''))
}

const documents = JSON.parse(load('documents.json')) as Record<string, Recorded>

export function recorded(name: string): Recorded {
  const found = documents[name]
  if (!found) throw new Error(`no recorded document ${name}`)
  return found
}

export const document = (name: string): Fields => recorded(name).document

export function events(name = 'events.jsonl'): Fields[] {
  return load(name)
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line) as Fields)
}

/** The first event of this kind and, if given, service, among the recorded ones. */
export function event(kind: string, service?: string): Fields {
  const found = events().find(
    (one) => one.event === kind && (service === undefined || (one.service as Fields | undefined)?.name === service)
  )
  if (!found) throw new Error(`no recorded event ${kind} ${service ?? ''}`)
  return found
}

export type Answers = Record<string, { code: number; document?: Fields; stdout?: string; stderr?: string; held?: boolean }>

export class StandIn {
  readonly directory = mkdtempSync(join(tmpdir(), 'branchpod-orca-'))
  readonly program: Program = [
    process.execPath,
    fileURLToPath(new URL('stand-in.mjs', import.meta.url)),
    this.directory
  ]
  #answers: Answers = {}

  constructor(answers: Answers) {
    this.answer(answers)
  }

  answer(answers: Answers): void {
    this.#answers = { ...this.#answers, ...answers }
    writeFileSync(join(this.directory, 'answers.json'), JSON.stringify(this.#answers))
  }

  /** Lets `events` write these. */
  emit(...some: Fields[]): void {
    appendFileSync(join(this.directory, 'events.jsonl'), some.map((one) => `${JSON.stringify(one)}\n`).join(''))
  }

  endEvents(code: number): void {
    writeFileSync(join(this.directory, 'events.end'), String(code))
  }

  release(): void {
    writeFileSync(join(this.directory, 'release'), '')
  }

  /** Waits until nothing but `events` runs, and nothing else is started for a while. */
  async quiet(): Promise<void> {
    let calls = -1
    while (calls !== this.calls().length) {
      calls = this.calls().length
      await pause(300)
      await until('the commands to end', () => this.calls().every(({ pid, args }) => args[0] === 'events' || !alive(pid)))
    }
  }

  calls(): { pid: number; args: string[]; home?: string; docker?: string }[] {
    try {
      const text = readFileSync(join(this.directory, 'calls.jsonl'), 'utf8')
      return text.split('\n').flatMap((line) => (line === '' ? [] : [JSON.parse(line)]))
    } catch {
      return []
    }
  }

  callsOf(command: string): string[][] {
    return this.calls().flatMap(({ args }) => (args[0] === command ? [args] : []))
  }

  remove(): void {
    // On Windows a process that was just ended may still hold a file of it.
    rmSync(this.directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
  }
}

export async function until<T>(what: string, look: () => T | false | null | undefined, ms = 10_000): Promise<T> {
  const end = Date.now() + ms
  for (;;) {
    const found = look()
    if (found) return found
    if (Date.now() > end) throw new Error(`waited in vain: ${what}`)
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
}

export const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

export function alive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}
