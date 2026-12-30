# branchpod

> A resource runtime for git worktrees: spin up everything a branch needs, track it, and clean it up completely.

A fresh git worktree has the committed files and nothing else. `branchpod up` gives it ports, git-ignored files,
containers and dev servers from a config file. Together they form a *pod*. `branchpod down` uses the recorded
resources to tear it down, even if the worktree is gone. Any tool can create the worktree and call these commands.
For Windows, macOS and Linux.

## Installation

**Windows (x86_64):** download the `.exe` and its `.sha256` from
[Releases](https://github.com/nikfine/branchpod/releases), [check the hash](docs/windows.md), rename the file to
`branchpod.exe` and put it in a directory on `PATH`. It is not signed: SmartScreen or an antivirus may object.

**Anywhere, from source:** with Rust 1.89 or newer and a linker (Build Tools for Visual Studio on Windows, `cc`
elsewhere). Either way it needs `git` 2.31 or newer on `PATH` at run time.

```
cargo install --locked --git https://github.com/nikfine/branchpod --tag v0.4.0
```

## Usage

`branchpod.toml`: a port, a git-ignored file from the main checkout and a service. To try it without a project of
your own, follow [Getting started](docs/getting-started.md).

```toml
version = 1
port.web.range = [8001, 8020]
file = [{ path = ".env", mode = "copy", optional = true }]
# Replace with the command of your dev server.
service = [{ name = "web", run = ["your-dev-server", "--port", "{{port.web}}"] }]
```

For a linked worktree at `../feature` and a web server that speaks HTTP:

```sh
branchpod up ../feature
branchpod status ../feature
branchpod logs web ../feature
branchpod exec ../feature -- curl -f "http://localhost:{{port.web}}/"
```

[`exec`](docs/commands.md#exec) runs a foreground program at the worktree root with the pod's values in its
arguments. It does not start the pod. An optional [readiness hook](docs/config.md#readiness) checks prerequisites
before `up` starts services and before `exec` runs the program. Neither `healthy` nor `running` means the server is
ready: try the URL. `status` does not probe containers or listening ports either.

## Finding and recovering pods

- [`branchpod ls`](docs/commands.md#ls) shows recorded pods and named ports across projects in this branchpod home.
  Use `branchpod status ../feature` for one pod's resources, service health and recovery hint. Wait if it is busy.
- [`branchpod events --json`](docs/commands.md#events) is for tools: it prints a line of JSON whenever a pod or service
  of this home starts or ends, also when its supervisor was killed.
- [Plugins](docs/plugins.md) are programs `bp-<name>` on `PATH`, enabled by name in your own
  `branchpod.local.toml`: `up`, `down` and `gc` pass them the same lines on stdin.
- [`branchpod usage ../feature`](docs/commands.md#usage) checks whether **one more** pod fits the local pod count
  and memory limits. It reserves nothing. If `up` refuses a new pod (exit 6), check capacity before deleting anything.
- After a reboot or a service failure, fix the cause and repeat `up` **without `down`**. Resuming needs no new slot.
  It runs configured `start` commands and restarts stopped services, keeping files and ports as they are.
- Missing a git-ignored file? [`branchpod doctor ../feature`](docs/commands.md#doctor) lists ignored paths in the
  main checkout not covered by the worktree's file rules. It needs no pod and copies nothing.
- If a hook failed silently, plain `status` may point to a [run log](docs/commands.md#run-log). For timings, use
  `branchpod -v up ../feature`, set `BP_LOG=debug` for a hook or [trace](docs/commands.md#tracing) to a new file
  with `--trace FILE`. Keep secrets out of arguments. Review logs and output before sharing: run logs can contain
  rendered arguments and captured stderr, and `status` can include service output.

## Coding agents

An [agent skill](integrations/agent-skill/README.md) teaches Claude Code, Codex and others to use `branchpod`: copy its
directory into `.claude/skills/` or `.agents/skills/` of your project. For agents without skills there is a snippet for
`AGENTS.md`.

## Orca

The [Orca plugin](integrations/orca/README.md) shows the pods of your workspaces in the right sidebar, with their
services, ports and logs, and brings them up and down.

## Cleanup

- **Save edits and data first.** `branchpod down ../feature` deletes copied files and directories, including edits,
  and runs recorded `destroy` commands. Look for `clean` before moving, removing or reusing the worktree path.
  If anything is left, fix the cause and retry. A command without `destroy` has no teardown.
- [`branchpod gc`](docs/commands.md#garbage-collection) acts across **all projects** in this home. Check mounts and
  moved worktrees first: a missing root can trigger destructive teardown. It also releases orphaned port registrations
  and, on Linux and macOS, collects orphaned services even in existing worktrees.
- A directory left behind without a pod? From the owning repository, preview it with
  [`branchpod prune ../old`](docs/commands.md#prune). Verify the path and contents before adding `--yes`:
  a dead Git pointer can mean **all contents** are deleted. Even unrelated directories of links can qualify.

This is an early version (0.x): the config format, state on disk and output may still change. See [limitations](docs/limitations.md).

## Documentation

- [Commands](docs/commands.md) with exit codes, [configuration](docs/config.md), [plugins](docs/plugins.md)
- [Design decisions](docs/design/initial-decisions.md), including what is not built yet; [contributing](CONTRIBUTING.md)
- What comes next: [milestones](https://github.com/nikfine/branchpod/milestones)

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
