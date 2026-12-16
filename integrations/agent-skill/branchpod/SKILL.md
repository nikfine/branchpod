---
name: branchpod
description: Use the environment that `branchpod` gives a git worktree - its ports, copied files, containers and dev servers. Use when the project has a branchpod.toml or branchpod.local.toml and you need a port or URL, a dev server or its logs, when a service has died, when that config has changed, or before you create, move or remove a git worktree.
compatibility: Needs a shell and branchpod 0.3.0 or newer on PATH.
---

# branchpod

`branchpod up` creates what the config describes for one worktree: ports, files copied from the main checkout,
commands (often containers) and services (dev servers). All of it together is the *pod* of the worktree.
`branchpod down` removes it.

## Look first

```
branchpod status --json
```

Run it in the worktree you work in. It changes nothing. An IDE often runs `up` and `down` in its worktree hooks, so the
pod may be there already. Exit codes 4 and 5 are answers, not failures: the JSON is on stdout all the same.

| `health.state` | Do |
|---|---|
| `healthy` | Use it. Do not run `up`. |
| `degraded` | Read `health.problems`, then follow `health.hint`. If it names `down`, read [Before `down`](#before-down) first. |
| `busy` | `up` or `down` is at work. Wait and look again. |
| no pod (`pod` is `null`) | In a linked worktree, run `branchpod up --json` if you need the environment. In the main checkout, ask first. |

## Use it

- **Ports:** `data.port` of the entries in `resources` with `kind` `port`. Take them from there, never from the config
  or from another worktree: they differ in each one. A local server is usually at `http://localhost:<port>`.
- **Logs:** `branchpod logs <service>` prints the last 200 lines, `-n 50` fewer. Do not use `-f`: it ends only with
  the service.
- **Dev servers:** never start one by hand if it is a service of the pod. `running` does not mean ready: request the URL
  or read the log.
- **A service that died:** read its log, fix the cause, then run `branchpod up --json`. It starts what does not run and
  leaves the rest alone. Look at the status again afterwards, as a service may exit right after its start.
- **Restarting a service that runs:** there is no command for it. `down` and then `up` does it, at the price described
  [below](#before-down).
- **Containers:** `status` does not check whether what a command created still runs. If it does not, for example after a
  reboot, run `branchpod up --json` even if the pod is `healthy`.
- **A changed config:** a pod keeps the config it was created with. The new one takes `down`, then `up`.
  `branchpod.local.toml` counts only in the main checkout (`pod.main_checkout`) and applies to all worktrees: do not
  edit it unless the user asked for that.

## When something fails

With `--json`, act on `error.code`, `outcome` and the hint, not on the wording of messages. `error.code` of `up`:

| `error.code` | Do |
|---|---|
| `no_config` | Nothing: the project does not use `branchpod`. |
| `not_a_worktree` | Pass the root of a linked worktree. |
| `config_invalid` | Correct the file that the message names. |
| `down_first` | Nothing was changed. `down`, then `up`; read [Before `down`](#before-down) first. |
| `incomplete` | Fix the cause first, then `down`, then `up`. If this `up` was the first one, and yours, you need not ask before that `down`. |
| `failed`, or any other | Read the message and follow `error.hint`. |

If that does not solve it, stop and give the user the message and the hint.

## Before `down`

`down` deletes for good:

- copied files and directories, with every edit and everything put into them;
- what the commands created, for example containers with the data in them.

Unless the user asked for this `down`, look at what would go and ask. In `resources` of `status --json`, these are:

- `file` with `data.type` `file` or `dir`: compare `data.path` with the same file in `pod.main_checkout`. Edits to keep
  belong there. A `link` is safe, only the link goes.
- `command`: name what it made, such as a database, and say that its data would be lost.

Never:

- run `down` for a worktree that is not yours;
- remove containers, files or processes of a pod by hand, unless a hint says so;
- edit the state directory of `branchpod`.

## Worktrees you create and remove yourself

Only if no IDE hook does this. Run it from the main checkout, as a process inside a worktree can block its removal.

After `git worktree add`, before anything else writes into the worktree, since `up` overwrites nothing and fails on a
file that is in the way:

```
branchpod up <path> --json
```

Before the worktree is removed or moved, and before its path is used again:

```
branchpod down <path> --json
```

Go on to `git worktree remove <path>` only after exit code 0 and one of these:

- `outcome` is `clean`: everything is gone.
- `outcome` is `no_pod`: there was nothing to remove. Check that the path is right.

With exit code 3 (`left`), something is still there: `error` of the resource says why. Follow `hint`, and do not remove
the worktree. If a resource has a `notice`, pass it on to the user.

## More

[Commands and JSON](https://github.com/nikfine/branchpod/blob/main/docs/commands.md),
[configuration](https://github.com/nikfine/branchpod/blob/main/docs/config.md),
[limitations](https://github.com/nikfine/branchpod/blob/main/docs/limitations.md).
