# Commands

The path is the root of a worktree. Without one, the worktree around the current directory is meant. `status`, `down`
and `logs` refuse a directory inside a worktree that has a pod, with code `1`.

| Command | What it does | Exit codes |
|---|---|---|
| `branchpod up [PATH]` | Creates what the config describes. A pod that is there already is brought up again, see [Up again](#up-again). | `0` the pod is up, `1` failed or refused |
| `branchpod status [PATH] [--json]` | Shows what is recorded for the pod and whether it still runs, see [Status](#status). Only looks. | `0` healthy, or there is no pod; `4` degraded; `5` busy; `1` failed, for example without a path outside a git worktree |
| `branchpod down [PATH]` | Tears down everything recorded, in reverse order. | `0` nothing is left, or there is no pod (see below); `3` something is left: fix the cause and run it again; `1` could not run |
| `branchpod logs [SERVICE [PATH]] [-f] [-n N]` | Prints the output of a service: the last 200 lines, `-n N` or `-n all`. `-f` follows it until the service is gone. The name may be left out, see [Logs without a name](#logs-without-a-name). | `0`; `1` no such pod, service or log, several services and no name, or failed |
| `branchpod config [PATH] [--json]` | Prints the effective configuration. Does not render or check variables. Creates nothing. | `0`; `1` no configuration, or it is invalid |

A usage error exits with `2`.

**`down` with code `0` is not proof that something was torn down.** It prints `clean` when it did, and
`no pod for ...` when it found none: the path is wrong, `BRANCHPOD_HOME` is another one, the worktree was moved, or
the pod is already gone.

**What `down` says about each resource** is `destroyed`, `left` (with the reason on stderr) or `nothing to undo`. The
last is a command without [`destroy`](config.md#command): nothing was run for it. If it did create something, that is
still there, although `down` prints `clean`. It is also a file or directory that went with its worktree when there is a
new worktree at the same path: what is there now is left alone.

**`down` deletes edited files.** A copied or rendered file goes whatever its content is now.

`up` prints the pod and the path of its worktree first, then each resource as soon as it is done, and at the end
`up`, `up again` or `already up`.

When `up` fails before creating anything, there is nothing to clean up. When it fails midway, what was created
stays, and the message lists it. Either way the message ends with what to run once the cause is fixed: `up`, or `down`
and then `up` if something was left.

One `up` or `down` runs at a time for a pod. A second one says whom it waits for, and waits without a limit.

## Logs without a name

`branchpod logs` prints the only service of the pod around the current directory. If the pod has several, it fails
and lists them. A single argument is always the name of a service, never a path: for another worktree, give both.

While `up` runs, more services may follow the first one. `logs -f` without a name then waits until `up` has ended,
or until a second service makes it an error; `logs -f SERVICE` follows as soon as that service is there. Without
`-f` nothing is waited for: the only service so far is printed, and a line on stderr says that `up` is running.

## Up again

After a reboot, or when a service has died, `up` starts what does not run any more. It destroys nothing, creates
nothing anew and does not touch services that run. It prints `up again`, or `already up` if no service had to be
started.

- Services are started again.
- The [`start`](config.md#command) of each command is run every time. A command that has a `destroy` but no `start` is
  `left as it is`.
- Ports stay as they are and are not checked. Files stay as they are, and deleted ones are not brought back.

It refuses, with `already has resources recorded` and the reason, if the config has changed since (other than in
comments), if an earlier `up` or `down` did not finish, if version 0.1.0 created the pod, or if this is not the
worktree the pod was created for but a new one at the same path. Then run `down` first.

It also refuses, with `cannot be used as it is`, if the pod has services and their supervisor runs but does not answer.
The message says what to do.

## Status

`status` ends with one of these, and with a hint at what to do unless it is `healthy`:

| | Exit code | Meaning |
|---|---|---|
| `healthy` | `0` | Everything is as `up` left it. Not that a service is ready: that is not checked. |
| `degraded` | `4` | A process does not run as it should, something failed, or `up` or `down` did not finish. The hint says what to do: `up`, or `down` and then `up`. |
| `busy` | `5` | `up` or `down` is at work. Wait: do not take the pod down. |

For a service that does not run, the last 10 lines of its log are shown (at most 4 KB), whatever they are: a service
may have printed secrets, and nothing is masked. The supervisor gets 3 seconds to answer.

`--json` prints one document:

| Field | |
|---|---|
| `schema` | `1` |
| `pod` | Id and paths; `null` when there is no pod. `unfinished` is `up` or `down` when that command has not finished: it failed, was interrupted, or is at work. |
| `resources[]` | `kind`, `name`, and from the record `status`, `data`, `error`. |
| `resources[].runtime` | Only of the supervisor and the services. `state`, see below; `exit` (`{"code": 1}` or `{"signal": 9}`) and `exited_at_ms` (since 1970, UTC) of a service that exited; `error`; `log` of a service that does not run. |
| `resources[].runtime.log` | `path`; `tail`, its last lines; `truncated`, there are more; `lossy`, some bytes were not UTF-8 and were replaced; `error`. |
| `health` | `state` as above, `problems[]` (what is not as it should be; may be empty when `pod.unfinished` is all), `hint`. `null` when there is no pod. |

| `runtime.state` | |
|---|---|
| `running` | Its process runs. |
| `unresponsive` | The supervisor runs but does not answer. |
| `exited` | The service exited. An older supervisor does not tell `exit`. |
| `orphaned` | The service runs without its supervisor. |
| `gone` | It does not run, and how it ended is not known. |
| `not_started` | No process was started, or that was not recorded. |
| `unknown` | The record cannot be read. |

## State

What was created, command output and service logs are kept outside the worktree, in the *state directory*:
`$BRANCHPOD_HOME` if it is set, otherwise

| System | State directory |
|---|---|
| Windows | `%LOCALAPPDATA%\branchpod\data` |
| macOS | `~/Library/Application Support/branchpod` |
| Linux | `$XDG_DATA_HOME/branchpod`, by default `~/.local/share/branchpod` |

Besides, `up` writes one small file, `.branchpod`, into the git directory of the worktree (`.git/worktrees/<name>`), to
tell the worktree from a later one at the same path. `down` removes it.

Every command must see the same state directory. Arguments of commands and services are recorded there as they were run, so do
not pass secrets in them.

When `down` removes a pod, it keeps the ledger, the record of what was created and removed, as
`history/<pod id>-<time>.jsonl`, where `<time>` is in milliseconds since 1970. `up` at the same path starts a new one.
Each line has its time in `ts_ms`: from the `intent` of a resource to its `created` (or `failed`) is how long it took.
No command reads the history, and nothing cleans it up: delete what you do not need. A ledger may hold arguments of
commands and services, command output (not that of `output = "file"`), error messages with what a command printed to
stderr, paths, and, if version 0.2 wrote it, hashes of copied files, which give short secrets away: look through it
before you pass it on.

Version 0.2 kept edited files in `saved/<pod id>/<time>/`, and may have left a partial copy next to them. Nothing uses or
removes them any more: delete the whole `saved` directory once you do not need it, and mind that it may hold secrets.
