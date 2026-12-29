# Configuration

The reference of `branchpod.toml` and `branchpod.local.toml`. A first example is in the
[getting started guide](getting-started.md).

- [Files and layering](#files-and-layering)
- [Example](#example)
- [Keys](#keys): [`version`](#version), [`[port.<name>]`](#portname), [`[[file]]`](#file),
  [`[[command]]`](#command), [`[[service]]`](#service), [`[plugin.<name>]`](#pluginname)
- [Variables](#variables): [filters](#filters), [a literal `{{`](#a-literal-)
- [Order](#order)
- [Errors](#errors)

`branchpod config` prints the effective configuration of a worktree. Variables are neither rendered nor checked; `up`
checks them.

## Files and layering

| File | Read from | Meant to be |
|---|---|---|
| `branchpod.toml` | the root of the worktree | committed: every branch has its own version |
| `branchpod.local.toml` | the root of the main checkout | git-ignored: personal overrides |

A `branchpod.local.toml` inside a linked worktree is never read. Without a main checkout (a bare repository, a
separate git dir such as a submodule's) only `branchpod.toml` is read, `up` fails if there is a `[[file]]` rule other
than `ignore`, and `{{main}}` is not available. In the main checkout itself both files come from the same directory.

The local file is layered on top of the project file:

- tables are merged key by key: `[port.web]` in the local file changes that port and keeps the others;
- every other value is replaced as a whole. `[[file]]`, `[[command]]` and `[[service]]` are arrays: a local
  `[[file]]` replaces **all** file rules of the project file, and `file = []` removes them.

A key of a table cannot be removed, so a port of the project file can be changed but not dropped.

Either file alone is a valid configuration. The local file must then set `version` itself; layered on a project
file, it need not. With neither file, `up`, `usage`, `doctor` and `config` fail and name both places. `status`, `down` and `logs` do
not read the configuration: `down` undoes what was recorded at `up`, whatever the files say by then.

Both files are UTF-8 (a byte order mark is accepted) and valid TOML.

## Example

A web application that runs in a container, next to a dev server:

```toml
version = 1

[port.web]
range = [8001, 8020]

[port.vite]
range = [5201, 5220]

[[file]]
path = ".env"
mode = "template"
replace = [{ find = "localhost:8000", with = "localhost:{{port.web}}" }]

[[file]]
path = "node_modules"
mode = "link"

[[file]]
path = ".vscode/settings.json"
mode = "copy"
optional = true

[[command]]
name = "app"
create = [
    "docker", "run", "-d",
    "--name", "example-{{pod.id}}",
    "--label", "bp.pod={{pod.id}}",
    "-p", "127.0.0.1:{{port.web}}:80",
    "-v", "{{worktree | slash}}:/app",
    "example/app",
]
start = ["docker", "start", "example-{{pod.id}}"]
destroy = ["docker", "rm", "-f", "-v", "example-{{pod.id}}"]

[[service]]
name = "vite"
run = ["node", "node_modules/vite/bin/vite.js", "--port", "{{port.vite}}", "--strictPort"]
env = { APP_URL = "http://localhost:{{port.web}}" }
```

Personal changes, in `branchpod.local.toml` of the main checkout:

```toml
[port.web]
range = [9001, 9020]
```

## Keys

| Section | Creates | `down` |
|---|---|---|
| `[port.<name>]` | a port from a range, as `{{port.<name>}}` | releases it |
| `[[file]]` | a file or directory from the main checkout: `copy`, `reflink`, `link`, `template` | removes it |
| `[[command]]` | whatever the `create` command creates | runs `destroy` |
| `[readiness]` | nothing: checks a prerequisite before starting services or running `exec` | nothing |
| `[[service]]` | a long-running process | stops it, see [below](#service) |
| `[plugin.<name>]` | nothing: runs `bp-<name>` with what happened to the pod | runs it, too |

Unknown keys are errors. Names of ports, commands, services and plugins match `[a-z][a-z0-9_-]*`, at most 64 characters.

### `version`

Required. The version of the format: `1`.

### Admission limits

Only in `branchpod.local.toml`, at the top level, before any tables. Either key in the project
file is an error, even with an override. Both are optional; an unset limit is not checked.

```toml
max_pods = 4
min_free_memory = "2 GiB"
```

- `max_pods` is a non-negative integer. Zero blocks all new pods. The count spans projects in
  the same [state directory](commands.md#state), but the limit is that of the project being started.
  Set it in each project where it should apply. An unlimited project can exceed another's limit.
- `min_free_memory` is a whole number of `MiB` or `GiB`. The available memory of the host must
  be at least that much. This is a snapshot, not a reservation of RAM or a limit on later growth.
- `BP_MAX_PODS` and `BP_MIN_FREE_MEMORY` override the respective keys with the same syntax
  (e.g. `4` and `2GiB`). Prefer the local file for IDE hooks that may not inherit a shell's environment.

Changing a limit never requires `down`. Check [usage](commands.md#usage) before starting more pods.

### `[port.<name>]`

| Key | Type | |
|---|---|---|
| `range` | `[first, last]` | Required. Inclusive, `0 < first <= last <= 65535`. |

The first free TCP port of the range, starting at a position derived from the worktree's path and the port's name,
so a worktree tends to get the same port every time. A port is free if no other pod holds it and it can be bound
now. Nothing keeps it bound: another program can still take it before your service does. On Windows a listener on
one specific address that is not loopback is not noticed.

Use it as `{{port.<name>}}`.

### `[[file]]`

A file or directory carried over from the main checkout into the worktree.

| Key | Type | Default | |
|---|---|---|---|
| `path` | string | required | Destination, relative to the root of the worktree. |
| `mode` | string | required | See below. |
| `source` | string | `path` | Source, relative to the main checkout. |
| `optional` | boolean | `false` | Skip the rule if the source does not exist, instead of failing. Not with `ignore`. |
| `vars` | boolean | `true` | `template` only: substitute `{{name}}` in the text. With `false`, `replace` is required. |
| `replace` | array of `{ find, with }` | `[]` | `template` only, see below. |

| `mode` | Source | Creates |
|---|---|---|
| `copy` | file or directory | A copy. |
| `reflink` | file or directory | A copy-on-write clone where the file system supports it, otherwise a copy. |
| `link` | file or directory | A link into the main checkout: a symlink, or a junction for a directory on Windows. A link to a file on Windows needs Developer Mode or administrator rights; without them it is an error. |
| `template` | file, UTF-8 | The text with variables substituted and `replace` applied. |
| `ignore` | none | Nothing. Tells [doctor](commands.md#doctor) that `path` is deliberately left out, including everything below it. `source` is not allowed. |

**Paths** are relative and stay inside: no absolute path, `..` or `:`. `/` and `\` both separate. They are not
templates: variables are not substituted. A destination may be listed once, and case does not make it another one.
Rules must not overlap (`a` and `a/b.txt`): whether `up` fails depends on their order and on the source.

**`replace`** rules run after the substitution, in order, each on the result of the one before. `find` is literal
text and must occur, otherwise it is an error: the source has changed. Every occurrence is replaced. Variables are
substituted in `with` (also with `vars = false`) but not in `find`.

**Nothing is overwritten.** An existing destination is an error, and nothing is created through a link. Missing
parent directories are created. In a copied directory, links are recreated as links. Have git ignore the destination,
or it shows up as untracked. A pattern with a trailing slash (`node_modules/`) matches directories only, not the
symlink that `link` makes on macOS and Linux: write `node_modules`.

With any rule other than `ignore`, `up` refuses to run in the main checkout, as every destination is its own source
there.

**Teardown** removes the destination if it is still a file, directory or link as created, and leaves it in place
(exit code 3) otherwise, as it does with what is in use on Windows. A link is removed as a link, never what it points
to. Created parent directories are removed if they are empty.

What was changed in the meantime goes with it: an edited file is deleted like any other, and a directory with all that
was put into it. Keep lasting changes in the main checkout. In a **new worktree** at the path of an old one, teardown
leaves files and directories alone and removes only links, see [limitations](limitations.md#tearing-down). Run `down`
before a path is used again.

### `[[command]]`

Anything created by one command and removed by another: a container, a volume, a sync session.

| Key | Type | Default | |
|---|---|---|---|
| `name` | string | required | Unique among commands. |
| `create` | array of strings | required | Program and arguments. |
| `start` | array of strings | none | Program and arguments, to start again what `create` made. See below. |
| `destroy` | array of strings | none | Program and arguments. Without it, `down` runs nothing for this command and says `nothing to undo`. |
| `output` | `"stdout"` or `"file"` | `"stdout"` | What becomes of the output of `create`, see below. |
| `gc` | array of strings | none | [Label query](#command-label-queries) for missing worktrees. |

**How they run.** Without a shell: no pipes, `&&` or `$VAR`. Standard input is closed, the environment is that of
`up`, `down` or `gc`. An exit code other than 0 is a failure. Except as described under label queries,
the end of stderr is shown on failure and there is no time limit.

- `create` and `start` run in the root of the worktree. `destroy` too while it exists, otherwise in the
  [state directory](commands.md#state): have it use absolute paths, such as `{{main}}`.
- A bare program name is searched on `PATH`. A relative one with a directory (`./scripts/up.sh`) is taken from the
  working directory. On Windows either may be a script named without its extension: `npx` runs `npx.cmd` (`.com`,
  `.bat` or `.cmd`, in the order of `PATHEXT`), but an `npx.exe` anywhere on `PATH` comes first. An argument of a
  `.cmd` or `.bat` script cannot contain a line break.
- On Windows, a process that a command leaves running keeps the output of `up` or `down` open
  ([#82](https://github.com/nikfine/branchpod/issues/82)).

**`output = "stdout"`** is UTF-8 text without surrounding whitespace, available to later commands and services as
`{{command.<name>.stdout}}`. If `create` prints nothing, there is no such variable and a reference to it fails. The
text is recorded and shown by `up` and `status --json`. If `create` fails, its output is neither shown nor recorded,
except as a part of a `destroy` that needs it.

**`output = "file"`** keeps the output byte for byte in a file, whose absolute path is `{{command.<name>.file}}`;
`{{command.<name>.stdout}}` is then not available. Use it for output that may hold secrets, such as an env file: it
is in that file only. On Unix only its owner can read it; on Windows it inherits the permissions of the state
directory. Blank output is an error. The file is removed by a clean `down`. The command must not have the name of a
Windows device (`nul`, `con`, `com1`, ...).

```toml
[[command]]
name = "env"
create = ["docker", "inspect", "--format", "{{{{range .Config.Env}}{{{{println .}}{{{{end}}", "example-base"]
output = "file"

[[command]]
name = "app"
create = ["docker", "run", "-d", "--name", "example-{{pod.id}}", "--env-file", "{{command.env.file}}", "example/app"]
destroy = ["docker", "rm", "-f", "-v", "example-{{pod.id}}"]
```

**`start`** is run whenever `up` finds the pod there already, for a container that a reboot stopped:
`["docker", "start", "example-{{pod.id}}"]`. Whether it is needed is not known, so it must succeed and do nothing if
what `create` made runs. It may use what `destroy` may, its own output included. Like any change of the config, adding
it to a pod that is there takes `down` and `up`. If it fails, so does `up`, and no service is started. Without it, the
command is left alone.

**`destroy`** is rendered at `up` and recorded, so changing the config later does not change it. It may use the
built-in variables, ports, the output of earlier commands, and its own output. `create` cannot use its own.

- Every value in it must be a single line without a NUL character, also before filters: a warning printed next to
  an id must not become part of it. Otherwise `up` fails.
- If it uses its own `stdout`, `create` must print exactly one line: the id of what it made, and nothing else, also when
  it fails. With a label query, the stricter rules below apply instead.
  - If `create` fails and printed one line, `destroy` is run with that, as after a success. `docker run -d` prints the
    id of a container that it created but could not start. The line may be something else, such as an error message, so
    `down` adds a notice.
  - If it fails and printed nothing, or could not be started, `down` runs nothing for it and says so in a notice. A
    script that makes something and then fails should therefore print what it made, or clean up itself.
  - If `up` was killed while it ran, if a signal ended it (Windows does not tell that), if it printed several lines or
    not UTF-8, or if it succeeded and printed nothing, something may exist that cannot be named: `down` exits with 3
    each time.

  A name that is known beforehand, such as `example-{{pod.id}}`, or `output = "file"` does not have this problem.
- It also runs when `create` failed, since the resource may exist in part. It should succeed if there is nothing to
  remove; otherwise `down` keeps exiting with 3. With `output = "file"` the file may then be missing.

### Command label queries

Use `gc` if a command can leave more resources than the id it prints, or if `create` might be
interrupted before the id is saved. For example, with a hypothetical resource tool:

```toml
[[command]]
name = "cache"
create = ["resource", "make", "bp.pod={{pod.id}}", "bp.command=cache", "bp.attempt={{gc.attempt}}"]
gc = ["resource", "list-tsv", "bp.pod={{pod.id}}", "bp.command=cache", "bp.attempt={{gc.attempt}}"]
destroy = ["resource", "remove-if-present", "{{command.cache.stdout}}"]
```

- Use `output = "stdout"`. A successful `create` must print one full id matching
  `[A-Za-z0-9][A-Za-z0-9_.-]{0,127}`, optionally followed by LF or CRLF. Use its variable exactly once
  as a separate argument of `destroy`, not the program name. Use single-line arguments without NULs.
- Bind each resource to all three labels. `{{gc.attempt}}` is a random 32-digit lowercase hex value
  saved before `create` starts and reused on every recovery attempt. Include it without a filter in
  an argument of both `create` and `gc`, not as the program. Neither the worktree path nor the command
  name distinguishes two machines or two homes sharing a provider.
- The query must print **actual values read from each resource**, not copies of its filters. Use four
  fields separated by literal tabs: `bp.pod` value, `bp.command` value, `bp.attempt` value, full id.
  Return all matches as UTF-8 lines (LF or CRLF), no header, diagnostics or duplicates. No matches means
  zero bytes and exit 0 unless confirming completion below. A mismatched label, malformed row,
  nonzero exit, more than 64 KiB of stdout or
  a timeout (30 seconds, including waiting for stdout to close) rejects the whole result. The query
  must not leave background processes: timing out the query does not terminate arbitrary descendants.
- `branchpod gc` uses the saved query and `destroy` in the branchpod home, **not** the current config.
  It suppresses output from both programs and runs `destroy` once per distinct id in the union of query
  results and unfinished ids (at most 256), including the original successful id even if not listed.
  Use a trusted executable and stable account. Ids must be immutable and never reused. `destroy` must
  match only the exact id, never a prefix, and succeed if already absent. Branchpod cannot check these
  guarantees or whether the tool reports the labels truthfully.
- A failed `create` does not supply a trusted id, even if it printed one. If it may have created something,
  `down` leaves the command for [label recovery](commands.md#garbage-collection). After a successful
  `create`, ordinary `down` still runs only the saved `destroy`: design it to clean up the entire resource
  in that case. No label search follows a completed teardown.

#### Interrupted creation

`create` must finish all work synchronously, including on failure. If branchpod recorded its exit
code (even nonzero), no confirmation is required. If it could not start, there is nothing to query.
If `up` dies, `create` may still be running. Neither an empty result nor any number of matches proves
it has finished. Without a recorded exit code, including after a signal or a wait error, the query
must confirm completion **after** listing all matches. Append one final row with five tab-separated
fields: the same pod, command and attempt, an **empty** id, and the literal `!complete`:

```text
POD<TAB>COMMAND<TAB>ATTEMPT<TAB><TAB>!complete
```

This is a provider assertion, never a resource id. Reject tabs and line breaks in provider fields;
never translate an id into this row. The provider should check a durable completion record for the
attempt **before** listing resources, so the list cannot predate the final creation. If in doubt,
omit the row. `gc` then reports `left` and deletes nothing for this command.

The query receives the saved attempt in its arguments even if `up` died before spawning `create`.
Expose that identifier in the provider's own inspection tools. If the completion record is missing,
verify that no creator or queued work can still produce resources for that attempt. Only then mark
that exact attempt finished at the provider and repeat `branchpod gc`. Absence of a record is not
proof. Do not edit the ledger or blindly append a confirmation to the query.

### `[readiness]`

An optional command to run once before starting services and once before each [exec](commands.md#exec)
program, for example to flush a file sync:

```toml
[readiness]
run = ["sync-tool", "flush", "{{pod.id}}"]
timeout_seconds = 30
```

Both keys are required. `run` is an argument array, without a shell, run at the worktree root.
`timeout_seconds` is a positive integer. Exit with zero to proceed. The hook must be safe to repeat and
must not start background work: `branchpod` terminates the remaining process group (Windows: Job Object)
even on success. A process that leaves the group on Unix is outside its reach.

There is no input. Standard output is discarded. On failure the message can include the tail of standard
error, so do not print secrets there. The hook is not a resource and has no `destroy`.

### `[[service]]`

A long-running process. All services of a pod run under one supervisor process, which `up` starts.

| Key | Type | Default | |
|---|---|---|---|
| `name` | string | required | Unique among services. |
| `run` | array of strings | required | Program and arguments, found and run as those of a command. |
| `cwd` | string | the root | Working directory, relative to the root of the worktree. Same rules as a file path: not a template, stays inside. It must exist when the service starts. Use `/`. |
| `env` | table of strings | `{}` | Added to the environment of `up`. Variables are substituted in the values. Not recorded. |

`up` returns once the process exists, not once it is ready. A service that exits is not restarted until the next `up`;
`status` shows it. Standard input is closed; stdout and stderr go to one log, shown by `branchpod logs <name>`, which keeps about 30 MB.

`down` stops a service with what it started. On Windows that is the whole process tree, at once. On macOS and Linux
it is the process group, with `SIGTERM`, then `SIGKILL` after 10 seconds: a process that left the group (`setsid`)
survives.

### `[plugin.<name>]`

Runs the program `bp-<name>` from `PATH` at the end of `up`, `down` and `gc`, with what they did to the pod on its
stdin. How to write one: [Plugins](plugins.md). Only in `branchpod.local.toml`; in the project file it is an error. The table
may be empty:

```toml
[plugin.notify]

[plugin.chat]
timeout_seconds = 20
```

| Key | Type | Default | |
|---|---|---|---|
| `timeout_seconds` | integer | `5` | From 1 to 60. After that the plugin is stopped. |

Whatever else is called `bp-...` on `PATH` is not run. Changing plugins never requires `down`, but run `up` again: it
records them for `down` and `gc`, which do not read the configuration.

## Variables

| Variable | Value |
|---|---|
| `{{pod.id}}` | Identifier of the pod: `<directory name>-<hash of the path>`, only `a-z`, `0-9` and `-`. |
| `{{worktree}}` | Absolute path of the worktree. |
| `{{main}}` | Absolute path of the main checkout. |
| `{{branch}}` | Name of the branch checked out at `up`. |
| `{{port.<name>}}` | The port. |
| `{{command.<name>.stdout}}` | Output of an earlier command. |
| `{{command.<name>.file}}` | File with the output of an earlier command that has `output = "file"`. |

Spaces inside the braces are allowed. A reference to an unknown name is an error, never an empty string, and so is
one to a name without a value: `branch` on a detached HEAD, `main` without a main checkout, a path that is not
UTF-8. A value is not substituted again.

| Where | Available |
|---|---|
| template text, `replace.with` | built-in variables, ports |
| `command.create`, `command.gc` | built-in variables, ports, earlier command outputs; also `gc.attempt` with a label query |
| `command.start`, `command.destroy` | built-in variables, ports, earlier command outputs and its own output |
| `readiness.run`, `service.run`, values of `service.env` | built-in variables, ports, the output of all commands |

Nowhere else: not in names, paths, `cwd`, `find` or the keys of `env`.

### Filters

`{{name | filter}}`, applied from left to right:

| Filter | Result |
|---|---|
| `json` | Escaped for use **inside** a JSON string. It adds no quotes: `"{{worktree \| json}}/src"`. |
| `slash` | A Windows path with `/`: `C:/work/feature`. Changes nothing on macOS and Linux. A path that starts with `\\?\` is an error, except on a network share (`\\?\UNC\server\share` becomes `//server/share`). |

Combined, `slash` comes first: `{{worktree | slash | json}}`. An unknown filter is an error.

### A literal `{{`

Write `{{{{` for a literal `{{`, in arguments and templates. `}}` outside a reference needs no escape.

| Written | Rendered |
|---|---|
| `{{{{.Config.Image}}` | `{{.Config.Image}}` |
| `{{{{{{port.web}}}}` | `{{8001}}` |
| `{"a":{"b":{}}}` | unchanged |

For a file full of `{{ }}` (Vue, Blade), set `vars = false` and use `replace`.

## Order

`up` creates ports, files, commands and services, in this order; within a kind in the order of the config, ports by
name. So a template can use a port but not the output of a command, and a command can use a file.

Before anything is created, the whole config is checked with stand-in values for ports and command output. What only
shows during creation fails midway: a command that fails, a program that is not found, a missing `cwd`. Then nothing
is rolled back; what was created is recorded, and `down` removes it.

`down` stops services, then the supervisor, removes linked files, and then the rest in reverse order. A failed step
does not stop the others.

## Errors

| Message contains | Cause |
|---|---|
| `no configuration: neither ... nor ... exists` | There is no `branchpod.toml` in the worktree and no `branchpod.local.toml` in the main checkout. |
| `is the whole configuration here ... so it must set` | There is only a local file, and it has no `version`. |
| `no branchpod.toml in` | No main checkout, so only the project file counts, and it is missing. |
| `did not contain valid UTF-8` | The configuration file is not UTF-8 (`>` in PowerShell 5.1 writes UTF-16). |
| `unsupported config version` | `version` is not `1`. |
| `unknown field` | A misspelt key, or one that this build does not know. |
| `path must be relative`, `path must not contain` | A path that could leave the worktree or the main checkout. |
| `is listed twice`, `is defined twice` | Two rules for one destination, or two commands or services with one name. |
| `source ... does not exist` | Missing in the main checkout. Set `optional = true` if it may be. |
| `already exists; branchpod does not overwrite` | The destination is there: committed to git, or created by another tool. |
| `there is no main checkout` | A file rule or `{{main}}` in a bare repository or with a separate git dir. |
| `is the main checkout` | `up` ran there with file rules. Run it in a linked worktree. |
| `is not UTF-8 text` | The source of a template is not UTF-8. |
| `replace rule ... matches nothing` | The source no longer contains the text of `find`. |
| `unknown variable` | Misspelt, or not available in this place. With a hint at `{{{{` it is probably another tool's template. |
| `variable ... is not available` | A known name without a value here; the message says why. |
| `unknown filter`, `empty filter` | Only `json` and `slash` exist. |
| `unterminated` | `{{` without `}}`. |
| `spans several lines or contains a NUL character` | A value used in `destroy` that is more than an id. |
| `printed nothing`, `printed several lines` | Output that `destroy` needs, or that goes to a file, cannot be used. |
| `output is not valid UTF-8` | Output of a command without `output = "file"`. |
| `no free port` | Every port of the range is taken. |
| `program not found` | Not on `PATH`; on Windows, as an `.exe`, `.com`, `.bat` or `.cmd`. |
| `the config has changed since pod` | The pod is there, created from another configuration. Run `down`, then `up`; `down` deletes edited copies and whatever the commands created. |
| `already has resources recorded` | The pod is there and cannot be [brought up again](commands.md#up-again); the message says why: run `down` first. If the worktree is a new one at a path used before, `down` leaves its files and directories alone, with [exceptions](limitations.md#tearing-down). |
| `looks like an unexpanded variable` | The caller passed `%NAME%` or `$NAME` as the path. |

All of them exit with code 1. The other codes are in the [command reference](commands.md).
