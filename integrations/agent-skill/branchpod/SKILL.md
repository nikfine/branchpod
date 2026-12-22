---
name: branchpod
description: Use the environment that `branchpod` gives a git worktree - its ports, copied files, containers and dev servers. Use when the project has a branchpod.toml or branchpod.local.toml and you need a port or URL, a dev server or its logs, when a service has died, when that config has changed, or before you create, move or remove a git worktree.
compatibility: Needs a shell and branchpod 0.3.0 or newer on PATH.
---

# branchpod

`branchpod up` creates what the config describes for one worktree: ports, files copied from the main checkout,
commands (often containers) and services (dev servers). All of it together is the *pod* of the worktree.
`branchpod down` removes it.

- **Time:** `up` and `down` can take minutes. Give them a long timeout or run them in the background, and never kill
  them: that can leave a pod which `down` cannot finish.
- **Sandbox:** run `up` and `down` outside of yours, as services live on. If `status` or an `error` says that access
  is denied, suspect the sandbox, not the pod: repeat it outside or ask the user, and do not run `down`. Do not set
  `BRANCHPOD_HOME`: the pod would not be found.

## Look first

To find pods across projects from anywhere, use `branchpod ls --json`. Read `pods[]` by `id`,
`worktree`, `ports` (by name) and `state`. Exit `0` means the list was read, not that every pod is healthy.
Wait for `busy`. For `degraded`, inspect `branchpod status --json PATH` before acting. `orphaned`
means the worktree directory is gone; `unknown` means inspection failed (see `error.code`). Neither
is permission to clean up. `ls` does not check containers. Use `usage --json` for limits instead.

```
branchpod status --json
```

Run it in the worktree you work in. It changes nothing. An IDE often runs `up` in a worktree hook, so the pod may be
there already. Exit codes 4 and 5 are answers, not failures: the JSON is on stdout all the same.

| `health.state` | Do |
|---|---|
| `healthy` | Use it. |
| `degraded` | See `health.problems`. For a service, read its log and fix the cause first. Then follow `health.hint`; if that names `down`, read [Before `down`](#before-down). |
| `busy` | `up` or `down` is at work. Wait and look again. If it lasts for minutes, follow `health.hint`. |
| no pod (`pod` is `null`) | In a linked worktree, run `branchpod up --json` if you need the environment. In the main checkout, ask first. |

## Use it

- **Ports:** `data.port` of the entries in `resources` with `kind` `port`. Never take them from the config or another
  worktree. A local server is usually at `http://localhost:<port>`.
- **Logs:** `branchpod logs <service>` prints the last 200 lines. Do not use `-f`: it ends only with the service.
- **Dev servers:** never start one by hand if it is a service of the pod. `running` does not mean ready: request the
  URL or read the log.
- **Starting a service that died:** `branchpod up --json` starts what does not run and leaves the rest alone. Look at
  the status again afterwards, as a service may exit right after its start.
- **Restarting one that runs:** end its process, `data.process.pid` of the `service` in a fresh `status --json`, then
  `up`.
- **Containers:** `status` does not check them. `up` starts a stopped one if its command has `start` in the config,
  also when the pod is `healthy`.
- **Linked files and directories** (`data.type` is `link`) are those of the main checkout: installing packages into
  one changes it for every worktree.
- **A changed config** (except `max_pods` and `min_free_memory`) takes `down`, then `up`: read [Before `down`](#before-down). `branchpod.local.toml` counts only
  in the main checkout (`pod.main_checkout`) and applies to all worktrees: ask before you edit it.

## When something fails

Act on `error.code`, `outcome` and the hint, not on the wording of messages.

| `error.code` of `up` | Do |
|---|---|
| `no_config` | Nothing: the project does not use `branchpod`. |
| `not_a_worktree` | Pass the root of a linked worktree. |
| `config_invalid` | Correct the file that the message names; ask first if it is `branchpod.local.toml`. |
| `limit_reached` | No pod was created. Check `branchpod usage --json` and ask before taking any other pod down. |
| `down_first` | Nothing was changed. Read [Before `down`](#before-down), then `down` and `up`. |
| `incomplete` | Fix the cause, in the config or the main checkout, not in a copy. Then `down`, without asking, and `up`. |
| `failed`, or any other | Read the message and follow `error.hint`. |

- **A file is in the way** (`already exists`): do not delete it, it may hold edits. Compare it with its source, then
  move it away or ask.
- **`down` exits with 3** (`outcome` is `left`): `error` of the resource says why. Fix that and run `down` once more.
- **The same failure again:** stop, and give the user the message and the hint. Pass on a `notice` of a resource, too.

## Before `down`

`down` deletes for good:

- copied files and directories, with every edit and everything put into them;
- what the commands created, for example containers with the data in them.

Look at what would go and ask, unless the user asked for this `down`, or you made the worktree for this task and it
holds no edits or data of the user. In `resources` of `status --json`:

- `file` with `data.type` `file` or `dir`: compare it with its source in `pod.main_checkout`.
  `branchpod config --json` has the `source`, if it is another path, and the `mode`. To keep an edit, make that one
  edit in the source. Never copy the whole file over it: a `template` is rendered with the ports of this worktree.
- `command`: name what it made, such as a database, and say that its data would be lost.

Never run `down` for a worktree that is not yours, edit the state directory of `branchpod`, or remove containers,
files or processes of a pod by hand, except to restart a service or if a hint says so.

## Creating and removing worktrees

Whoever runs `git worktree add`, `move` or `remove` runs `up` and `down`, too. If a hook does the same, that does no
harm. Work from the main checkout, as a process inside a worktree can block its removal.

After `git worktree add`, before anything else writes into the worktree:

```
branchpod up <path> --json
```

Before the worktree is removed or moved, and before its path is used again:

```
branchpod down <path> --json
```

Go on to `git worktree remove <path>` only after exit code 0 and `outcome` `clean`, or `no_pod`: there was none, so
check that the path is right.

## More

[Commands and JSON](https://github.com/nikfine/branchpod/blob/main/docs/commands.md),
[configuration](https://github.com/nikfine/branchpod/blob/main/docs/config.md),
[limitations](https://github.com/nikfine/branchpod/blob/main/docs/limitations.md).
