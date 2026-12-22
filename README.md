# branchpod

> A resource runtime for git worktrees: spin up everything a branch needs, track it, and clean it up completely.

A fresh git worktree has the committed files and nothing else. `branchpod up` gives it ports, git-ignored files,
containers and dev servers from a config file; `branchpod down` removes exactly what was created, also when the
worktree is already gone. Any tool can create the worktree and call them. For Windows, macOS and Linux.

## Installation

**Windows (x86_64):** download the `.exe` and its `.sha256` from
[Releases](https://github.com/nikfine/branchpod/releases), [check the hash](docs/windows.md), rename the file to
`branchpod.exe` and put it in a directory on `PATH`. It is not signed: SmartScreen or an antivirus may object.

**Anywhere, from source:** with Rust 1.89 or newer and a linker (Build Tools for Visual Studio on Windows, `cc`
elsewhere). Either way it needs `git` 2.31 or newer on `PATH` at run time.

```
cargo install --locked --git https://github.com/nikfine/branchpod --tag v0.3.0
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

- `branchpod up ../feature` creates everything the config describes. Run it again after a reboot: it starts what does
  not run any more.
- [`branchpod ls`](docs/commands.md#ls) lists pods, health and named ports across all your projects.
- [`branchpod usage`](docs/commands.md#usage) shows whether another pod fits your pod count and memory limits.
- `branchpod status ../feature` shows what is there, whether it still runs, and what to do if not.
- `branchpod logs web ../feature` prints the output of a service.
- `branchpod down ../feature` removes everything that was created.
- [`branchpod gc`](docs/commands.md#garbage-collection) tears down pods whose worktree directory is gone
  and collects orphaned services (Linux and macOS) and port registrations across the same branchpod home.

## Coding agents

An [agent skill](integrations/agent-skill/README.md) teaches Claude Code, Codex and others to use `branchpod`: copy its
directory into `.claude/skills/` or `.agents/skills/` of your project. For agents without skills there is a snippet for
`AGENTS.md`.

## Before you rely on it

- This is an early version (0.x): the config format, the state on disk and the output may still change.
- Run `down` before a worktree is removed, moved or its path is used again, and look for `clean` in its output.
- `down` deletes copied files and directories, also what was edited in them.
- `up` does not wait until a service is ready. All [limitations](docs/limitations.md).

## Documentation

- [Commands](docs/commands.md) with exit codes, [configuration](docs/config.md)
- [Design decisions](docs/design/initial-decisions.md), including what is not built yet; [contributing](CONTRIBUTING.md)
- What comes next: [milestones](https://github.com/nikfine/branchpod/milestones)

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
