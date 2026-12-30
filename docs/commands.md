# Commands

`up`, `usage`, `down`, `status`, `exec`, `logs`, `doctor` and `config` take a worktree path. Without one, the worktree around the current
directory is meant. `status`, `down` and `logs` refuse a directory inside a worktree that has a pod, with code `1`.
`ls`, `events` and `gc` take no path. `prune` requires an explicit directory or `--scan DIR`.
All commands accept `-v` and `--trace FILE` for [diagnostics](#tracing).

| Command | What it does | Exit codes |
|---|---|---|
| `branchpod up [PATH] [--replace-mark] [--json]` | Creates what the config describes. A pod that is there already is brought up again, see [Up again](#up-again). For `--replace-mark` see [A pod in another home](#a-pod-in-another-home). | `0` the pod is up, `6` admission limit reached, `1` other failure or refusal |
| `branchpod ls [--json]` | Lists [recorded pods](#ls) across all projects in this home. | `0` listed, even if empty or some states are unknown; `1` scan failed |
| `branchpod events --json` | Prints a line of JSON for [each change](#events) of the pods of all projects in this home, until it is interrupted. Only looks. | `0` nobody reads its output any more; `1` the home cannot be watched |
| `branchpod usage [PATH] [--json]` | Checks [headroom](#usage) for another pod. | `0` checked, even if full; `1` failed |
| `branchpod status [PATH] [--json]` | Shows what is recorded for the pod and whether it still runs, see [Status](#status). Only looks. | `0` healthy, or there is no pod; `4` degraded; `5` busy; `1` failed, for example without a path outside a git worktree |
| `branchpod down [PATH] [--json]` | Tears down everything recorded, in reverse order. | `0` nothing is left, or there is no pod (see below); `3` something is left: fix the cause and run it again; `1` could not run, or refused, see [A pod in another home](#a-pod-in-another-home) |
| `branchpod gc [--json]` | Tears down pods with missing worktrees, collects orphaned services (Linux and macOS) and releases orphaned port registrations across all projects. See [Garbage collection](#garbage-collection). | `0` done, including busy skips; `3` leftovers; `1` check, teardown start or registry sweep failed (takes precedence) |
| `branchpod exec [PATH] -- PROGRAM [ARG...]` | Runs a foreground program in an existing pod. See [Exec](#exec). | Child exit code; `1` if `branchpod` cannot run it |
| `branchpod logs [SERVICE [PATH]] [-f] [-n N]` | Prints the output of a service: the last 200 lines, `-n N` or `-n all`. `-f` follows it until the service is gone. The name may be left out, see [Logs without a name](#logs-without-a-name). | `0`; `1` no such pod, service or log, several services and no name, or failed |
| `branchpod prune PATH [--force] [--yes] [--json]` | Inspects one leftover directory. Only `--yes` removes it. | `0` inspected or removed; `1` refused or failed |
| `branchpod prune --scan DIR [--json]` | Lists candidates directly under DIR. Never removes anything. | `0` scanned; `1` failed |
| `branchpod doctor [PATH] [--json]` | Lists ignored paths in the main checkout not covered by file rules. See [Doctor](#doctor). | `0` checked, even with findings; `1` failed |
| `branchpod config [PATH] [--json]` | Prints the effective configuration. Does not render or check variables. Creates nothing. | `0`; `1` no configuration, or it is invalid |

A usage error exits with `2`. Exit codes are the same with and without `--json`, see [JSON](#json). `branchpod` itself
never asks for input or starts a pager. A program run by `exec` may do both. `up` and `down` can be repeated.

**`down` with code `0` is not proof that something was torn down.** It prints `clean` when it did, and
`no pod for ...` when it found none: the path is wrong, `BRANCHPOD_HOME` is another one, the worktree was moved, or
the pod is already gone.

**What `down` says about each resource** is `destroyed`, `left` (with the reason on stderr) or `nothing to undo`. The
last is a command without [`destroy`](config.md#command): nothing was run for it. If it did create something, that is
still there, although `down` prints `clean`. The same applies without a label query if `destroy` needs the output of a
failed `create` that printed nothing; a notice on stderr says so. A file or directory that went with its worktree
also counts as nothing to undo when a new worktree occupies the path: what is there now is left alone.

**`down` deletes edited files.** A copied or rendered file goes whatever its content is now.

`up` prints the pod and the path of its worktree first, then each resource as soon as it is done, and at the end
`up`, `up again` or `already up`.

When `up` fails before creating anything, there is nothing to clean up. When it fails midway, what was created
stays, and the message lists it. Either way the message ends with what to do next: mostly to run `up` once the cause is
fixed, or `down` and then `up` if something was left.

With [plugins](plugins.md), `up`, `down` and `gc` print their result first and end once the plugins have, for which there is
a time limit. A plugin that fails is a warning on stderr. It changes neither the result nor the exit code.

Only one `up`, `down` or `exec` runs at a time for a pod. A second one reports whom it waits for and waits
without a limit. `up` and `down` also report when the supervisor has not answered for 10 seconds, which it
may need to stop a service.

## Exec

```sh
branchpod exec -- curl 'http://localhost:{{port.web}}/health'
branchpod exec ../feature -- git status --short
```

An explicit `PATH` must point to the worktree root. Without it you can run `exec` from a subdirectory.
If a nested worktree lost its `.git` but still has a pod, `exec` refuses to use the enclosing pod instead.

The `--` is required. The program name and arguments must be UTF-8. Everything after `--` belongs to
the program, including `--help` and `--json`.
Quote arguments for your shell. `branchpod` substitutes variables in the program name and each argument
separately, without splitting the result or adding a shell. The variables are the same as for services:
`{{pod.id}}`, `{{worktree}}`, `{{main}}`, the current `{{branch}}`, recorded ports and command outputs.
The program runs at the worktree root with the caller's environment, not a service's `env`. The program
and readiness hook get a private lock marker but not `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR` or
`GIT_INDEX_FILE`: a Git hook may have set them for a different checkout. Template variables are not exported.
Avoid secrets in arguments: other processes may see them.

Run `up` first. `exec` never starts or repairs the pod. It refuses an unfinished pod, a different worktree
at the same path or a changed configuration. Changing [admission limits](config.md#admission-limits)
or [plugins](config.md#pluginname) alone does not block `exec`. It runs the optional [readiness hook](config.md#readiness)
once before the program, even without services. Failure or timeout stops there. It does not check whether
services are running or ready.

The program inherits stdin, stdout and stderr. `branchpod` writes only to stderr, has no `--json` here and
returns the program's exit code (`128` plus the signal number on Unix if signalled). Codes `1` and `2` can
also come from the program itself. The pod stays locked until the program exits, not until all its descendants
exit. On Ctrl+C, `branchpod` keeps waiting if the foreground program continues to run.
Do not call `up`, `down` or `exec` on the same pod from inside it: `branchpod` refuses the nested wait.
Clearing the environment can defeat this check and leave both processes waiting.

## Ls

Run `branchpod ls` from any directory, even outside Git. It lists recorded pods in the current
[branchpod home](#state) by id, one row per pod. A dash means no known ports or path.
The last line gives the total (`0 pods` for an empty list, `1 pod` for one) and nonzero counts
in this order: `healthy`, `degraded`, `busy`, `orphaned`, `unknown`.

```text
POD                 STATE      PORTS               WORKTREE
feature-x-1a2b3c4d  degraded   api=8003,web=5176   /work/feature-x
fix-01234567        busy       -                   /work/fix
2 pods: 1 degraded, 1 busy
```

`healthy`, `degraded` and `busy` mean the same as in [status](#status). A service that exited
still counts as degraded after a reboot. `ls` does not wait for busy pod locks, run configured
commands, read service logs, probe containers or check whether ports are listening. Use
`branchpod status PATH` for details about one pod.

`orphaned` means the recorded worktree root is missing under an accessible, unchanged parent,
not just that `.git` is gone. An inaccessible path or missing parent gives `unknown`, as does
an unreadable record. One such pod does not hide the rest. The list is a snapshot per pod, not
an atomic snapshot of all projects. Listing succeeds (exit `0`) even with `unknown` rows;
a failure to scan the home exits with `1`. A usage error exits with `2`.

`branchpod ls --json` returns `{"schema":1,"pods":[]}` for an empty home. For example:

```json
{
  "schema": 1,
  "pods": [
    {"id":"feature-x-1a2b3c4d","worktree":"/work/feature-x","state":"degraded","ports":{"api":8003,"web":5176}},
    {"id":"fix-01234567","worktree":null,"state":"unknown","ports":{},"error":{"code":"metadata"}}
  ]
}
```

`id` is the stable pod directory name. `worktree` is the recorded absolute path or `null` if
unknown. `ports` maps known live port names to numbers, empty while busy. Only `unknown` rows
have `error.code`: `metadata` (missing or invalid pod metadata), `lock` (cannot inspect the lock),
`record` (cannot read pod state or a port assignment) or `worktree` (cannot verify the root).

## Events

`branchpod events --json` tells what happens to the pods of all projects in the current [branchpod home](#state), for
as long as it runs. It starts nothing, holds no pod lock and is in nobody's way: `up`, `down` and `gc` do not know about
it. (What they pass to [plugins](plugins.md) does not depend on it.) `--json` is required, as there is no other output. Unlike other commands it prints a complete document **per line**:

```json
{"schema":1,"ts_ms":1750000000000,"event":"snapshot","pods":[]}
{"schema":1,"ts_ms":1750000004000,"event":"service.started","pod":{"id":"feature-x-1a2b3c4d","worktree":"/work/feature-x"},"service":{"name":"web","state":"running","process":{"pid":4242},"log":"/state/pods/feature-x-1a2b3c4d/logs/service-web.log"}}
{"schema":1,"ts_ms":1750000004250,"event":"pod.up","pod":{"id":"feature-x-1a2b3c4d","worktree":"/work/feature-x"}}
{"schema":1,"ts_ms":1750000009000,"event":"service.exited","pod":{"id":"feature-x-1a2b3c4d","worktree":"/work/feature-x"},"service":{"name":"web","state":"exited","process":{"pid":4242},"log":"/state/pods/feature-x-1a2b3c4d/logs/service-web.log","exit":{"code":1},"exited_at_ms":1750000008900}}
```

The first line is always a `snapshot` of all pods. What follows is told relative to it, so nothing is lost in between.
For more than it says, start `events` first and then ask `status` or `ls`.

| `event` | Meaning | Besides `schema`, `ts_ms`, `event` |
|---|---|---|
| `snapshot` | The pods there are, only as the first line. | `pods[]`: `pod`; `state`: `up`, `busy` (`up`, `down` or `gc` has not finished) or `failed` (nor will it); `supervisor`, if one was started; `services[]` |
| `pod.up` | `up` made the pod and finished. Not told when it is [brought up again](#up-again), or only by chance if nothing had been created for it. | `pod` |
| `pod.failed` | `up`, `down` or `gc` ended without finishing: it failed or was killed. The pod is still there. | `pod`, with `unfinished` |
| `pod.down` | The pod is gone, nothing is left of it. | `pod` |
| `gc.cleaned` | The same, but `gc` did it. There is no `pod.down` then. If there was nothing left to destroy, as nothing had been created for the pod or a `down` was killed at the very end, it is `pod.down` even so. | `pod` |
| `service.started` | `up` started a service, for the first time or again. | `pod`, `service` |
| `service.exited` | It does not run any more; `service.state` says how it ended. | `pod`, `service` |
| `supervisor.exited` | The supervisor was killed or crashed. Not told when `down` or `gc` ends it, but it is again after `pod.failed`. | `pod`, `supervisor`, `services[]`: those it ran, as they are now |
| `heartbeat` | Nothing has happened for 10 seconds. | |

`ts_ms` is when the line was written (milliseconds since 1970, UTC). `pod` is as in [other documents](#json).
`supervisor` has `state` and `process.pid`. A service has `name`, `state`, `process.pid`, the path of its `log` and, if
known, `exit` and `exited_at_ms` as in [`status`](#status).

| `state` | |
|---|---|
| `running` | Its process runs. Not that the service is ready. |
| `orphaned` | The service runs without its supervisor. |
| `exited` | The service ended by itself, or something else ended it. |
| `gone` | It does not run, and how it ended is not known: its supervisor is gone, too, or did not answer within 3 seconds, or it had begun to stop the service for a `down` that was interrupted, or `up` has replaced it already. That stays so, even if the supervisor answers `status` later. |
| `stopped` | The service ended while `down` or `gc` was taking the pod down. After `pod.failed` nobody is any more, and it is `exited` or `gone`. |
| `unknown` | It cannot be seen, and [access to its supervisor is denied](#access-denied). |

Each service that was started, or was running in the snapshot, gets exactly one `service.exited` before the pod is
gone. After `supervisor.exited`, it comes at once for a `gone` service, and for an `orphaned` one when that ends.
Whoever waits for a pod that is `busy` can stop at `pod.up`, `pod.failed`, `pod.down` or `gc.cleaned`.

**Whoever runs `up` must watch its exit code, too.** An `up` that is refused leaves nothing to see, so there is no event:
the configuration is wrong, a limit is reached (`6`), a file is missing in the main checkout and the like. Nor is
there a `pod.up` when a pod that is `up` is brought up again, or a `pod.failed` if that fails. The exit code tells in all
these cases.

**A program that is run for the events instead** of reading a stream is a [plugin](plugins.md). `up`, `down` and `gc` run
it with these very documents, without any `events` running. It is not told of what happens in between, such as a crash.

`events` looks several times a second. What came and went between two looks may not be told, or only its end. If a pod
was taken down and made anew meanwhile, both are told, unless nothing had been created for it.
Ports that `gc` releases without a pod give no event.
A supervisor that hangs is not noticed: ask `status`. When one of its services ends, the events of all pods come late:
by up to 3 seconds for each pod where that happens at the same time.

If the records of a pod cannot be read, or are missing although nobody took it down, a line on stderr says so. The pod
stays what it was, the end of its processes is still told, and its records are tried again every 2 seconds. A pod whose
records never could be read is not in the stream.

It ends with code `0` when nobody reads its output any more, at the latest with the next `heartbeat`. Ctrl+C or killing
it is just as fine. If the home itself cannot be read, or is not there any more, the last line has an
[`error`](#errors) and no `event`, and the code is `1`. Then, or if it was killed, start it again: the new `snapshot` tells where things are.
A reader that is too slow only delays its own `events`, which then tells less of what is over already.

## Usage

`branchpod usage` checks whether **one more** pod fits the [local limits](config.md#admission-limits)
of the selected worktree. It reserves nothing: `up` checks again. All projects in the same
[state directory](#state) count, including pods created before limits were set. Another user or
`BRANCHPOD_HOME` with separate state has a separate count. A pod counts once while starting or
while its ledger has any resource not recorded as destroyed, even just a file, command, failed
creation or leftover from `down`. This is not a health check. `down` or `gc` frees the slot when
nothing remains. No running pod is stopped and [up again](#up-again) needs no new slot.

Text shows totals, limits and whether another pod fits, with the reason if not. For individual pods
use [ls](#ls): a recorded pod with no remaining resources may still be listed without taking a slot.

`usage --json` returns `schema: 1` and `usage`:

```json
{
  "schema": 1,
  "usage": {
    "pods": { "feature-x-1a2b3c4d": "/work/feature-x" },
    "max_pods": 1,
    "available_memory": 3221225472,
    "min_free_memory": null,
    "can_up": false,
    "reason": "max_pods"
  }
}
```

`pods` maps pod ids to paths; its size is the count. Memory is in bytes. Unset limits and the
reason on success are `null`. When both limits prevent admission, `max_pods` takes precedence
over `min_free_memory`. A refused `up --json` exits with `6` and adds `admission` to its error
document: `limit` (the reason), `threshold`, `actual` (both counts or both bytes) and `pods` as above.
If memory is below the threshold and the pod scan fails, `up` still exits with `6`: `admission.pods`
is `null` and `admission.pods_error` explains why. Without a known refusal a failed count check
exits with `1`; it never grants a slot.

## Doctor

`doctor` uses the same configuration as `config` for PATH but always asks Git about the **main checkout**.
It needs a main checkout and a configuration, not a pod. It creates no resources. It checks which paths the rules
mention, not whether `up` would succeed.

Each [`[[file]]`](config.md#file) covers its `source` (by default `path`) and everything under it, even with
`optional = true`. A renamed copy does not cover its destination in the main checkout. To leave something
out deliberately, use `mode = "ignore"` with its `path`. There are no implicit exceptions, even for
`branchpod.local.toml`.

Paths are sorted, relative to the main checkout, with `/` between components. A trailing `/` stands for an
ignored directory. If `cache/` is ignored but a rule covers `cache/a`, the report lists uncovered siblings
such as `cache/b/` instead of `cache/`. Matching respects the file system's case sensitivity and the report
keeps the original spelling. Directory links are not expanded. Text shows one path per line,
escaping control characters. Use `--json` for the exact names:

```json
{"schema":1,"uncovered":["cache/b/","local.env"]}
```

An empty array means nothing is uncovered. Names that cannot be decoded as UTF-8 cause an error rather
than being replaced with an approximation. Git can skip unreadable directories and still exit successfully,
so any diagnostic on `git status`'s stderr fails the scan. When expanding an ignored directory, `doctor`
checks the path for links and the directory's identity before and after reading it. A detected replacement
fails the scan without a partial report. This is not an atomic snapshot: a change reversed between checks
can go unnoticed.

## Garbage collection

`branchpod gc` scans **all projects in this branchpod home**, not just the current repository. It runs the
recorded teardown, including `destroy` commands, which may delete data. It skips busy pods without waiting;
run it again later for those. An error on one pod does not prevent work on the rest.

Only a missing root qualifies for teardown. A directory without `.git`, a file, even a dangling link at the path: all are
left alone. A missing, inaccessible or redirected parent is an error. Check that your volumes are mounted
first: a mount replaced by an accessible directory at the same path cannot be distinguished from deletion.
A moved worktree also looks gone. `gc` runs commands in the branchpod home, never in a recreated root. File
resources count as gone. Recorded command arguments are unchanged: make sure your `destroy` is safe even
if the old path is reused. If git still has the mark of a pod in [another home](#a-pod-in-another-home) for the
missing worktree, the pod of this one is `failed` with `other_home`, and nothing of it is removed.

On Linux and macOS, `gc` also checks services in existing worktrees. It stops only recorded services
whose supervisor has exited. A missing socket does not count. A plain process group needs a matching
leader (boot, pid, start time and group); a Linux scope needs its recorded systemd invocation, even
if the leader has exited. If ownership is uncertain, `gc` leaves the service for inspection and retry.
It does not run commands, release ports or remove files from these pods. Collected services remain
`pending` in `status` until `up` starts them again. Windows uses Job Objects and skips this pass.

After teardown, `gc` also releases port registrations whose entire pod directory is gone from the
branchpod home. Even an empty directory keeps its registrations. If registrations exist but the parent
`pods` directory is missing, `gc` leaves them alone and reports an error. This sweep does not stop
listeners or decide ownership by testing whether a port is in use.

For commands with a saved [label query](config.md#command-label-queries), `gc` can also find ids not
recorded by `up`. It checks the full answer before deleting anything for that command. A query or deletion
failure leaves the command `left` (exit 3 for leftovers). Fix the provider or access problem and repeat
`branchpod gc`: it queries again and keeps unfinished ids even if the new answer omits them. Editing the
config will not change a saved query. There is one JSON resource result per command, not per id.

If the error says `create completion unknown`, check the attempt with the provider. `create` may
still be running even though `up` is gone. Follow [Interrupted creation](config.md#interrupted-creation)
to confirm that no more resources can appear before retrying. Query arguments and output are not
included in the error.

`down` never queries, even when given a missing path. If `create` may have run without a reliable id or collection
was interrupted, it retains the plan and reports `left`. If the worktree is already missing, run
`branchpod gc`. While it exists, inspect the labelled resources with the provider; there is no forced
completion at that path. Do not delete a worktree to trigger cleanup.

## Prune

Run from the owning repository so `branchpod` can check its worktree list. Git has no global list:
if `.git` is gone, a registration in an unrelated repository cannot be detected. Stop other writers first.

```text
branchpod prune --scan worktrees
branchpod prune worktrees/old
branchpod prune worktrees/old --yes
```

A candidate has either a `.git` file pointing to a missing worktree entry in a verified repository,
or only directories and at least one symlink or junction. **Check the path:** unrelated collections of
links qualify too. Links are removed as links, not their targets. For links alone directories are only
removed while empty. With a dead gitfile **all contents go, including edits**.

`--force` allows an ordinary directory without evidence, including all its files. It still needs `--yes`
and cannot override repository, pod or protected path checks. Use `down` for a pod. Unreadable Git
registrations, a `..` after a directory name in a gitfile, and Unix mount boundaries block removal.
On Linux the kernel must report mount IDs through `statx`. If removal fails
after the move, inspect the reported trash directory for what remains. Git registrations are not cleaned up.

With `--json`, success has `schema`, `outcome` (`scan`, `dry_run` or `removed`) and `candidates`, an array
of objects with `path` and `reason` (`links_only`, `dead_gitfile` with `gitdir`, or `forced`). A single
path gives one entry. A scan skips unproven, protected or unreadable candidates and cannot be combined
with a path, `--yes` or `--force`.

## Logs without a name

`branchpod logs` prints the only service of the pod around the current directory. If the pod has several, it fails
and lists them. A single argument is always the name of a service, never a path: for another worktree, give both.

While `up` runs, more services may follow the first one. `logs -f` without a name then waits until `up` has ended,
or until a second service makes it an error; `logs -f SERVICE` follows as soon as that service is there. Without
`-f` nothing is waited for: the only service so far is printed, and a line on stderr says that `up` is running.

## Before services start

If there are services to start, `up` runs the optional [readiness hook](config.md#readiness) once after all
commands, before starting the first service. It does not wait for the services themselves to become ready.
A hook that cannot start, exits unsuccessfully or times out stops `up`. Fix the cause. On the first `up`,
if resources were recorded (`incomplete`), run `down` before retrying; otherwise retry `up` (`failed`).

## Up again

After a reboot, or when a service has died, `up` starts what does not run any more. It destroys nothing, creates
nothing anew and does not touch services that run. It prints `up again`, or `already up` if no service had to be
started.

- After the commands, the readiness hook runs only if at least one service needs starting. If the hook
  fails, services are left alone; retry `up` after fixing the cause (`failed`).
- The [`start`](config.md#command) of each command is run every time. A command that has a `destroy` but no `start` is
  `left as it is`.
- Ports stay as they are and are not checked. Files stay as they are, and deleted ones are not brought back.

It refuses with `the config has changed since pod ... was created` if that is so (other than in comments, admission limits or plugins): the new
config takes effect after `down` and `up`, and `down` deletes edited copies and whatever the commands created.

It refuses, with `already has resources recorded` and the reason, if an earlier `up` or `down` did not finish, if
version 0.1.0 created the pod, or if this is not the worktree the pod was created for but a new one at the same path.
Then run `down` first.

It also refuses, with `cannot be used as it is`, if the pod has services and their supervisor runs but does not answer.
The message says what to do: if the supervisor hangs, end its process (on macOS and Linux with `kill -9`, as
a mere `kill` may not reach it) and run `up` again, which starts another one. Files are not touched by that.

## A pod in another home

The pods of a worktree have the same id in every [state directory](#state), and so the same names of containers. If the
worktree has a pod in another one, `up` refuses (`other_home`) and creates nothing: a `down` here would remove the
containers of that pod. This happens if an editor or a hook does not have the `BRANCHPOD_HOME` or `XDG_DATA_HOME` of your
shell. The message names the other state directory. Either

- use the pod that is there: set `BRANCHPOD_HOME` to that directory and run `up` again, or
- take it down first, with `BRANCHPOD_HOME` set to that directory. Then `up` with any other one goes through.

**If the hint says that the other pod was, or may have been, made over the pod of the current state directory, save the data
of your containers before you take the other one down.** The `up` that made the other pod passed over the mark of this one,
as an older version had written it or its state directory was out of reach. Both pods have the same names on record, so the
`down` of the other one may remove the containers of this one.

If that directory is there and does not have the pod any more, `up` goes through, with a warning. Everything else `cannot be
told`, and `up` refuses, too: the directory was deleted or moved, its drive is not mounted, access is denied, the record of
the pod is damaged, or `up` runs in a container, in WSL or on another system than the one that made the pod.

**`up --replace-mark`** goes on in these cases, and only in these: a pod that is found is refused all the same. Use it only
if the other pod is gone for good. **Its containers may still be there, and a later `down` then removes them, with their
data**, as they have the names that the new pod uses. If `up` fails because a name is taken, they are there: look at them
first. The warning is kept with the pod, and comes before each advice to run `down`. An `up` stops at the first name that is
taken, so the `down` after it may leave other containers of that pod. The next `up` in any state directory therefore warns
again, until one gets the pod up.

`down` and `gc` refuse (`other_home`, exit code `1`) as well, before they remove anything, if the pod of the current state
directory was made for an earlier worktree at the path and the one that is there now has, or may have, its pod in another
one. The same goes for a pod whose mark was replaced by that of the other one. Leave the pod of the current state directory
alone. It does no harm to the other one, but it is still there: its ports stay taken, it counts for `max_pods`, and its
services, if they still run, go on, even from a worktree that is gone. To get rid of it

1. take the other pod down with its own state directory, once you do not need it any more (see above if the hint says that it
   may remove containers of this one), and
2. run `down` again with the current one, or `gc` if the worktree is gone. The containers are gone by then, so it removes
   none.

If the other state directory is gone for good, there is nothing to take down in step 1. Say so instead: with
`branchpod up --replace-mark`, which then asks for `down`, or, if the worktree is gone, with `git worktree prune` in the
repository. If the other pod is found after all, `down` still refuses.

With a single state directory nothing is refused. If all of it is gone and the worktree is still there, `up` goes through
with the same warning: its drive may not be mounted.

Version 0.4.0 and earlier did not record where the pod is, and a damaged `.branchpod-home` does not tell it either. `up`
then goes through with a warning that the worktree `had the mark of another pod`, and `down` does not refuse. Look for
that pod in your other state directories first. The next `up` of such a pod, in its own state directory, records it.

## Access denied

`access to the supervisor ... was denied` means that `branchpod` was not let through to the supervisor of the pod: it runs
in a sandbox, as that of a coding agent, or as another user than the one who ran `up`. That says nothing about the pod,
which may be healthy. Run the same command outside of the sandbox, or as that user. Do not take the pod down for it.

Until then `up` refuses (exit code `1`), `down` fails with `1` before it destroys anything, and `status` says `degraded`,
with the supervisor `unresponsive`: what else it shows may be incomplete. Only where `up` says so is `down` needed, also
run outside of the sandbox: if the first `up` was denied access midway (`incomplete`), an earlier command did not finish,
or the config has changed (`down_first`). A pod without services has no supervisor, and is not affected.

## Status

`status` ends with one of these, and with a hint at what to do unless it is `healthy`:

| | Exit code | Meaning |
|---|---|---|
| `healthy` | `0` | Everything is as `up` left it. Not that a service is ready: that is not checked. |
| `degraded` | `4` | A process does not run as it should, something failed, or `up` or `down` did not finish. The hint says what to do: `up`, or `down` and then `up`; before that, the process to end if the supervisor hangs. Or to run `status` elsewhere, see [Access denied](#access-denied). |
| `busy` | `5` | `up`, `down`, `exec` or `gc` is at work. Wait: do not take the pod down. |

For a service that does not run, the last 10 lines of its log are shown (at most 4 KB), whatever they are: a service
may have printed secrets, and nothing is masked. The supervisor gets 3 seconds to answer.

`--json` prints one document, see also [JSON](#json):

| Field | |
|---|---|
| `schema` | `1` |
| `path` | The path that was looked up. |
| `pod` | `id`, `worktree`, `main_checkout` (if there is one); `null` when there is no pod. `unfinished` is `up` or `down` when that command has not finished: it failed, was interrupted, or is at work; `other` if a later version wrote something else. |
| `resources[]` | `kind`, `name`, `status`, `data`, `error`, see [Resources](#resources). Destroyed ones may be there, too. |
| `resources[].runtime` | Only of the supervisor and the services. `state`, see below; `exit` (`{"code": 1}` or `{"signal": 9}`) and `exited_at_ms` (since 1970, UTC) of a service that exited; `error`; `log` of a service that does not run. |
| `resources[].runtime.log` | `path`; `tail`, its last lines; `truncated`, there are more; `lossy`, some bytes were not UTF-8 and were replaced; `error`. |
| `health` | `state` as above, `problems[]` (what is not as it should be; may be empty when `pod.unfinished` is all), `hint`. `null` when there is no pod. |

| `runtime.state` | |
|---|---|
| `running` | Its process runs. |
| `unresponsive` | The supervisor runs but does not answer, or [access to it was denied](#access-denied): then it is not known whether it runs. `error` tells. |
| `exited` | The service exited. An older supervisor does not tell `exit`. |
| `orphaned` | The service runs without its supervisor. |
| `gone` | It does not run, and how it ended is not known. |
| `not_started` | No process was started, or that was not recorded. |
| `unknown` | The record cannot be read. Or a service cannot be seen while access to the supervisor is denied: it may run. |

## JSON

With `--json`, `up`, `ls`, `usage`, `down`, `gc`, `status`, `prune`, `doctor` and `config` print one document on stdout, at the end. Everything else is on
stderr: errors and notices as without `--json`, and for `up`, `down` and `gc` also the text that is on stdout otherwise.
[`events`](#events) prints a document per line instead, as things happen.
`logs` and `exec` have no `--json`: stdout belongs to the service or program. Nor is there a document for a usage error (exit code
`2`), or if `branchpod` is killed: then ask `status`.

`schema` is `1`. It changes when a field is removed or means something else. New fields, and new values of `code`,
`outcome`, `state`, `event` and the like, can come without that: ignore what you do not know, and take an unknown `code` for
`failed`. A pod is identified by `pod.id`, which depends only on the path of its worktree, and a resource by `kind` and
`name` within its pod.

`up`:

```json
{
  "schema": 1,
  "outcome": "created",
  "pod": { "id": "feature-x-1a2b3c4d", "worktree": "/work/feature-x", "main_checkout": "/work/main" },
  "resources": [
    { "kind": "port", "name": "web", "status": "live", "data": { "port": 8003 } },
    { "kind": "command", "name": "app", "status": "live", "data": { "stdout": "0123456789ab" } }
  ],
  "warnings": []
}
```

`outcome` is `created`, `restarted` (services had to be started again) or `already_up`.

`down`:

```json
{
  "schema": 1,
  "outcome": "left",
  "path": "/work/feature-x",
  "pod": { "id": "feature-x-1a2b3c4d", "worktree": "/work/feature-x", "main_checkout": "/work/main" },
  "resources": [
    { "kind": "service", "name": "vite", "outcome": "destroyed" },
    { "kind": "command", "name": "version", "outcome": "nothing_to_undo" },
    { "kind": "file", "name": "vendor", "outcome": "left", "error": "in use by editor (pid 4242); ..." }
  ],
  "hint": "fix the cause and run it again: branchpod down '/work/feature-x'"
}
```

| `outcome` | Exit code | |
|---|---|---|
| `clean` | `0` | Nothing is left. |
| `no_pod` | `0` | There was none for `path`: `pod` is `null`, `resources` is empty. Is the path right? |
| `left` | `3` | Something is left; `hint` says what to run. If `state_error` is there, the pod's own records could not be removed, and there may be no resource that is `left`. |

A resource may have a `notice`, although it is not left: its `create` had failed. Either that printed nothing, so nothing
is known that could be undone (`nothing_to_undo`), or `destroy` was run with what it had printed (`destroyed`), which
need not have been the id of what it made. Whoever wrote the command may want to look. The notice is given once, by the
`down` that is done with the resource.

Without a label query, a command whose [`destroy`](config.md#command) needs the output of `create` stays
`left` if that output is not known or cannot be used: `up` was killed while `create` ran, or it printed several lines, say. `up`
stays refused, too. The `error` of the resource says so: remove by hand what exists, and use a worktree at another path.

`gc` returns `{"schema":1,"pods":[]}` when there is nothing to collect. Otherwise `pods` lists results by
pod id, omitting occupied paths and candidates that disappeared or changed before locking:

- `clean` or `left`: `outcome`, `pod`, `resources` and any `hint` and `state_error` as for `down`.
- `busy`: `outcome` and `pod` (or just `id` without metadata). Nothing was done.
- `failed`: `outcome`, `id` (directory name) and `error` as below. The pod could not be checked or teardown
  could not start. Even with exit code `1`, read the whole list. Only a failure of the scan itself gives a
  top-level `error` instead.

The optional `service_gc` array reports work on existing pods separately. Each result has `id` (pod
id) and `outcome`: `destroyed` with `name` (the service was stopped or already gone), `left` with
`error` (exit code `3`, with `name` if specific to a service), `busy` (skipped), or `failed` with
`error` (exit code `1`). If a ledger write fails, `failed` names the service in `name`; earlier results
are retained and the rest of that pod is skipped. A running supervisor produces no entry.

The separate registry sweep adds `port_gc` only when it has results. Each item has `id` (pod id) and
`outcome`: `released` with `ports` (an array of port numbers), `busy` (skipped), or `failed` with
`error` (exit code `1`). A registry-wide failure has no `id`. For example:

```json
{"schema":1,"pods":[],"port_gc":[{"id":"demo-1234abcd","outcome":"released","ports":[8001,8002]}]}
```

### Errors

Except for failures listed in `pods`, `service_gc` or `port_gc` by `gc`, a command that could not do its work (exit code `1` or `6`) has an `error`, and no `outcome`:

```json
{
  "schema": 1,
  "error": { "code": "not_a_worktree", "message": "/work/nothing is not a directory" }
}
```

`down` and `gc` add `error.hint` in two cases: for `other_home`, and if they could not look at the mark of the worktree and
so removed nothing.

`up` adds `pod`, `resources` and `error.hint` once it knows the worktree. These are the resources that are recorded
now: they exist, or may exist partially. `null` means that the records cannot be read.

```json
{
  "schema": 1,
  "pod": { "id": "feature-x-1a2b3c4d", "worktree": "/work/feature-x", "main_checkout": "/work/main" },
  "resources": [
    { "kind": "port", "name": "web", "status": "live", "data": { "port": 8003 } },
    { "kind": "command", "name": "app", "status": "failed", "data": {}, "error": "docker exited with ..." }
  ],
  "error": {
    "code": "incomplete",
    "message": "command \"app\": docker exited with ...",
    "hint": "fix the cause and take the pod down: branchpod down '/work/feature-x'\nand then run it again: branchpod up '/work/feature-x'"
  }
}
```

`hint` is for reading: what to do, one step per line, with the command at the end if there is one to run. `code` says
what to do next:

| `code` | What to do |
|---|---|
| `not_a_worktree` | Pass another path: this one is not in a git worktree, not the root of one where that is needed, holds a variable that was not expanded, or is the main checkout, where `up` has no use for file rules. |
| `no_config` | Nothing: the project does not use `branchpod`. |
| `config_invalid` | Correct the configuration. The message names the file. |
| `limit_reached` | No new pod was created. Free capacity or take an unused pod down after checking what would be deleted. See [Usage](#usage). |
| `down_first` | `up` refused, and created and destroyed nothing. Run `down`, then `up`. `down` deletes edited copies: look at them first. If the supervisor of the pod hangs, `down` waits for it. |
| `other_home` | `up`, `down` or `gc` refused, and created and destroyed nothing: the worktree has a pod in another state directory, or may have one. Use that directory, which the message names. Do not run `down` with the current one. See [A pod in another home](#a-pod-in-another-home). |
| `incomplete` | `up` stopped midway. Fix the cause, then run `down`, then `up`. If `down` says that it cannot finish the pod, see [`left`](#json). |
| `failed` | Anything else: read the message. Nothing has to be taken down first. If the supervisor of the pod hangs, `hint` names the process to end before `up` is run again. If [access to it was denied](#access-denied), run the same command outside of the sandbox. |

A busy pod is no error: `up`, `down` and `exec` wait, and `status` says `busy`.

### Resources

`status` of a resource is what is recorded: `pending` (begun, and not known to have been finished), `live`, `failed` or
`destroyed`. `data` has what a caller can use of the record. It can be empty, as for a command that failed, and is missing if there
is no record or it cannot be read:

| `kind` | `data` |
|---|---|
| `port` | `port` |
| `file` | `path`; `type`: `file`, `dir` or `link` |
| `command` | `stdout`, what `create` printed, or `file`, where that is with `output = "file"` |
| `service` | `log`, the path of its log; `process.pid` |
| `supervisor` | `process.pid` |

`stdout` is shown as it is, also if it is a secret. Use [`output = "file"`](config.md#command) for those.

## State

What was created, command output and service logs are kept outside the worktree, in the *state directory*:
`$BRANCHPOD_HOME` if it is set, otherwise

| System | State directory |
|---|---|
| Windows | `%LOCALAPPDATA%\branchpod\data` |
| macOS | `~/Library/Application Support/branchpod` |
| Linux | `$XDG_DATA_HOME/branchpod`, by default `~/.local/share/branchpod` |

Besides, `up` writes two small files into the git directory of the worktree (`.git/worktrees/<name>`): `.branchpod`, to
tell the worktree from a later one at the same path, and `.branchpod-home`, with the path of the state directory. `down`
removes them, but leaves `.branchpod` if the next `up` has to warn of
[a pod in another state directory](#a-pod-in-another-home). It then goes with the next pod or with the worktree.

Every command must see the same state directory. `up` [refuses](#a-pod-in-another-home) a worktree with a pod in another
one; the other commands say that there is no pod, or refuse to touch an old one. Arguments of commands and services are recorded there as they were run, so do
not pass secrets in them.

When `down` removes a pod, it keeps the ledger, the record of what was created and removed, as
`history/<pod id>-<time>.jsonl`, where `<time>` is in milliseconds since 1970. `up` at the same path starts a new one.
Each line has its time in `ts_ms`: from the `intent` of a resource to its `created` (or `failed`) is how long it took.
Only `events` looks into the history, to tell `gc` from `down`, and nothing cleans it up: delete what you do not need. A ledger may hold arguments of
commands and services, command output (not that of `output = "file"`), error messages with what a command printed to
stderr, paths, and, if version 0.2 wrote it, hashes of copied files, which give short secrets away: look through it
before you pass it on.

Version 0.2 kept edited files in `saved/<pod id>/<time>/`, and may have left a partial copy next to them. Nothing uses or
removes them any more: delete the whole `saved` directory once you do not need it, and mind that it may hold secrets.

## Run log

If a hook failed without showing its output, look in `runs/` in the [state directory](#state).
Text `branchpod status` points to the log if the last `up` or `down` to report a result under the
pod lock failed. A waiter does not replace that result. Failures before taking the lock (including
configuration errors), interruptions and a `down` that found no pod have no such update. Look for
recent files in `runs/` directly in those cases. The hint is not part of `--json`.

Each user command after argument parsing writes a separate `<run_id>.jsonl`, even `status` and
`doctor`. It records the CLI arguments, start time, resolved pod when known, ledger operations
(kind, name, operation and time), error code when available, exit code and elapsed milliseconds.
For errors collected by `gc`, `pod` names the affected pod or is `null` for the registry as a whole.
The same `run_id` is on new ledger entries, including those later moved to `history/`. No exit
record can mean a running command, an interruption or a write failure. An incomplete last line
can be ignored. Help, usage errors and the internal supervisor are not logged here.

A span has a `begin` record and, once finished, an `end` with `elapsed_us` (microseconds).
These cover steps, lock acquisition and child processes. For a service or detached supervisor
this measures launch, not its lifetime. Child records include the argument array and captured
stderr, even on success. For ordinary commands and Git this is the whole stream; for readiness
and label recovery it is at most the last 8 KiB and may be absent if the pipe stays open.
`exec` keeps its inherited terminal streams. Service output stays in the service log.

**Review before sharing.** Paths, resource names, stderr and rendered arguments can contain
passwords and tokens. This includes arguments after `exec --`, script text and values from
other commands used in arguments. The log does not copy child stdout, environment blocks,
ledger payloads or raw application errors. An argument or stderr can still repeat a secret.
Files are created with mode 0600 in a 0700 directory on Unix,
with access for the current user and SYSTEM on Windows. Use a private state directory on a filesystem
that enforces these permissions. Logging is best effort; a linked home or `runs/`, unsafe Unix
permissions or a write failure can leave no log. Diagnostics never replace a command's result.

Cleanup runs at most once a minute when commands start. Successful runs keep up to 16 MiB for up
to seven days. Nonzero exits and interrupted runs have a separate 16 MiB budget and stay for seven
days even over budget, at most thirty days before the next cleanup. Active writers are skipped.
These limits do not apply to service logs or ledger history.

## Tracing

```sh
branchpod -v up --json
branchpod down --trace teardown.json
```

`-v` (`--verbose`) shows the steps and their timings on stderr, not stdout. For a hook, set
`BP_LOG` to `error`, `warn`, `info`, `debug`, `trace` or `off` (default). `-v` selects `debug`
even with `BP_LOG` set. These settings affect only extra diagnostics, not the run log, the
usual progress and errors or the `--json` document. With `exec`, put options before `--`.

`--trace FILE` writes the invocation's timeline in Chrome Trace Event format. Open the file
in Perfetto after the command exits. Choose a **new file** in an existing, trusted directory.
An existing file (even a link) is refused; a write failure is reported on stderr and does
not change the command's result. The file is private like the run log but not rotated by
`branchpod`. The timeline and extra stderr diagnostics omit child argv and captured stderr;
review them for sensitive names before sharing. All these options work in release builds.

A newly launched supervisor gets the level in its environment and writes its diagnostics to
`pods/<id>/logs/supervisor.log` in the state directory, separate from service output. On Unix,
if an older supervisor left a readable but non-private log, restart warns and discards supervisor
diagnostics rather than appending to it or changing its permissions. A later
invocation does not change a running supervisor's level or add its work to the caller's timeline.
