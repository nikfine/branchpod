# Plugins

A plugin is a program that `branchpod` runs when something has happened to a pod, for example to notify you or to log it. It
gets JSON on stdin. (Needs `branchpod` 0.5.0 or newer.)

It is named `bp-<name>`, is on `PATH`, and is enabled in the `branchpod.local.toml` of the main checkout:

```toml
[plugin.journal]
```

This runs `bp-journal`. Nothing on `PATH` is run without being named there, and a project cannot name it for you. See
[Configuration](config.md#pluginname) for the time limit. **Run `up` once after a change**, also for a pod that is up:
`down` and `gc` use the plugins that `up` recorded.

## Example

`bp-journal`, made executable with `chmod +x`:

```python
#!/usr/bin/env python3
"""Adds a line to ~/pods.log when a pod comes, goes or fails."""
import json
import pathlib
import sys

with open(pathlib.Path.home() / "pods.log", "a", encoding="utf-8") as log:
    for line in sys.stdin.buffer:
        event = json.loads(line)
        if event.get("event") in ("pod.up", "pod.failed", "pod.down", "gc.cleaned"):
            print(event["ts_ms"], event["event"], event["pod"]["worktree"], file=log, flush=True)
```

On Windows, put a `bp-journal.cmd` next to it:

```bat
@python "%~dp0bp-journal"
```

To try it without a pod:

```sh
echo '{"schema":1,"ts_ms":1750000004250,"event":"pod.up","pod":{"id":"x-1a2b3c4d","worktree":"/work/x"}}' | bp-journal
```

## What it is told

`up`, `down` and `gc` run the plugin once, at their end, if they changed something worth telling. Stdin has a document
**per line** and then ends. The documents are those of [`branchpod events --json`](commands.md#events), with the same
`schema`: ignore events and fields that you do not know.

| Command | Events |
|---|---|
| `up` | `service.started` for each service, then `pod.up`; for a pod that was up, only the services it had to start again. `pod.failed` if it could not finish a new pod. A service that ended meanwhile gives `service.exited`. |
| `down` | `service.exited` for each service that ran, then `pod.down`; or `pod.failed` if something is left. |
| `gc` | The same for every pod that it cleaned, with `gc.cleaned` instead of `pod.down`. On Linux and macOS also `service.exited` for an orphaned service that it stopped, unless the main process of that had ended before. |

Nothing is told, and nothing run, if there is nothing new: `up` for a pod that is up, an `up` that is refused, `down` without a
pod. There is no `snapshot` and no `heartbeat`.

**`up` that fails on a pod that is there is not told**, except for services that it had started by then: the pod is still
[`up`](commands.md#events) as far as the records go, so there is no `pod.failed`. Nor is an `up` that is refused. Whoever runs
`up` must watch its exit code.

**What happens in between is not told:** a service that crashes, a supervisor that is killed (`supervisor.exited`), an `up`
or `down` that is killed itself. For that, something has to run all the time:

```sh
branchpod events --json | bp-journal
```

This works for a plugin that handles each line as it comes. An editor or another program that runs anyway should read the
stream itself.

`ts_ms` tells the order. Two commands that end at about the same time run their plugins at the same time, and the pod may
have changed again by the time you read about it: ask `branchpod status --json`.

## How it is run

- **Once per command**, for all its events, and for `gc` for all pods. No arguments.
- **After the command is done.** Its result is printed and the pod is not locked: the plugin may run `branchpod status` or even
  `branchpod down` for it. It is not told what it does itself in this way; other plugins are. On Windows it
  cannot run `up` for a pod with services. **The time limit counts for that, too**, and `down` gives a service 10 seconds
  to stop: with the default limit it may be cut off in the middle. Raise the limit, and if it was, run `down` again.
- **Working directory:** the [state directory](commands.md#state). Do not leave files there.
- **Environment:** that of the command, with `BRANCHPOD_HOME` set to the state directory, and without `GIT_DIR` and its like,
  which a git hook sets. `BRANCHPOD_PLUGIN` has the names of the plugins that the command runs under: leave it as it is.
- **Stdout is discarded.** Write what is worth knowing to stderr: it goes to the [run log](commands.md#run-log), at most the last
  8 KiB, and its last lines are shown if the plugin fails. No secrets there.
- **Exit code:** `0` if all is well. You may exit without reading stdin.
- **Time limit:** 5 seconds unless the configuration says otherwise. `up`, `down` and `gc` wait for all plugins, which run at the
  same time: for as long as the slowest, at most the longest limit and 2 seconds. Not counted, and without a limit, are
  the lookup on `PATH`, which a network drive can hold up, and the start of the processes. On macOS and
  Linux, Ctrl+C, `SIGTERM` and `SIGHUP` have no effect until such a start returns. And if a service that `up` has started is over already, its supervisor is asked how it ended, for up to 3 seconds if that hangs.
- **No background work.** When the plugin exits, its time is up or the command is interrupted (Ctrl+C, `SIGTERM`, `SIGHUP`),
  the processes that it started are killed: on Windows all of them, on macOS and Linux its process group.
  [What survives](limitations.md#plugins).

## When it fails

A plugin that is missing, cannot be run, exits with another code than `0` or takes too long is a warning on stderr. The other
plugins, the result of the command, its `--json` document and its exit code are not affected, and the event is not told again.

```text
branchpod: warning: plugin journal failed (exit status: 1); stderr:
  PermissionError: [Errno 13] Permission denied: '/home/me/pods.log'
```

If an IDE hides that, look into the [run log](commands.md#run-log) of the command.

## Where it is looked for

In the directories of `PATH`, in their order: the first file `bp-<name>` that you may execute. On Windows that is a file with an
extension that `PATHEXT` has: `.com`, `.exe`, `.bat` or `.cmd`. Others, such as `.ps1` or `.py`, need a `.cmd` next to them.

Skipped are entries that are not absolute (`.`, or an empty one), which mean the current directory, and directories inside

- the worktree that the command is about, or its main checkout,
- the Git worktree around the current directory, or its main checkout,

such as the `node_modules/.bin` that `npm run` adds: a branch must not replace your plugin. If you keep your plugins in a
repository, or your home directory is one, a command that you run in there does not find them and warns. Run it from
elsewhere or, for `up` and `down`, from the worktree of the pod.

Only the directory counts: a link in another one to a file in a worktree is your choice, and is followed.
