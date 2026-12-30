---
name: branchpod
description: Use branchpod for git worktree environments when a project has branchpod.toml or branchpod.local.toml. Use to find pods, ports and URLs, run foreground commands, diagnose missing files, services, hooks or limits, apply config changes, and before creating, moving, removing or cleaning up worktrees.
compatibility: Needs a shell and branchpod 0.4.0 or newer on PATH.
---

# branchpod

A *pod* is one worktree's ports, files, commands (often containers) and services (dev servers).
An IDE hook may already have run `branchpod up`. Run `status`, `up`, `down` and `gc` only with the hook's
user, `BRANCHPOD_HOME` and visibility of both the supervisor's control channel and its process. A sandbox can
hide them without an access error: `up` could start a second supervisor or `down` delete resources still in use.
If access is denied or visibility is uncertain, stop and request access. Never bypass restrictions.

Allow minutes for `up` and `down`; do not kill them. An interruption can leave resources that cannot be undone.

## Look first

- **This worktree:** run `branchpod status --json` here, or pass its root as a path. Read stdout even on exits
  4 and 5. Exit 0 can also mean no pod. Check `pod.worktree` before acting.
- **Across projects:** `branchpod ls --json` works anywhere. Find `pods[]` by `worktree` or `id`; `ports` maps
  names to numbers. Exit 0 means listed, not healthy. `orphaned` means the root is missing, `unknown` means
  inspection failed (see `error.code`). Neither authorizes cleanup. Use `status` for details.
- **Waiting for a change:** `branchpod events --json` (needs a version after 0.4.0) prints a JSON document per line:
  a `snapshot` of all pods in this home, then `pod.up`, `service.exited` and the like. **It does not end by itself:**
  run it in the background, filter by `pod.worktree`, and stop it when done. Also handle `pod.failed` and
  `supervisor.exited`, or you may wait forever. If you run `up` yourself, go by **its exit code**: a refused `up`
  and one for a pod that is up already give no `pod.up`. For a single look use `status`.
- **Capacity for one more pod:** `branchpod usage --json` uses this project's limits but counts across this
  branchpod home, including unfinished resources. Read `usage.can_up` and `usage.reason` even on exit 0.
  This is not a reservation or a health check. Resuming an existing pod needs no new slot.

| `status` result | Next step |
|---|---|
| `pod` is `null` | In a linked worktree, run `branchpod up --json` if needed. Ask first in the main checkout. |
| `health.state` is `healthy` | Use the pod. Verify the actual endpoint or container separately. |
| `degraded` (4) | Read `health.problems`, service logs and `health.hint`. Fix the cause before recovery. |
| `busy` (5) | Wait and check again. `up`, `down`, `exec` or `gc` may hold the lock. Do not tear down. |

## Use the pod

- Get ports from `resources[]` with `kind: port`, `status: live`, by `name` and `data.port`, not from a range.
  Neither `ls` nor `status` probes listeners or containers. A `running` service may not be ready.
- For a configured HTTP service named `web`, for example:

  ```sh
  branchpod logs web -n 50
  branchpod exec -- curl -f "http://localhost:{{port.web}}/"
  ```

  `exec` runs at the worktree root, **not inside a container**, with the caller's environment, not service `env`.
  It expands each argument separately, without a shell. `--` is required. `exec` and `logs` have no `--json`.
  `exec` returns the program's exit code and locks the pod until the program exits. Do not nest `up`, `down`
  or `exec` for that pod. It never starts or repairs the pod.
- The optional `[readiness]` hook runs once before a batch of service starts and once before each `exec` program,
  even without services. It checks prerequisites, not service health. Failure or timeout blocks that start.
- Missing files? `branchpod doctor --json` lists ignored paths in the main checkout not covered by file rules
  in `uncovered[]` (exit 0 even with findings). It needs no pod, checks rule coverage only and copies nothing.
  Do not copy everything. Writes through a file resource with `data.type: link` change the main checkout too.

## Recover without losing data

After a reboot or service exit, fix the cause, run `branchpod up --json` and check `status` again. Do not
start a managed server by hand. Resume runs each configured `start` (even if healthy), restarts stopped services
and keeps existing ports and files. It does not restore deleted copies or recheck ports.

Use `error.code` and read `error.hint`; do not execute message text as shell input.

| `up` error | Next step |
|---|---|
| `limit_reached` (6) | No new pod. Read `admission.limit` and check `usage`. Do not bypass limits or evict another pod. |
| `no_config` | Stop; do not invent a config. |
| `not_a_worktree` | Check the linked worktree root. |
| `config_invalid` | Check the named file. Ask before changing the main checkout's `branchpod.local.toml`; it applies to all worktrees. |
| `down_first` | Nothing was created. Review [Before `down`](#before-down) before rebuilding. |
| `other_home` | Nothing was created. The worktree's pod is, or may be, in the `BRANCHPOD_HOME` that the message names. Use that one. Never run `down` with the current home for it. Add `--replace-mark` only if the user confirms that the other home is gone for good: a later `down` removes containers that its pod left. |
| `incomplete` | Partial resources remain. Fix the cause, then follow [Before `down`](#before-down) before rebuilding. |
| `failed` or unknown | Read the message and hint. Do not assume teardown is needed. |

A changed effective config requires `down` then `up`, except for admission limits (`max_pods`, `min_free_memory`)
and `[plugin.<name>]` (needs a version after 0.4.0). `warning: plugin ...` on stderr is about a program of the user
that was told of the result. The result and exit code stand: do not repeat `up` or run `down` for it.
If `up` or a hint says that the worktree had the mark of another pod, tell the user and do not run `down`: it may remove
the containers of a pod in another home. If `down` or `gc` answers `other_home`, leave the pod of this home as it is.
If a hint says that the other pod was, or may have been, made over the one of this home, do not take the other one down
either before the user has saved the data: that may remove the containers of this one.
If a file already exists, preserve it and check with the user rather than deleting it. If the same failure recurs,
stop and report the cause and hint, redacted.

## Diagnose a hook or delay

Plain `branchpod status` may point to a failed `up` or `down` run; the JSON does not. Otherwise look for a
recent `runs/<run_id>.jsonl` in the [state directory](https://github.com/nikfine/branchpod/blob/main/docs/commands.md#state).
Run logs are best effort. For step and lock timings use `branchpod -v up --json` on the next intended start
(stderr), `BP_LOG=debug` for a hook or `--trace FILE` for a timeline in a new private file. `BP_LOG=off` does
not disable run logging.

**Keep secrets out of arguments**, including `exec`. Run logs can contain rendered arguments and captured stderr.
Review and redact before sharing anything: service logs, `status` (including log tails and command output),
errors and traces can contain sensitive data.

## Before `down`

`down` deletes copied and rendered files and entire copied directories, **including edits**, and runs recorded
`destroy` commands that may delete container or database data. From the main checkout, run
`branchpod status ../feature --json` and verify `pod.worktree` matches the intended root. Use that same
explicit path for `config` and `down`.

- `branchpod config ../feature --json` shows **current** file rules. They may have changed since `up`:
  verify the original source in `pod.main_checkout` before comparing copies. Preserve edits separately;
  if unsure, stop and ask. Never overwrite a source with a rendered template.
- Identify what each command made and what data would be lost. A command without `destroy` has no teardown.

Ask before deleting unless the user requested this teardown or you created the worktree for this task and it
holds no user edits or data. Never edit branchpod state or remove pod resources by hand to bypass a refusal.

## Worktree lifecycle and cleanup

Work from the main checkout. After `git worktree add`, run `branchpod up ../feature --json` before other tools
write there. Before moving, removing or reusing the path, follow the checks above and run
`branchpod down ../feature --json`. Require exit 0 and `outcome: clean`; for `no_pod`, verify the path and home
and confirm no pod was expected. Read resource notices. For `left` (3), inspect resource errors, `state_error`
and `hint`. Fix the cause before retrying. Do not delete the worktree to trigger cleanup.

- **`branchpod gc --json` is destructive across all projects in this home.** Get explicit approval and check
  mounts and moved worktrees first. A missing root (not just missing `.git`) can trigger recorded `destroy`
  commands and label queries. It also releases orphaned port registrations and, on Linux and macOS, stops
  verified orphaned services in existing worktrees. Check `pods`, `service_gc` and `port_gc` even on failure;
  busy skips can exit 0.
- **Directory left without a pod:** from the owning repository, `branchpod prune --scan worktrees --json`
  only lists candidates. Preview one with `branchpod prune worktrees/old --json`. Verify ownership and contents,
  stop writers and get explicit approval for that exact path before adding `--yes`. Unrelated links can qualify;
  links are removed, not their targets. A dead gitfile can mean losing every edit. Never add `--force` to get
  past a refusal: it can allow deletion of an ordinary directory.

[Commands and JSON](https://github.com/nikfine/branchpod/blob/main/docs/commands.md) ·
[Configuration](https://github.com/nikfine/branchpod/blob/main/docs/config.md) ·
[Limitations](https://github.com/nikfine/branchpod/blob/main/docs/limitations.md)
