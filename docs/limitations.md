# Limitations

## Tearing down

- **Run `down` before a path is used again**, also for a worktree that was removed without it. Otherwise `up` of the
  new worktree refuses with `already has resources recorded` and asks for `down`. That leaves the files and directories
  of a new worktree alone and removes only links at the recorded paths, not what they lead to. It cannot tell a new
  worktree if version 0.1.0 created the pod, or if git does not find a worktree there (no `.git`, or a broken one):
  then it deletes what is at the recorded paths, even if it is yours. Move it away first.
- **Run `down` before `git worktree move`.** A pod is found by the recorded path: at the new path there is `no pod`,
  and files that moved along are not removed.
- **Only `clean` shows that a pod was torn down.** `down` also exits with `0` when it finds no pod, see
  [Commands](commands.md).
- **`down` with another state directory can remove the containers of a pod**, as the pods of a worktree have the same id in
  each. `up` [refuses](commands.md#a-pod-in-another-home) to make a second pod for a worktree, and `down` to take an old
  one down where another one is now, but not in every case:
  - A pod that version 0.4.0 or earlier made over that of another state directory: nothing records the first one any more,
    so `down` of the second takes its containers along and says `clean`. If the message of the failed `up` was that a name is
    taken, do not run `down`: look for the pod with your other `BRANCHPOD_HOME` first.
  - Version 0.4.0 does not look at whose mark it replaces, and its marks do not say where the pod is: `up` only warns. It
    does not know that warning either: after its `down` the next `up` does not give it.
  - After `up --replace-mark` the new pod counts as the owner of the names. `up` and `status` warn before they advise `down`,
    but `down` and `gc` themselves do not ask.
  - The warning may come once too often: after a `down` of a pod that had it and whose `up` or `down` did not finish, the next
    `up` warns even if no other pod has left anything. Once a pod is up, its `down` ends that.
  - A state directory on a drive that is not mounted, if pods were made at its path without the drive: `up` finds that the
    pod is not there, and only warns.
  - Two systems, such as containers, that have the same path for different state directories are taken for one.
  - The mark goes with what git has of the worktree. After `git worktree remove` or `git worktree prune` nothing tells any more
    that a missing worktree had a pod in another state directory: `gc` then removes the containers with the names it has
    recorded. So it does if a later worktree at the path got another directory in `.git/worktrees` (such as `wt1`, as another
    one had taken `wt`) and was then deleted by hand. Run `down` or `gc` with the other state directory first.
  - A worktree that was removed without `down` and made again has no mark. Containers that a pod in another state directory
    left are then unknown to `up`: it fails as their name is taken, and advises `down` without a warning, which removes them.
    Look at them first.
  - Two `up` at the same moment may both go through where the file system of the repository has no locks, as on some
    network drives.
  - Another Docker (`DOCKER_HOST`, `DOCKER_CONTEXT`) with the same state directory is not noticed.
- **`down` deletes edited copies**, and nothing brings the edits back to the main checkout. Keep lasting changes there.
- **Directories.** A copied directory is removed with everything that was changed in it or put into it later. A linked
  one *is* the directory of the main checkout: what is written there shows up in every worktree. On Windows a copied
  directory or file that is in use cannot be removed: `down` leaves it, exits with `3` and can be run again.
- **Windows: a link to nothing put into a directory while `up` copies it is followed.** The files of a copied
  directory are copied by Windows, which then creates the target of such a link; `down` does not remove it. A link
  to an existing file, a file or a junction in the way fails `up`, as on other systems. See the
  [design decisions](design/initial-decisions.md#git-ignored-files).
- **Only what `destroy` can undo is undone.** Without one, `down` says `nothing to undo`, whatever `create` made.
  Without a label query, the same applies if `destroy` needs the output of a failed `create` that printed
  nothing. A failed `destroy` means `down` exits with `3` until it succeeds, and `up` refuses at that path.
  If `up` was killed before recording an id that `destroy` needs, repeating `down` cannot help. A saved
  [label query](config.md#command-label-queries) allows recovery by `gc` only when the worktree is already missing.

## Services and commands

- **`up` does not wait until a service is ready**, only until its process exists. A service that exits later is not
  restarted until the next `up`; `status` shows that, with its exit code. It does not see what such a service left running, and
  `running` does not mean that it is ready.
- **`status` shows the end of the log of a service that does not run**, secrets that it printed included, also with
  `--json`.
- **Linux: when the supervisor dies, only its direct children get `SIGKILL`.** For `npm run dev`, that can
  mean `npm` dies but the dev server keeps running ([#15](https://github.com/nikfine/branchpod/issues/15)).
  Even the direct child can clear the signal, for example by changing credentials.
- **macOS: services can outlive a killed supervisor** ([#16](https://github.com/nikfine/branchpod/issues/16)).
- **macOS and Linux:** a killed process may still hold
  its files and sockets, such as a port, for a moment when it already counts as `gone`
  ([#84](https://github.com/nikfine/branchpod/issues/84)).
- **macOS and Linux without a scope: an interrupted start can need manual cleanup.** If the supervisor dies before the service
  is recorded, `down` and a restart by `up` use a launch receipt. If the group still exists but its
  leader is gone or cannot be verified, they leave it alone. Check what still runs before retrying.
  An older supervisor cannot perform a protected start; `up` will not fall back to an unprotected one.
- **A sandbox that hides the supervisor instead of denying access to it makes it look gone**, and `branchpod` cannot
  tell. So does one that hides its process, or denies a look at it, if the supervisor does not answer. `up` may then
  start a second one, `down` may leave services running and remove what they use, and `logs -f` may end early. Run
  `branchpod` outside of such a sandbox.
- **Linux: a user scope covers processes that leave the group** (`setsid`, double fork). It does not
  stop when the supervisor dies. `down`, a restart by `up` and `gc` stop it by
  its recorded systemd invocation. Run them with access to the same user manager. A process moved out
  of the cgroup is not covered. Without cgroup v2, libsystemd, a user manager or `PIDFDs` support,
  Linux uses process groups. An uncertain scope start fails rather than running the command twice.
- **macOS and Linux without a scope: `down` stops the recorded process group**, even after the supervisor
  and service leader have died. With the worktree still present, `gc` leaves a leaderless group alone.
  A process that left the group survives.
- **Windows: `up` refuses to start services** when the program that called it would take them down with itself
  (a Job Object that kills its processes on close). `cargo run` is such a caller.
- **Windows: a daemon that a command leaves running keeps whoever waits for the end of the output of `up` or
  `down` waiting** ([#82](https://github.com/nikfine/branchpod/issues/82)).
- **`up` does not know whether a container runs.** It only runs the `start` of its command, and `status` does not look
  at commands at all.
- **`up` on a pod that is there keeps its ports.** If another program has taken one meanwhile, whoever needs it fails,
  or uses another one if it may. `down` and `up` choose a free one.

## Plugins

- **A [plugin](plugins.md) is not told of a crash.** `up`, `down` and `gc` tell what they did themselves. What happens in between,
  and an `up` or `down` that was killed, is told by [`branchpod events --json`](commands.md#events) only.
- **They run for a project with a main checkout only**, as `branchpod.local.toml` is read from there.
- **An `up` that fails on a pod that is there** gives a plugin no `pod.failed`. The exit code tells.
- **macOS and Linux: a process that left the process group of a plugin** (`setsid`) survives it. So may what
  the plugins of a nested `branchpod` have started, one that a plugin runs, if it is cut off: by the time limit of that
  plugin, or because the outer command is interrupted (Ctrl+C, `SIGTERM`, `SIGHUP`).
- **macOS and Linux: if `up`, `down` or `gc` is killed with `SIGKILL`** while a plugin runs, or by another signal than
  `SIGINT` (Ctrl+C), `SIGTERM` and `SIGHUP`, what the plugin has started goes on, without a time limit. On Linux the plugin
  itself is killed, on macOS it goes on, too.
- **Windows: a plugin cannot bring up a pod with services.** They would end with the plugin, so `up` refuses.

## Versions and systems

- **Any change of the config takes `down` and `up`** for a pod that is there, also one of `branchpod.local.toml`, which
  all worktrees share. Admission limits and plugins are the exceptions.
- **A pod of version 0.1.0 is not brought up again**: run `down` and `up` once.
- **Windows 10 has not been tested**, although it is meant to work. CI runs on a Windows Server image, macOS on
  Apple silicon and Ubuntu.
- **Run `down` for every pod before an upgrade or a downgrade.** State written by a newer format, and a supervisor
  that speaks another version of the internal protocol, are refused. On Windows the executable is in use while a pod
  with services is up, so replacing it may fail.
- **A bare repository or a separate git dir** (a submodule's) has no main checkout: file rules other than `ignore`
  and `{{main}}` do not work there.
- **The Windows binary is not signed**: SmartScreen or an antivirus may object, see
  [The Windows binary](windows.md). A build of your own can be flagged, too: it happened to one of ours, and the
  vendor's online check then reported the same file as clean.
