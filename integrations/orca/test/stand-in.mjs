// Stands in for branchpod: `node stand-in.mjs <directory> <arguments of branchpod>`.
//
// answers.json    by command (`ls`) or command and path (`status /work/a`): { code, document, stdout, stderr, held }
// release         lets those answers go that are `held` until then
// events.jsonl    what `events` writes; lines that are added later are written, too
// events.end      ends `events` with the code in it
// calls.jsonl     the calls it got, with their process ids and the variables that the tests set
import { appendFileSync, existsSync, readFileSync } from 'node:fs'
import { join } from 'node:path'

const [directory, ...args] = process.argv.slice(2)
const file = (name) => join(directory, name)
appendFileSync(file('calls.jsonl'), `${JSON.stringify({ pid: process.pid, args, home: process.env.BRANCHPOD_HOME, docker: process.env.DOCKER_HOST })}\n`)

// A test that failed must not leave it running.
setTimeout(() => process.exit(99), 60_000).unref()

const [command, path] = args.filter((arg) => !arg.startsWith('-'))

function readAnswers() {
  for (;;) {
    try {
      return JSON.parse(readFileSync(file('answers.json'), 'utf8'))
    } catch {
      // The test is writing it just now.
    }
  }
}
const answers = readAnswers()
const answer = answers[`${command} ${path}`] ?? answers[command]

if (answer) {
  if (answer.stderr) process.stderr.write(answer.stderr)
  const timer = setInterval(() => {
    if (answer.held && !existsSync(file('release'))) return
    clearInterval(timer)
    process.stdout.write(answer.document ? `${JSON.stringify(answer.document)}\n` : (answer.stdout ?? ''))
    process.exitCode = answer.code
  }, 10)
} else if (command === 'events') {
  let written = 0
  const timer = setInterval(() => {
    const all = existsSync(file('events.jsonl')) ? readFileSync(file('events.jsonl'), 'utf8') : ''
    const whole = all.slice(0, all.lastIndexOf('\n') + 1)
    if (whole.length > written) process.stdout.write(whole.slice(written))
    written = whole.length
    if (!existsSync(file('events.end'))) return
    clearInterval(timer)
    process.exitCode = Number(readFileSync(file('events.end'), 'utf8'))
  }, 20)
  process.stdout.on('error', () => process.exit(1))
} else {
  // As branchpod answers a command that it does not know.
  process.stderr.write(`error: unrecognized subcommand '${command}'\n`)
  process.exitCode = 2
}
