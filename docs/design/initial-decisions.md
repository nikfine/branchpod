# Initial design decisions

Captured from the design discussion that started the project (2026-11-22/23). The implementation plan is
written separately; this file records what was decided and why.

## Problem

The predecessor was a project-specific PowerShell script that started a per-worktree instance
(container + dev server). Its defects drove the requirements:

1. Git-ignored files from the main checkout were not carried over, except for a hard-coded list.
2. Teardown left resources behind: anonymous container volumes (`docker rm -f` without `-v`), dev-server
   processes found by terminal title only, nothing cleaned when the worktree was already deleted,
   ports re-derived from a branch hash on every run.
3. Half of the script was workarounds for the shell itself (encodings, stderr handling).

Lessons from running it on Windows, which the new tool must handle by design:

- Callers may run `bp` from `cmd.exe` with an OEM console code page: never decode child output with the
  console encoding, keep paths as OS strings, and treat non-ASCII paths as the normal case.
- Hook runners may pass placeholders unexpanded (`%VAR%` or `$VAR` literally): detect and reject them
  instead of treating them as paths.
- An IDE may start its session in a fresh worktree *before* calling the setup hook, so files provisioned by
  `bp up` can arrive after tools have already read their config.
- Hook output is often invisible: `bp` keeps its own log of every run.

## Scope

**In scope**

- Provision and tear down everything a worktree needs; the worktree itself may be created by any tool.
- Cross-platform: Windows, macOS, Linux.
- Anything is a configurable command: dev server (vite, bun, ...), container runtime (Docker, Podman, none),
  file sync (Mutagen), database.
- Clean only what `bp` created ("what we created is what we wipe"). The one explicit exception is `bp prune`, below.
- Background services under a `bp` supervisor; logs to files, `bp logs -f`.
- Config: a project file committed to git plus a user file layered on top (ports, paths).
- Open source from day one: MIT OR Apache-2.0.

**Out of scope**

- Creating worktrees as a feature to compete on (Orca, worktrunk, gtr, grove-wt already do it).
- Cleaning foreign resources: global prune, unused images of other projects, `gc --deep`.
- Compacting Docker Desktop disk images (vhdx / raw).
- A database per worktree in v1: one shared database for all worktrees (machine resources).

## Core model: resources

| Kind | Create | Destroy | Example |
|---|---|---|---|
| `git` | `git worktree add` (optional thin wrapper) | unlink links, then `git worktree remove`, `prune` | the worktree |
| `file` | copy / reflink / link / template | delete, edited or not; links removed **as links** | `.env`, `node_modules` |
| `port` | allocate from a range, verify by binding | release in the registry | web, dev server |
| `command` | `create` command, stdout captured into a variable or a file; `start` later | `destroy` with those variables, `gc` query | container, volume, sync session |
| `service` | long-running process under the supervisor | the whole process tree dies | dev server |

Rules:

- **Write-ahead ledger** stored in the user data dir (not inside the worktree): intent is written before a
  resource is created, its id after. Partial creation is visible to teardown.
- **Teardown** runs in reverse order, every step idempotent; errors are collected, not fatal; leftovers go to
  `gc`.
- **Order matters on Windows:** stop processes before deleting files (locks); remove links before any
  recursive delete so it never follows a junction into the main checkout.
- **`gc` is a primary path, not a fallback:** a worktree removed behind our back (IDE auto-cleanup,
  `git worktree remove`) is a normal situation. `gc` matches ledgers without worktrees, recorded process
  groups (pid + start time against pid reuse), unused registry ports, and user-defined `gc` queries
  (labels).
- **Labels everywhere** (`bp.pod=<id>`) on containers, volumes, networks, sync sessions — `gc` finds
  leftovers without individual resource ids in the ledger, **not** without a trusted command plan.
  Also require `bp.command=<name>` and `bp.attempt=<random>`: two hosts or homes can share the
  same path-derived pod id, command name and resource provider.

## Teardown (`bp down`)

- Driven by the ledger alone: the pod is found by its recorded worktree path, commands are undone in the
  worktree root while it exists and in the `bp` home otherwise (not the pod's state directory: a daemon
  started by `destroy` would keep it as its working directory). A path given for a deleted worktree is
  matched in canonical form (deepest existing ancestor canonicalized, `..` resolved), so `..`, 8.3 names
  and `/var` vs `/private/var` still find the pod.
- A path given to `down`, `status` or `logs` is the root of a worktree, and git is not asked about it: what
  `git worktree remove` left behind may be in no repository, in a broken one, or in the main checkout, whose
  pod must not be taken for its own. Without a path it is the worktree around the current directory.
- A path inside a worktree that has a pod, with no `.git` in between, is an error, not "no pod": `up` takes it
  for that worktree, so a hook that passes it to both would leave everything running. The message does not
  suggest `down` of that worktree. The price: a repeated `down` of what is left, without its `.git`, inside a
  main checkout that has a pod fails with `1`.
- Every resource that is not destroyed is visited, pending and failed ones included. Each outcome is
  recorded (`destroyed`, or `failed` with the error and the data kept for the next attempt); a failure
  never stops the other steps.
- A command without `destroy` is recorded as `destroyed`, too, and is no leftover: most of them only capture
  output. `down` calls it `nothing to undo`, so that a forgotten `destroy` does not look like a teardown. No
  warning at `up`: `bp` cannot tell the two apart.
- Order: the reverse of creation, except that services stop first, then their supervisor, and file
  links are removed before anything else.
- Exit code: `0` nothing is left, `3` resources are left behind (run it again once the cause is fixed),
  `1` teardown could not run (the ledger cannot be read). `2` stays with usage errors.
- Once nothing is left, the pod's state directory is removed too (`pod.json` last, so an interruption
  leaves a pod with nothing to tear down); its lock file is kept. Files with command output
  (`output = "file"`) go with it and not earlier: after an exit with code `3` a `destroy` that reads one
  runs again.
- The ledger is not removed but moved to `history/<pod id>-<time, Unix ms>.jsonl` in the `bp` home, never onto
  another file: how long each resource took and what failed is in it, and would be lost with the pod. It is
  moved right before `pod.json` goes; if that fails, the pod stays and the exit code is `3`, as for any state
  that cannot be removed. An empty one is not kept. Nothing looks for pods in the history, and nothing cleans
  it up: a retention policy is deferred, not part of collecting missing worktrees. On Unix the file
  has mode 0600, in a directory with mode 0700; on Windows both inherit the permissions of the `bp` home.
- **Why not a run log for that.** A log of every invocation (#9) tells more: runs refused before the first
  resource, `start` of commands. It is also much more to build, and the ledger has the times already.
- Known limitation of ledger-only cleanup: a resource that cannot be undone from the ledger (a command whose
  `destroy` needs output that is not known or cannot be used, see "A `create` that fails", kinds without teardown yet)
  keeps `bp down` at exit code `3`;
  there is no way to forget it. For the command `down` says so, and advises a worktree at another path instead of
  another `down`.

### Garbage collection (`bp gc`)

- Scan one home, not a repository. Only the recorded root being absent counts, not a missing `.git` or
  mark. Check the directory name against the recorded id and the id computed from the absolute recorded
  path. Reject a linked `pods` directory and report a ledger without `pod.json` under lock.
  Recheck the metadata and absence under the nonblocking pod lock; skip busy or changed pods.
- Only `NotFound` with an accessible immediate parent at its canonical path qualifies. A missing parent
  might be an offline drive. This deliberately misses whole trees removed together. A volume unmounted
  over a still accessible parent, or a worktree moved away, cannot be told from deletion.
- Use the same teardown as `down`, including the supervisor access check, ledger outcomes and history.
  The lock excludes other `bp` writers, not external recreation of the path. So no file, link, trash or
  mark inside the missing root is touched, even if it comes back. Always run recorded `destroy` in the
  `bp` home; what those commands do with their recorded arguments is up to the configuration.
- Linux and macOS also check services of existing pods under the pod lock. Recheck metadata and the
  original worktree mark; skip unfinished teardown. Require proof the recorded supervisor exited
  (pid and start token), never just a failed connection. Apply the strict receipt checks below even
  to committed identities. A leaderless process group without a verified scope is not a target.
  When a service is known gone, write a fresh `Intent` with only its plan, not a process, boot,
  scope or receipt. This leaves it pending (and health degraded) even if `up` starts a new supervisor
  and is interrupted before starting the service. Further sweeps skip that plan. `Destroyed` remains
  a teardown result: `up` must not resume a partially torn-down pod even if `down` could not write
  its unfinished flag. On a ledger write error, report the failed service and earlier results, then
  stop processing that ledger until the next run.
  Windows Job Objects already cover supervisor exit. Report the separate pass in `service_gc`.
- After recorded teardown, sweep the port registry. A registration is orphaned only when the entire
  `pods/<id>` entry is missing under an accessible, unlinked `pods` directory. Even an empty pod
  directory counts as present. Neither a missing ledger entry nor an idle socket proves absence.
- Snapshot registrations under the registry lock and drop it before trying each absent owner's pod
  lock. With the pod lock held, lock the registry again, recheck absence and release only unchanged
  `(port, pod, name)` triples. The sweep never repairs a damaged registry or rewrites a linked or
  incompatible one. This does not change teardown of recorded port resources.
- Skip busy pods successfully. Collect independent failures: `1` if any check, start or registry sweep failed,
  otherwise `3` for leftovers, `0` otherwise.

#### Command label queries

- Opt in with `[[command]].gc`. Record the rendered query and `destroy` with one separate id slot
  in the intent before `create`. Bind the plan to the pod id, command name and 128 OS-random bits
  (`gc.attempt`) required in both `create` and the query. Never regenerate them during recovery.
  Global collection cannot safely pick a project or read a fresh config. Existing records without
  a plan get no query. This is not a sweep after a successful `down`.
- Entries carrying this plan use ledger v2, starting with the intent. A v1 client must refuse the
  ledger rather than ignore pending ids and finish a partial teardown. Other entries still use v1.
- An interrupted `up` can leave a running creator. Unless its ordinary exit was recorded, require a
  provider completion row for this attempt even for a nonempty answer. The provider must establish
  completion before taking the snapshot. No grace period or observation of a missing resource can
  close the race. A failed spawn is distinct: no query or destroy is needed.
- At the ordinary command step of missing-root teardown, query once from the home. Validate the entire
  [TSV result](../config.md#command-label-queries) against all three labels before any
  deletion for this command. The trusted provider assigns and reads the real labels, returns full,
  immutable, non-reusable ids and deletes by exact id. `bp` cannot verify these properties by inspecting
  tool-specific arguments. Saved argv do not freeze the executable, environment or provider account.
- Take the union with ids still pending, initially the verified single id from a successful `create`.
  Never treat a failed program's stdout as an id for these commands. Checkpoint pending ids with `Moved`
  before deleting and after each success. Stop the batch on failure; retry the query, not completed ids
  from the original `create`. An interruption before a checkpoint can repeat a call, so deletion must be
  idempotent. One command still gives one teardown step, not a second pass or a new JSON result type.
- Explicit `down` never queries. After a successful create it uses the usual recorded `destroy`. If
  creation may have run without a reliable id, or label collection has begun, retain the plan and report
  `left` instead of assuming there is nothing to undo. A program that never started made nothing.

### Files that are in use

On Windows a directory cannot be removed while a process has a file open inside it or its working
directory there; teardown must never stop halfway through such a directory.

- A copied directory is renamed to a trash name next to it (`<name>.bp-trash-<unique>`, same volume)
  and deleted from there. On Windows the rename fails while anything inside is in use — an open file, even
  one opened with `FILE_SHARE_DELETE`, or a process's working directory — and then nothing has been
  touched. The trash name is chosen and recorded in the ledger (`moved`) before the rename, so every
  interruption is finished by the next run: a leftover trash is deleted, a remaining directory is moved to
  the recorded name. Single files and links are removed in one operation.
- Removal and the rename retry with backoff on the transient sharing errors (a scanner or indexer holds a
  file for a moment).
- A lock that persists is reported with the processes holding it when the OS can tell: on Windows the
  Restart Manager (`RmGetList`) over the files of the path. It does not report a process whose only tie
  is its working directory (checked by hand); the report then still says that the path is in use. On
  Unix open files do not block removal and nothing is reported.

## Dead worktree directories (`bp prune`)

- An IDE or Git can leave a directory behind, for example when all that remains is a junction into
  the main checkout. There is no ledger to tear down. Only `prune` may remove such a directory, only
  one named by the caller, only with `--yes`. No call from `up`, `down` or `gc`, no containers or
  caches, no batch delete. `--scan` looks one level down and only reports candidates.
- Evidence is either an ordinary `.git` file pointing to a missing `.git/worktrees/<name>` in a
  verified, accessible repository, or at least one symlink or junction at any depth and otherwise
  only directories. The latter is not proof of Git ownership: an unrelated collection of links looks
  the same. This is why the caller must select the directory. An empty tree alone is not evidence.
- `--force` waives missing evidence only. It never authorizes an ambiguous `.git`, a live gitdir,
  a main checkout, a registered worktree, nested repositories, Git administrative directories or
  paths within them, a pod, a link as the root, a filesystem root, the current or home directory
  or an ancestor of either, or the branchpod state directory. A stale pod needs `down` first.
- Git has no global registry. Check `git worktree list` in every repository enclosing the working
  directory or the candidate's parent, and in the repository identified by the gitfile. Independently
  enumerate the registrations and check their backlinks: Git can silently skip unreadable entries. Without
  a gitfile a registration in another repository is invisible. Run from the owning repository.
  Do not run `git worktree prune`: it would act on unrelated registrations, while the entry that
  supplied evidence is already absent.
- Do not cross Unix mounts, even with `--force`. Check before descent and again in trash. On Linux
  require mount IDs from `statx` (device numbers miss bind mounts); on macOS compare mount paths
  from `statfs`. If the mount cannot be determined, refuse removal.
- For removal take the pod lock for the canonical path, check again, rename into a fresh sibling
  trash directory, verify directory identity and recheck the original location and evidence. Do
  not resume automatically or overwrite a reused path; report the trash on failure. As in teardown,
  retry sharing errors and report holders. A dead gitfile or a forced ordinary tree permits deleting
  all contents. For links alone, even with `--force`, move each link aside, check it again, unlink
  it and remove directories only while empty. An unexpected file stops removal and survives.
  This is not a transaction: some links may already be gone. The lock coordinates `bp` at that
  path, not Git or other writers; the caller must control the parent and not race other changes.

## Process supervision

One supervisor process per worktree, no global daemon; control over a local socket / named pipe.

- **Start.** `bp up` starts it after the commands, only when the config has services, as the hidden
  `bp supervise <endpoint>` of the same binary, detached from the caller: its own session (Unix); no
  console window, its own process group and, when the caller's Job Object allows it, outside that job
  (Windows; "The caller's Job Object" below is about when it does not). `bp`'s
  standard handles are not inherited: an IDE hook waiting for the end of `bp`'s output must not wait for
  the supervisor. On Windows nothing else is either: the supervisor gets NUL, the readiness pipe and its log,
  as an explicit list (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), because some callers (`cmd` with redirections,
  PowerShell) leave `bp` one more inheritable handle to their output. If that list cannot be applied, the
  start fails. On Unix a descriptor above 2 that the caller left open for `bp` is still inherited (#80). Its
  working directory is the `bp` home, never the worktree or the pod directory, which Windows could then not
  remove.
- **Starting it on Windows** takes a `CreateProcessW` of our own: stable `std` has no handle list, and its
  `CommandExt::inherit_handles` (announced for Rust 1.101) is all or nothing, while redirected standard
  handles need inheritance on. What speaks against it for services (below) does not count here: the program
  is `bp` itself, by absolute path, with two arguments and our own environment, so there is no program lookup
  or environment block to replace, only quoting. Rejected: finding all handles of `bp` and clearing their
  inherit flag first. That changes the state of the whole process and races with other threads that open
  handles or start processes; the list is exact.
- **Readiness.** The supervisor prints one line once it listens (or why it cannot) and `bp up` reads it.
  No time limit: if the supervisor dies first, the pipe closes and `up` fails.
- **Control.** One JSON line per request and per answer, one connection per request, versioned:
  `start` (a service fully rendered by `bp up`, so the supervisor needs no config), `stop`, `status`,
  `shutdown`. The protocol is internal; the public contract stays `--json` and events. Unix: a socket
  in a directory only the user can enter (`$XDG_RUNTIME_DIR/branchpod`, else `<temp>/branchpod-<uid>`):
  socket paths are limited to about 104 bytes, more than a data directory path leaves. Windows: a named
  pipe created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, rejecting remote clients, with an explicit DACL for
  the current user and SYSTEM only (the default one lets everyone open it for reading) and a spare
  instance always open; clients connect at identification level only. Endpoints carry a random part
  and are recorded in the ledger. The supervisor serves one request at a time and gives up on a client
  that sends nothing for 10 s. Clients have no time limit for the answer: a supervisor that listens but
  hangs keeps `bp down` waiting, like any other step. The exception is `bp status` (see there).
- **Ledger.** The supervisor never writes the ledger: it reports, and `bp up` / `bp down` record under
  the pod lock, so the ledger keeps a single writer. The supervisor is a resource of its own
  (`supervisor`: endpoint, pid + start time); each service records its pid + start time. The start
  time is the OS's own token (Linux `/proc/<pid>/stat` field 22, macOS `proc_pidinfo`, Windows
  `GetProcessTimes`), not wall-clock time; a pid with another start time is another process.
- **Exits** are noted when they happen, by a thread per service that waits without collecting the status
  (macOS: `kqueue` with `EVFILT_PROC` / `NOTE_EXIT`; other Unix and the fallback if registration loses
  to exit or the queue fails: `waitid` with `WNOWAIT`; Windows: a handle of its own). The serving thread collects it
  when asked, as it also does when stopping, so the two do not race, and on Unix the pid stays taken until
  then. Rejected: waiting and collecting in that thread, which races with `killpg`; polling. The status is
  data (`{"code": 1}`, `{"signal": 9}`), not the platform's text. The supervisor resets an ignored `SIGCHLD`,
  which it may inherit: the system would reap the services and their status would be lost. The protocol stays at version 1: a `bp`
  that refused older supervisors could not take their pods down. Their text is read as "exited".
- **Services** are not restarted but by `bp up`; one that exits keeps its status until it is stopped. Their output goes
  to files through the supervisor, see "Service logs". The environment is passed to the supervisor but
  not recorded (it may hold secrets).
- **Stop.** `bp down` asks the supervisor to stop each service, then to shut down, and waits for it to
  exit (killing it after 10 s). A stopped service gets `SIGTERM` to its group and 10 s before `SIGKILL`
  (Unix); on Windows its job is terminated at once, and 10 s is the limit for all of it to be gone.
  When nothing listens on the supervisor's endpoint (or the channel breaks, as it does when the
  supervisor is being killed, and its recorded process is gone), a service's tree is stopped by its recorded leader: on Unix
  `killpg(pid)` unless the pid now belongs to another process (a pid is not reused while a group with
  that id exists, so a group whose leader is gone is still ours). That holds within one boot of the system only,
  so a service also records the id of the boot (Linux `boot_id`, macOS `kern.bootsessionuuid`), and after a
  reboot none of its processes are looked for: the group with its id may be anybody's. Windows needs no such
  id, as a creation time is not repeated. Records without it (older versions) are treated as of this boot.
  For a service that never reported its pid, `down` uses the Linux or macOS receipt below if requested; without
  one it has only the supervisor to ask and considers the service gone with it.
  A legacy start without a receipt can leave surviving descendants that `down` cannot find.
- **Access denied.** A sandbox, or being another user, can keep a client from connecting. That says nothing about the
  supervisor, and its process may be out of sight as well, so it is never taken for gone, whatever its process looks
  like. `bp down` asks for the status first and stops there, with nothing destroyed or recorded: before, it left the
  services and went on to the containers and files they use. `bp up` refuses, `bp status` says `unresponsive`, and
  all three say to run the command elsewhere. No advice to take the pod down comes from it.
- Windows: Job Objects, see "Services on Windows".
- Linux: each service starts a session and process group of its own (`setsid`). Before `exec` it asks for
  `SIGKILL` on the death of its parent **thread** (`PR_SET_PDEATHSIG`). The supervisor therefore spawns it
  on the thread that serves requests, never on a short-lived worker. After setting the signal the child
  checks its parent against the supervisor pid from before `fork`: if the supervisor died before the signal
  was set, no signal would come. Failure of any of these steps fails the start.
  - Only the direct child gets the signal. `fork` clears the setting; a privileged `exec` or a change of
    credentials can clear it too. The service itself can change it. Even in a scope, descendants may
    survive until `down`, `gc` or a restart by `up`.
  - **One optional user scope per start.** On cgroup v2 use the local systemd user manager directly
    (`StartTransientUnit`, `PIDFDs`), through dynamically loaded `libsystemd.so.0`. No systemd build or
    runtime requirement. This replaces the planned `systemd-run --user --scope` wrapper: it would make
    the program that `spawn` successfully executed the wrapper, not the configured command. Its own
    environment handling and a second program lookup would also be observable.
  - The supervisor still forks once on its serving thread. After `setsid` and `prctl`, the child waits
    at the same gate as on macOS. A helper opens a pidfd, not a bare PID that a delayed request could
    resolve to another process. Wait for actual membership in the named scope in `/proc` before allowing
    exec: the job reply is not confirmation. The original command keeps its PID, arguments, environment,
    working directory, output pipes and synchronous exec errors.
  - Missing prerequisites (including the library, user manager or pidfd support) or explicit rejection
    of the unsupported property leave that same child in its own process group without a scope. Never
    retry a start. An ambiguous request, missing confirmation or receipt failure denies exec. Calls have
    a two-second method timeout; allow two seconds for the move. An empty transient scope is collected,
    including on failure.
  - The attempt nonce names the scope. Save its name token, cgroup path and `InvocationID` in the receipt
    before releasing the child and in the committed service record afterwards. Stop a scope explicitly:
    there is no main PID whose death ends it. Check the unit name and address `Stop` by invocation ID
    itself so a reused name cannot redirect it. Allow systemd ten seconds before it escalates, wait up to
    twelve seconds for the invocation to disappear and check that its cgroup is empty or gone. A lost
    manager, ambiguous identity or populated group is not a clean stop. Descendants that start another
    session stay covered; processes moved out of the cgroup are not. Without scopes the process group
    rules above still apply, including for old records.
- **macOS (#16).** Each service leads its own process group. A queue observes exits, but cannot stop
  a group when the supervisor itself is killed.
- **Linux and macOS: interrupted starts.** Even before `up` receives the answer a start must be
  recoverable. The intent records a numeric nonce and the supervisor's pid, start token and boot id.
  Resolve the receipt name from that nonce in the current pod directory: a former path to the same
  home may no longer work after the worktree is removed. Protocol v1 adds `start_gated`
  with the required receipt path: an old supervisor must reject it before spawning, not ignore an extra field
  on `start`. No retry with `start`; new supervisors still accept it from old clients without this guarantee.
  - After fork and before exec the child sends its pid over a private socket pair. A supervisor thread
    writes pid, start token and boot id atomically and durably to the receipt before permitting exec.
    No permission (including EOF) means no service. The supervisor still never writes the ledger.
    `up` may discard the receipt only after syncing the service identity to the ledger.
  - With only the intent, `down` and a restart by `up` consult the receipt only after the original
    supervisor answers `stop` (serialized after the start) or is known to have exited. A missing socket,
    an unreadable process or a replacement supervisor is not proof: leave the service for a retry.
    Only then does a missing receipt mean no permission.
    A different boot rules out survivors. A recorded scope uses the invocation check above, with or
    without its leader. Otherwise check the leader's pid, start token and group before
    each signal, including escalation. These checks and `killpg` are not atomic. If the group exists but
    ownership cannot be proved (including a missing leader), leave it and the receipt for a retry rather
    than signal by number alone. This narrower rule does not change stops by committed identity above.
    `gc` for a missing worktree uses the same teardown. For an existing worktree it always uses the
    narrower rule, including for services with a committed identity.
- Known limitation: while a supervisor runs, Windows keeps the `bp` executable in use, so replacing it
  in place (an upgrade) may fail until the pods with services are down.

### Service logs

- **Files.** `pods/<id>/logs/service-<name>.log` (recorded in the ledger) and the segments rotated away
  from it, `service-<name>.log.<seq>`. Bytes as the service wrote them, never decoded; on Unix readable
  by the owner only. The prefix keeps a service named `supervisor` away from `supervisor.log`. They are
  removed with the pod's state by a clean `bp down`.
- **Writing.** stdout and stderr of a service are one pipe, so their order is kept. A thread of the
  supervisor moves it into the file. Before, the service inherited a handle to the file, so that output
  kept flowing if the supervisor died; that was given up because such a file cannot be rotated on Windows.
  With an append-only handle programs based on MSYS (Git Bash) write nothing at all (#72), and behind any
  other handle truncation leaves the service writing at its old offset, after a gap of NUL bytes. Copying
  and truncating also loses what is written in between.
- **Rotation.** At 10 MB the live file is renamed to the next segment; two segments are kept. Constants, not
  configuration. If it cannot be renamed (on Windows, somebody has it open without sharing deletion), it is
  tried again after every further 1 MB; at 50 MB the live file is emptied, as the newest output is worth
  more than the oldest. Output that cannot be written (a full disk) is dropped. Such problems are reported
  in `supervisor.log`, at most once a minute per service; how much was dropped is added once writing works
  again, as `supervisor.log` is usually on the same full disk. The log itself does not show the gap.
- **The price.** On Unix a process that outlives the supervisor fails at its next write (`SIGPIPE` / `EPIPE`),
  and can live on while it writes nothing. Known limitation: a supervisor that
  is stopped (not killed) blocks a service once the pipe is full. A program that writes to pipes
  asynchronously can lose its last output when it exits abruptly, which it would not with a file
  ([Node.js on POSIX](https://nodejs.org/api/process.html#a-note-on-process-io)).
- **Stopping** does not wait for the end of the pipe, which a process that left the service's tree can hold
  open: `stop` and `shutdown` give the last output 500 ms, once per request.
- **`bp logs`** opens the files for a moment only and locks none of them, so a reader cannot affect the
  service. With `-f` it ends with exit code `0` when the service is gone and its log read to the end, or
  when the pod is torn down; a process left behind that still writes is mentioned, not waited for. Known
  limitation: a clean `bp down` removes the log, so a follower can miss what was written in its last
  200 ms.
- **Waiting for a start.** While `bp up` runs, `bp logs -f` waits for a service that is not recorded yet or
  not started yet, and says so; a misspelled name is noticed only when `up` ends. Whether `up` runs is told
  by the pod lock (and its holder being neither `down` nor `gc`), and only for such a service: a busy lock is not
  touched, a free one is held for a moment (shared), in which a starting `up` / `down` reports that it
  waits, and goes on.
- **Without a name** `bp logs` means the only service; several are an error that lists them. One record proves
  nothing while `bp up` runs, so `-f` waits for the end of `up` or for a second record, and without `-f` a line
  on stderr says that `up` is running. For this the pod lock is looked at even if the service has started.

### Services on Windows

- **Two levels of Job Objects**, all with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The supervisor puts itself
  into a job of its own before it listens; every service gets a job nested in it. Only the supervisor has
  handles to them, not inherited, so when it ends, killed or not, the system closes them and kills the
  trees. Nested jobs need Windows 8 / Server 2012, below our floor
  ([nested jobs](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs)). That the handle
  of a killed process counts as closed is not spelled out there; the tests check it.
- **No gap at the start.** A service is created suspended, put into its job and then resumed. It is born in
  the supervisor's job, so a supervisor killed in between takes it along. `std` gives no stable handle to
  the main thread: it is found in a thread snapshot (Toolhelp). Rejected: calling `CreateProcessW` ourselves
  with `PROC_THREAD_ATTRIBUTE_JOB_LIST` (it would replace the program lookup and argument quoting of `std`).
  If the service cannot be put into its job it is killed and the start fails.
- **Stop** terminates the service's job (there is no request to exit first) and waits for every process that
  was in it, also when the service process itself exited before. The job's count of active processes alone
  is not enough: it can reach zero before the processes are gone and their files free. What has not exited
  after 10 s is an error: the service stays recorded and the pod is not clean.
- **`bp down` without a supervisor.** The trees are already being killed, but not necessarily gone. `down`
  waits for the recorded leader; a leader that refuses to be terminated ("access denied", as a process
  being terminated does) counts as gone only once it has exited. The rest of the tree is not recorded: the
  retries of file removal cover the moment it takes.
- **The caller's Job Object.** A supervisor that stays in a job that kills it on close dies with the IDE hook
  that ran `bp up`, after the pod was reported as up.
  - A job with `KILL_ON_JOB_CLOSE` that does not allow breakaway (`BREAKAWAY_OK` or `SILENT_BREAKAWAY_OK`):
    `bp up` fails and says what to do. Checked twice: by `bp up` before anything is created (only if the
    config has services), and by the supervisor, which alone knows where it ended up. Breaking away moves up
    the chain of jobs only to the first one that forbids it, so a start with `CREATE_BREAKAWAY_FROM_JOB` can
    succeed and still end in a job that kills.
  - A job without `KILL_ON_JOB_CLOSE` that does not allow breakaway: `bp up` goes on and warns on stderr.
    Refusing would rule out places where everything runs in some job.
  - Known gap: a process can query only
    [its innermost job](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject).
    An outer job that kills behind an inner one that does not gets the warning, not the error.
  - There is no switch to skip the check. Tests of the library do without it in code; `cargo run` and
    `cargo test` run programs in exactly such a job, see [CONTRIBUTING.md](../../CONTRIBUTING.md).
- **Accepted limitations.** Our jobs do not allow breakaway, so `CREATE_BREAKAWAY_FROM_JOB` fails in a
  service and its children ("access denied"): nothing that a service starts may outlive it. The exception
  is what others start on its behalf, such as a process created through WMI (`Win32_Process.Create`), which
  is [not in the job](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects); `bp` neither
  sees nor stops it.
- A caller's job with UI restrictions: nesting into it works on Windows 11 (tried). Microsoft's pages disagree
  on it ([nested jobs](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs),
  [AssignProcessToJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-assignprocesstojobobject));
  other versions are not checked. Where it does not work, the supervisor does not start and says so.

## Git-ignored files

Explicit rules `copy | reflink | link | template | ignore` plus `bp doctor`, which lists ignored paths not
covered by any rule. Copying everything by default is rejected (vendor dirs, caches, large build output).
Templates substitute per-worktree values (ports, URLs) into copied files.

`bp doctor` compares the effective rules of the selected worktree with the main checkout, without a pod.
Coverage is by source, not destination: a renamed copy accounts for its input. `ignore` accounts for its
`path` without creating anything. Findings are information, not a failed check (exit `0`). Use Git's
`status --ignored=matching` so an ignored directory can stand for its whole tree, but an ordinary untracked
parent does not hide ignored files. Expand only ignored directories with rules below them, one level at a
time, without following links. This keeps large caches out of the report without hiding uncovered siblings.

Rules for file resources:

- A missing source is an error; `optional = true` skips the rule instead.
- An existing destination is an error: `bp` never overwrites (and so would later delete) a file it did not
  create, such as a committed `.env`. Nothing is created through a link either.
- Creation is planned before the ledger intent is written: source, destination and template rendering are
  checked without touching the disk, and the intent carries the planned path, so an interrupted creation is
  undone from the ledger alone.
- Teardown removes a path only while it is still what was created (file, directory, link) and is reached
  without passing through a link; otherwise it is left in place and reported. A copied directory is removed
  with whatever was written into it, and a file whatever its content is now, see "Edited copies"; parent
  directories created for them are removed while empty.
- A directory is copied on 8 threads, whatever the number of CPUs; not configurable. One thread lists the
  source, creates directories and links, and passes files on through a short queue, so that little time passes
  between listing a file and copying it. The first error stops all threads, and they are waited for before the
  failure is recorded: nothing is written after that. On Unix directories get their permissions at the end.
- On Windows the files of a copied directory are copied by the system (`CopyFile2`), not read and written by
  `bp`: an antivirus that scans files on open scans every file a process opens, but lets the system copy
  through (a `node_modules` of 28 000 files: 30 s cold before, 7 s now). A single file is still copied by
  `bp`: its directory may be anybody's, so the exception below must not apply to it.
  - The one exception to "nothing is created through a link": a link to nothing that appears at the place of
    a file in the copy is followed and its target created (documented for `COPY_FILE_FAIL_IF_EXISTS`, and so
    with `COPY_FILE_COPY_SYMLINK` too, against the documentation). It would have to be made in a directory
    `bp` has created, between that and the copy of the file, by a process allowed to create symbolic links
    (any process of the user with Developer Mode on). It overwrites nothing (a link to an existing file, a
    file or a junction fails the copy), and teardown leaves the target it created. Catching it, by copying
    under another name and renaming, made the antivirus scan every file again: 13 s instead of 7, warm or
    cold. A test pins the behaviour, so that the exception goes once Windows stops following such a link.
- `link`: symlink on Unix; on Windows a junction for directories (no privileges needed) and a symlink for
  files. Without the right to create a file symlink (Developer Mode or admin) it is an error with a hint,
  not a silent copy: a copy would quietly stop propagating edits. Hard links are rejected (editors that
  save by rename break them).
- `template`: UTF-8 text, a single file. `{{var}}` substitution is strict; `replace` rules run after it and a
  rule that matches nothing is an error (drift in the source is noticed). Files that legitimately contain
  `{{ }}` (Blade, Vue) set `vars = false` and keep only `replace`; the `with` side is always substituted.
  A few literal brackets can stay in template mode written as `{{{{` (see "Literal `{{`"). `find` is
  literal and matches the rendered text, so an escaped `{{{{` is matched as `{{`. Filters work wherever
  variables do, so in `with` also when `vars = false`.

### Edited copies

`bp down` removes a file that `copy`, `reflink` or `template` made like any other resource, whatever its content is
now, as long as it is still a file (not a link, not a directory) at the recorded path, and the worktree is not another
one (see "The mark").

Version 0.2 compared the content with a fingerprint taken at `up`, moved an edited file to `saved` in the `bp` home
and printed where. That was dropped:

- A worktree is disposable. What is worth keeping is committed, or belongs in the main checkout, which the copy is
  made from. Edits are never carried back there.
- The protection was partial: files that a tool creates in the worktree, and changes in a copied directory, were
  lost all the same. Nobody can rely on that.
- It invited the wrong flow: an agent in the main checkout picks up what `down` reports and applies it there. Agents
  that want to share a change should tell each other.
- It cost a lot of code for that, and nothing cleaned `saved` up.

Ledgers of 0.2 are still torn down: the fingerprint and the recorded new path (`moved`) are ignored, and the file is
removed if it is still at its original path. The fingerprint is still left out of `bp status --json`, as the hash of
a short secret gives it away. What is in `saved` already stays there: it is the user's.

## Command resources

- `create`, `start` and `destroy` are argument arrays run without a shell, stdin closed, output captured. A
  non-zero exit fails the step; its stderr is quoted (tail) in the error and kept whole for the run log.
- stdout is decoded as UTF-8, never with the console code page; invalid UTF-8 is an error. A leading
  byte order mark is dropped and surrounding whitespace trimmed; the result is
  `{{command.<name>.stdout}}`.
- The ledger stores `destroy` fully rendered, captured output included, so teardown needs neither the
  config nor the worktree. When `destroy` does not reference its own output (a deterministic name such
  as `bp-{{pod.id}}`), it is rendered into the intent, so an interrupted creation is still undone;
  otherwise such a resource is left to `gc` by label.
- Teardown must never run with an empty or garbled id. Empty output defines no variable, so any
  reference to it is an unknown name and fails when planning. A rendered `destroy` argument must be a
  single line, whichever command's output it comes from: a warning printed next to an id would otherwise
  become part of it. Nor may it contain a NUL (UTF-16 output), which no process can be given. Both hold for
  the values it uses before filters too, since `json` would turn these characters into escapes. Output that
  no `destroy` depends on is kept whole.
- **A `create` that fails** may have made something. Without a label query, where `destroy` needs its output, what
  it printed decides, and the ledger records that with the failure:
  - a single line that would do after a success: `destroy` is rendered with it. `docker run -d` prints the id of a
    container that it could not start. The output is recorded only as a part of `destroy`. The line may also be an error
    message, with which a `destroy` finds nothing and may still succeed, so `down` adds a notice;
  - nothing, or it could not be started at all: there is nothing to undo, and `down` says so in a notice (`notice` of the
    resource in `--json`). Accepted risk: a script that makes something, fails and prints nothing is not listed as left.
    A path that is taken for good is worse;
  - anything else is left for good, as something may exist that cannot be named: `bp` was killed meanwhile (the intent is
    all there is), several lines, not UTF-8, or success without output. Also any command that a signal
    ended, with output or without: it may have made something and not have come to its id, and the start of an id can be
    the id of something else. Windows does not tell that, and an exit code above 128 is not taken for it;
  - records of 0.2 do not say what was printed, and are left as before.
  - Rejected: an option that makes `down` forget what is left. Callers would use it by habit and lose containers.
- A program given as a relative path with a directory part (`./scripts/up.sh`) is resolved against the
  command's working directory on every platform; Windows would otherwise resolve it against `bp`'s own.
  A bare name is searched on `PATH`.
- Known limitation on Windows: a command is started with every inheritable handle of `bp`, its own standard
  handles included. A process that the command leaves running (a daemon) keeps them, even with its own output
  redirected, and whoever waits for the end of `bp`'s output waits for it. The handle list of the supervisor
  ("Process supervision") does not cover commands.
- `output = "file"` keeps the output in a file instead, see "Command output in a file".
- On Windows a program named without its extension may be a `.com`, `.bat` or `.cmd` (`npx` for `npx.cmd`), for
  commands and services alike, on `PATH` or at a path (`node_modules/.bin/vite`). Spawning without a shell finds
  only `.exe`, so `bp` looks for the others, in the order of `PATHEXT`, in the directories that the standard
  library searches for an `.exe`, the working directory not among them. An `.exe` in any of them comes first, even
  where a shell would take a script from an earlier directory: what a bare name found before stays the same. A file
  without an extension (the `sh` script next to `npx.cmd`) does not count; at a path, even an executable one gives
  way to a script beside it. `cmd.exe` parses the arguments of a batch file: the standard library escapes them, and
  what it refuses (a line break) is an error.

### Command output in a file

For output that other tools read from a file, typically the environment of a base container:

```toml
[[command]]
name = "env"
create = ["docker", "inspect", "--format", "{{{{range .Config.Env}}{{{{println .}}{{{{end}}", "base-app"]
output = "file"

[[command]]
name = "app"
create = ["docker", "run", "-d", "--name", "bp-{{pod.id}}", "--env-file", "{{command.env.file}}", "example/app"]
destroy = ["docker", "rm", "-f", "-v", "bp-{{pod.id}}"]
```

- `output = "file"` (the default is `"stdout"`) writes the stdout of `create` to `pods/<id>/outputs/<name>`
  byte for byte: nothing is decoded or trimmed. `{{command.<name>.file}}` is the absolute path;
  `{{command.<name>.stdout}}` is then unavailable, with an error that says so.
- Blank output (nothing, or only a byte order mark and whitespace) fails the step: an empty env file would
  be taken for a real one. Whitespace counts because tools end even an empty result with a line break.
- An env file has one variable per line, so the example does not carry values with line breaks (PEM, JSON)
  over: each further line is taken for a variable of its own, or rejected. Docker then quotes the line, or
  its part before `=`, on stderr, which shows in the error of `bp up`, the ledger and `bp status`.
- The output may hold secrets, so it is nowhere but in the file: not in the ledger, `bp status --json`, what
  `bp up` prints, or an error. The run log (#9) must not get the stdout of such a command either. stderr is
  not part of the output and is quoted in errors as for any command, as is the stderr of a command that
  reads the file: a tool that prints secrets there shows them.
- On Unix the file has mode 0600 from the moment it is created, in a directory with mode 0700: a container
  that mounts the file and runs as another user cannot read it. On Windows both inherit the permissions
  of the `bp` home; the default one is in the user's profile.
- The path is known before `create` runs, so the intent has it and `destroy` is always rendered into the
  intent, also when it references the file. The file is written atomically.
- `bp up` on a pod with nothing left to destroy starts by removing the whole `outputs` directory, which an
  earlier `down` may have failed to remove: its files may hold secrets, under names the config no longer
  has, and must not pass for new output. If it cannot be removed, `up` fails.
- After an interruption before the file was written, or a failed `create`, `bp down` still runs `destroy`
  but the file does not exist. `destroy` should therefore find the resource by its name or label, not need
  the file.
- The order of kinds is unchanged: later commands and services can use the file, file resources cannot.
- The name must not be a Windows device name (`nul`, `aux`, ...), on any platform.
- Compatibility: the ledger gets an optional `file` field, and older records are read as before. A `bp`
  without this feature refuses a config with `output` (`unknown field`, before anything is created), in
  `up` and `config`; its `status` and `down` read no config, ignore the new field and tear such a pod
  down, file included.
- Rejected: arguments that expand per line of output (`"-e", "{{command.env.lines}}"`). A variable would be
  a list that only some places accept, and the lines, with their secrets, would be in the process list and
  in the ledger. Mounting a worktree root entry by entry, the other case for expansion, stays a list in the
  config, at the price of a config change for each new top-level entry.

## Pod lock

- One `up` / `down` / `exec` at a time per pod: IDE hooks may fire `up` and `down` for a worktree in quick succession, and the
  second one waits for the first.
- The lock is an OS file lock (`flock` / `LockFileEx`), not a pid file. The OS releases it when the holder
  exits, crashes or is killed, so a lock is never stale and nothing detects or takes one over. Child
  processes do not inherit it.
- Lock files live in `locks/<pod id>.lock` in the `bp` home, outside the pod directory, and are never
  deleted: removing one while a process waits on it would let two processes hold the lock at once.
- Waiting has no timeout: a waiter cannot tell a long `up` (first image pull) from a hung one, so any fixed
  limit either breaks the normal case or is too long to matter. The waiter reports who holds the lock
  (command, pid, how long), recorded in a separate file because a locked file cannot be read on Windows.
- Steps have no time limit either, for the same reason: `bp` never kills a running `up` / `down` or one of
  its commands. A hung step (a child that never exits, or a background descendant that keeps the
  inherited output pipes open) holds the lock until the user stops the holder the waiter names; what was
  created or intended stays in the ledger for `bp down`.
- `gc` takes a pod's lock only if it is free and skips busy pods instead of waiting.
- The lock is not re-entrant: taking it again in the same process is an error, not a deadlock.
- Lock order: the pod lock before the port registry lock, never the other way round.

## `bp up`

- Resources are created in a fixed order of kinds — ports, files, commands, then the supervisor and
  services — and within a kind in config order (ports by name: they never depend on each other). Templates and commands reference
  ports; a command (a container) may mount a file provisioned for it. The price: a file cannot reference
  `{{command.<name>.stdout}}` or `{{command.<name>.file}}`. A single ordered list or ordering by references
  would lift that, at the cost of a format change or implicit ordering.
- If the ledger holds any resource that is not destroyed, nothing is created, see "A pod that is there already".
  Reconciling a live pod with a changed config is a separate feature, not a side effect of `up`.
- Before the first resource is created, the whole config is planned once with stand-in values for what
  only creation yields (the first port of each range, a placeholder for command output): a typo in the
  last command or a missing source fails before any port is allocated. Only what creation itself reveals
  (a command failing, empty output a `destroy` needs) fails midway.
- On failure nothing is rolled back: what was created stays recorded, and the error lists it and asks
  for `down`. A resource rejected while planning records nothing.
- `up` in the main checkout is refused when the config has file rules: files are carried over from the
  main checkout into linked worktrees, so there every destination is its own source.
- Ports are allocated afresh: a registration the pod still holds in the registry with nothing live in its
  ledger is stale (a lost ledger) and is released first, so the port is bind-checked again.
- Built-in variables: `pod.id`, `worktree`, `main` (main checkout), `branch`. When one has no value (a
  detached HEAD, a bare repository, a path that is not UTF-8), a reference to it fails and says why.
- `up` returns once every service is started (its process exists), not once it is ready. The optional
  `[readiness]` hook checks a prerequisite of starting services, not the services. Run its `run` argument
  array once under the pod lock after the commands, before the supervisor starts. On resume run it after
  `start` and the check for stopped services, before replacing any of them. If none need starting, skip
  even rendering the hook: an unused command output may be empty. Check the supervisor and services
  again after the hook; restart any that exited during it in the same batch, without repeating the hook.
  It uses the same variables as services and must be safe to repeat. It creates no resource or ledger entry.
- `timeout_seconds` is required and positive: a stalled sync must not hold the pod lock indefinitely.
  Reuse process trees, not supervisor state. Terminate the group or job even after normal exit, before
  reaping on Unix so its id cannot be reused. Bound the wait for cleanup and stderr separately from the
  hook: a descendant may still hold the pipe. Failure follows the same retry rules as a failed command.
- The text output is printed while `up` works: the pod and its worktree before the config is even read, a line
  per resource as soon as it is done, the outcome (`up`, `up again`, `already up`) last. The line tells how long
  the resource took: planning, creating and recording it. The output of commands is not streamed.
- Whatever fails once the worktree is known, stderr ends with what to do next. That is the `branchpod up <path>` to
  run again, as a hook that calls `up` often does not show the path. If `up` would be refused until `down` has run,
  `branchpod down <path>` comes on a line before it. If the supervisor hangs, the process to end does, and no `down`: once
  it is gone `up` starts another one, while `down` would delete edited copies (and wait for the supervisor, if it is run
  too early). No command is given where repeating it is no use: without a configuration there is nothing to
  do (a hook may call `up` in every worktree, and an agent must not make a configuration up for that), and in the main
  checkout with file rules another path is needed. These lines and the error code of `--json` are decided in one place, so they agree.
- Output that nobody reads any more (a closed pipe) does not stop `up`.

### Admission of a new pod

- Limits are personal: `max_pods` and `min_free_memory` in the main checkout's local file only,
  overridden by `BP_MAX_PODS` and `BP_MIN_FREE_MEMORY`. No extra config layer. The project's limits
  apply to new pods, not resume. Nothing is evicted. `usage` reports headroom for one more pod,
  not whether the pod at this path can resume.
- Machine scope for pod counts means all projects sharing a `bp` home, not other users' state.
  Count each id with any non-destroyed resource, including pending and failed ones. Use the existing
  ledgers rather than duplicating this state in an index: pre-limit pods count and the last destroy
  releases the slot even if cleanup crashes. The cost is a scan for `usage` and count-limited `up`.
- Every fresh `up`, even unlimited, takes `admission.lock` after its own pod lock. Check and reserve
  under it, then drop it before provisioning or taking the port registry lock. Never take a pod lock
  while scanning. A reservation is a shared OS lock on `reservations/<id>`. Publish a complete
  versioned record (id and worktree) without replacing existing files. Hold the lock through `up`,
  including readiness before a first intent. Under the global lock, probe reservations nonblocking
  **before** reading ledgers. Sweep only unlocked reservations, including those left by a crash;
  verify the record and match the open file's identity against the path before removal. A busy
  id counts once without reading its possibly partial ledger. No new reservation can begin during
  this scan. An unreadable ledger is not evidence of a free slot.
- Memory is sampled, not reserved. Use Linux `MemAvailable`, Windows `GlobalMemoryStatusEx` and
  on macOS an estimate from `host_statistics64` (free plus inactive pages). The check cannot predict
  future allocations by pods admitted together. Refuse below the threshold, not at equality.

### A pod that is there already

After a reboot services and supervisors are gone and containers are stopped. `up` then starts what does not run
and destroys nothing. It used to refuse any pod that was there, which left `down` and `up` in each worktree:
that deletes copied directories with what was changed in them, and the data of containers. A command of its own
(`bp start`) was rejected: callers know `up`, and what it is asked for is that the pod is up.

- **What is resumed.** A pod that `up` finished, in the worktree it was created for (see "The mark"), from the
  config as it is now. Otherwise `up` refuses with `already has resources recorded` and the reason, and asks for
  `down`. A changed config has a message of its own, without the list of resources: it happens to a pod that is in use,
  so the cause comes first, and what `down` deletes is said. Files are not looked at: edited ones are the normal case, and deleted ones are not brought back.
- **The config** is told by a hash that `up` records in `pod.json`: of the TOML, both files together except admission limits and plugins, before it is
  turned into our own types, so that comments do not count and a field added by a later version does not refuse
  every pod. The price: any change, adding `start` included, takes `down` and `up`. Rejected: comparing names, ranges
  and rendered commands with the ledger. That was much more code and took an edited `env` or template rule for no
  change. `status --json` does not show the hash.
- **The branch** is not part of it. After another one is checked out (with the same config), `{{branch}}` in `start`,
  `run` and `env` is the new one, while what was created keeps the old one. Nothing is destroyed by that: `destroy` is
  as recorded.
- **Commands.** `bp` cannot tell whether what a command created runs, so the optional `start` of each is run, in
  config order and before the services; it must do no harm if there is nothing to start (`docker start`). One
  with `destroy` but without `start` is left as it is, which the output says; it is no warning, as volumes and
  the like need no `start`. `start` is rendered when it is run and not recorded. Rejected: `destroy` and `create` anew. That loses what is in a container and volumes that
  survived the reboot, and takes a healthy container down when only a service failed.
- **Services.** One that runs is not touched. One that does not is stopped, as `down` would, for what is left of
  its tree, and started again: under its supervisor if that answers, otherwise under a new one with an endpoint
  of its own. A supervisor that neither answers nor is gone is refused, before anything is started. It is asked
  again after the commands, which take their time. One that hangs is not killed by `up`, which cannot tell it from
  a slow one: the user is told which process to end.
- **Ports** are not checked: the pod's own container may hold them, and `bp` could not tell it from a stranger.
  Who needs a port that is taken fails and says so; another one takes `down` and `up`.
- **Interruption.** Services and their supervisor are recorded as in a first `up`, so `down` works at any point
  and `up` goes on where it stopped: pending and failed ones are started. `unfinished` is not set, as the
  resources tell. The exception: a supervisor that answers but whose process was not recorded has to go through
  `down`.
- One worktree at a time. Whoever wants more calls it more often; bringing up all of them after a reboot is
  rarely wanted.

**The mark.** A worktree removed without `down` and another one created at its path would be taken for the pod.
So `up` writes a file with a random id, `.branchpod`, into the git directory of the worktree
(`.git/worktrees/<name>`, for the main checkout `.git`) and records the id in `pod.json`. Next to it `.branchpod-home`
says in which home (see below). `bp` writes nothing else into a git directory, which was avoided before; the files survive
checkouts, `clean`, `gc`, `prune` and `repair`, and go with `git worktree remove` and `prune`.

- Another id, or none, is another worktree: `up` refuses. So it does for a pod without one (an older version).
- The id and the path are recorded before the file is written, and an earlier mark of the pod is removed before
  that, so no mark is left that its pod does not know. `down` removes it last but for the state, at the recorded
  path as the worktree may be gone, and only with its own id. The one exception is below ("The caution outlives the pod").
- `down` leaves the files and directories of another worktree alone: what `bp` made went with the old one, and what
  is there now `bp` did not create. They count as gone (`nothing to undo`), not as left: otherwise somebody would have
  to delete their own file to get rid of the old pod. A link at the path of a recorded link is still removed, as
  leaving one into the main checkout is the dangerous side; anything else there is left alone. So are the parent
  directories. The rest of the pod is torn down as ever.
- That takes certainty: the directory has a `.git` of its own, git names the directory as the root of a worktree, and
  the mark there is missing or another one. Otherwise (no mark recorded, what a failed `git worktree remove` left)
  the files are removed as usual.
- A name with a leading dot cannot be a ref, which git looks for in this directory too. `GIT_DIR`, `GIT_WORK_TREE`
  and `GIT_COMMON_DIR`, which git sets for hooks, are not passed on when the directory is looked up.
- Rejected: looking whether the recorded files exist (there may be none, and deleting one is no reason to refuse);
  a hash of the copied directories (caches and package managers change the copies, the sources do not show a new
  worktree, and reading them after a reboot is slow).

**The mark of another home** (#152). The id of a pod depends only on the path of the worktree, so it is the same in every
home, and so are the names of containers. A second home used to replace the mark, fail as the name was taken, advise
`down`, and that removed the container of the first pod with its data. Now `up` looks whose mark there is before it
reserves, writes or runs anything, and again right before it writes its own; a teardown looks before it removes anything.

- **Refused** (`other_home`) if the home it names has a pod with this mark. Nothing is recorded, so no `down` is needed. The
  message names the home and never shows a `branchpod down` to copy, which would run with the wrong one. It takes precedence
  over `down_first`: a home may still have the pod of an earlier worktree at the path, and its `down` would hit the
  containers that are there now.
- **The format.** Versions up to 0.4.0 compare the whole mark with the id, so the mark stays as it was, and each version
  takes down the pods of the other. The home is in a file of its own, JSON with the id of the mark, the id of the pod and
  the canonical path of the home. It counts only next to the mark it names: 0.4.0 leaves it behind or puts another mark next
  to it. It is written before the mark and removed after it. A few KB of it are read at most.
- **Gone** means only that the home is there, has its `pods/`, and does not have this pod. A home that ever had a pod keeps
  that directory, and other commands do not create it, so a bare mount point is not taken for the home.
- **Unknown** is everything else: a home that is not there, no access, a damaged `pod.json`, a path of another system. `up`
  refuses, as data could be lost, and `up --replace-mark` goes on. So a home that was really deleted costs one more option.
  Rejected: to tell a deleted home from one that is out of reach by the identity of the directory around it (inode, time of
  creation). Not every file system has these, and a wrong guess costs data. Also rejected: an environment variable (it would
  stay set), and deleting the mark by hand (state of ours).
- **The option** does not override a pod that is found. It is not harmless for one that is only out of reach: the pods share
  the names, so `down` of the new one removes the containers of the other. An agent must not add it by itself.
- **The caution.** Whenever `up` passes over the mark of another home, it says so and names the home: in `warnings`, and before
  each advice to run `down` (`incomplete`, `down_first`, a `down` that left something, `status`). It is kept in `pod.json`, as the
  mark is replaced by then; 0.4.0 ignores it and loses it when it rewrites the file.
- **The caution outlives the pod** if its `up` did not finish: that stopped at the first name that was taken, so its `down`
  removes one container of the other pod, and the next `up` stops at the next one. So `down` and `gc` then leave the mark and
  remove only the home next to it, under the lock. For the next `up` in any home it is a mark that does not say where its pod
  is, and gives the caution. The mark goes with a pod that came up whole, or with the worktree. The price is one caution too
  many after both pods are gone, also if it was a `down` that did not finish: `pod.json` does not tell the two apart by then.
- **The caution in the other direction.** The first home may still have its pod, whose mark was replaced: one of 0.4.0, or one
  whose home was out of reach during `up --replace-mark`. The `down` of the second pod, which the first home advises, then
  removes the containers of the first. The caution in the `pod.json` of the second pod tells that it is so, and every hint of
  the first home that gives this advice says it before. If the second pod cannot be read, or the first has no mark on
  record, such a hint says that it may be so. (`up` and `exec` do not give the advice if the second pod cannot be read.)
- **The pod of an earlier worktree.** `down` and `gc` refuse, too (`other_home`), if the mark at the worktree is that of another
  home, or may be. If the directory of the worktree is gone, the recorded git directory is looked at, where the mark may
  still be; there a mark for a pod with another id is one of a worktree elsewhere, and does not count. `exec`, `up` and
  `status` do not advise `down` then. If the mark cannot be read, `down` and `gc` stop as well, with one home, too: the
  containers could be those of another pod.
- **The way out for such a pod** is the end of the other one: after its `down`, with its home, there is no mark and there are no
  containers, and `down` or `gc` goes on. Until then the record does no harm to the other pod, but it keeps its ports, counts
  for `max_pods`, and services of it that still run are not stopped: a `down` in part would be one more state to explain, and
  the way out stops them. If the other home is gone for good, `up --replace-mark` notes that next to its mark and keeps the
  caution with the pod, before it answers `down_first`: otherwise `up` and `down` would send the user to each other. From then
  on the mark gives the caution without the option, also after that `down`. If its pod is found after all, `up` and `down`
  refuse as ever. Rejected: an option of `down` that drops a record without its commands. It would leave behind whatever else
  they made, and nobody could tell what that is.
- **No home recorded** (0.4.0 or earlier, a damaged file, or a home whose path is not Unicode): a caution, as nothing can be
  looked up. An `up` of a pod that is there records the home if that is missing or another one, so existing pods are
  protected after their next `up`.
- **One home** has nothing refused, also after its state was lost or the worktree or the home was moved: a pod of this home with
  the mark is looked for first, whatever its id. One home under two spellings is one: links, short names, case and relative
  paths are resolved before the path is recorded, and the directories are compared, not just the paths. If the home has no
  `pods/` any more, there is the same caution, as its drive may not be mounted. The price: the same path in two systems is
  taken for one home.
- **A copy of a main checkout** has the mark in its `.git`. If the mark is still where the pod recorded it, and that is another
  file, the copy may have a pod of its own: with another path it has another id.
- **Two `up` with different homes at once.** The pod lock is in the home, so there is another one around looking and
  writing: on the git directory itself on Unix, on a file in it that the system deletes with its handle on Windows. The
  second one then finds the mark of the first and is refused. Without support by the file system there is no lock: that is no
  reason to refuse `up`.
  `down` takes the lock to remove a mark, so that it cannot remove what another home writes at that moment.
- **What cannot be mended:** a second pod that an older version made over the first. Its home does not know of the other, and
  the mark of that is overwritten. `down` cannot warn, and a warning at every `down` would be noise.
- Rejected: other names per home (`pod.id` is public and in labels), and a registry of homes (one more place for state, and
  it would have to be in a home itself).

## `bp exec`

- `exec [PATH] -- PROGRAM [ARG...]` runs one foreground command, not a resource. No implicit `up`,
  supervisor, service health check or ledger writes. Share the resume checks for a finished pod, mark,
  config hash and recorded resources. Restore variables without rendering `start` or service plans:
  their inputs may be unavailable and they will not run.
- An explicit path must resolve to the exact root. From the current directory, do not cross a recorded
  worktree to reach an enclosing pod if Git no longer recognizes the nested worktree. As in `doctor`,
  clear `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR` and `GIT_INDEX_FILE` for discovery, branch lookup,
  the hook and program: a caller in a Git hook may be operating on another repository.
- Render each UTF-8 word separately as for readiness, then run that hook once if configured, including on
  pods with no services. Use the same program lookup and worktree root as commands, inherit the caller's
  environment and all three streams. No service is selected, so no service `env`. Do not export template
  values: command output may be secret.
- Keep the pod lock through the direct child's exit so `down` cannot remove its files or containers.
  A descendant asking for the same lock would wait for itself. Pass a private environment variable per
  pod to the hook and child. Append to a chain: another home can have a pod of the same id. Only on
  contention, refuse to wait if any entry matches the exec holder's PID and acquisition time, or the marker
  is present but the holder cannot be read. A different holder can be waited for; a free lock always
  wins over a stale marker.
  Require `exec` to write its holder before spawn. This is a deadlock check, not authorization: it never
  bypasses a lock and cannot help if the environment is cleared or independent callers form a cycle.
- Catch Ctrl+C in `bp` before spawn without changing the child's handling (a caught signal resets on
  Unix exec; Windows console handlers are process-local). A child may ignore it or need time to stop.
  `logs -f` must not wait for `exec` to add services: only `up` can do that.
- Return the child's status unchanged (Unix signal: 128 plus its number). Release the lock and remove
  the holder before exiting with the full Windows status. No JSON: stdout belongs to the child.

## `bp status`

The ledger says what was created; `bp status` adds what has become of it. It only looks.

- **Supervisor** (`runtime.state` in `--json`): `running` (it answers), `unresponsive` (its process runs, but
  it does not answer), `gone`, `not_started` (no process recorded). Nothing listening is not enough for
  `gone`: somebody may have removed the socket file. One that stops answering gets a second to be gone.
- **Service:** what the supervisor says, `running` or `exited` (with `exit`, unless an older supervisor saw
  it, and `exited_at_ms`). Without a recorded process (`bp up` was interrupted) the supervisor's service of
  that name counts. If it does not answer or does not know that process, the recorded process counts:
  `gone` if it does not run (how it ended was known to the supervisor only); otherwise `orphaned`, or
  `running` while the supervisor is merely unresponsive. Besides `not_started` there is `unknown`, for a
  record that cannot be read, and for a process that cannot be seen while access to the supervisor is denied.
  `status` stays the status in the ledger.
- **`health`** of the pod: `healthy`; `degraded` when a process is not `running`, whatever its exit code (there
  are no one-shot services), a resource is pending or failed in the ledger, or the pod is `unfinished`; `busy`
  while `bp up`, `bp down`, `bp exec` or `bp gc` holds the pod lock, whatever the rest looks like. `problems` lists what is wrong
  (with `state` for a process, `status` for the rest), `hint` is the next step. Before a pod counts as degraded
  what is recorded is read again: the `bp down` that took it apart may just have ended.
- **`unfinished`** (`up` or `down`) in `pod.json` is set by `bp up` before the first resource and by `bp down`
  before the first step. `up` removes it once everything is up, `down` together with the pod; after a failure
  or an interruption it stays. The ledger cannot tell: what `up` rejects while planning is not recorded, and
  destroyed resources may be of an earlier run. Versions without the field ignore it, and later ones read a
  value they do not know as `other`. Without it a pod counts as finished, also one that an older `bp` was
  interrupted at.
- **The pod lock** is touched only if its holder is recorded or the pod would be degraded, so that asking
  often does not make `up` and `down` report that they wait.
- **Waiting.** The supervisor gets 3 s to answer. Elsewhere clients have no limit, as they cannot do without
  the answer and cannot tell slow work from a hang; here the hang is the answer. After 10 s without one `up` and
  `down` say on stderr whom they wait for, once; stopping a service may take that long, so it is no complaint. Slow work, up to 10 s for
  each service being stopped, happens under the pod lock and is reported as `busy`. The request runs on a
  thread that is left behind, because connecting can hang too (a full backlog, no free pipe instance).
- **The hint** names the worktree, as the caller may be in another one. It is `bp up` if all that is wrong is that
  processes do not run and `up` would know the worktree, otherwise `bp down` and `bp up`: two commands, not `a && b`, which Windows PowerShell does
  not have. For a supervisor that took the request and does not answer it says to end
  that process first, also while the pod is busy: `bp down` waits for the answer, and `bp up` refuses. If nothing else is
  wrong, `bp up` is all that comes after it. If access to the supervisor was denied, the hint is to run `bp status`
  where it is not, whatever else is wrong: only there can it be told, and done.
- **The end of the log** of a service that is not running: 10 lines, at most 4 KB, also in the text output.
  Bytes that are not UTF-8 are replaced (`lossy`), and in the text control characters too; `bp logs` has the
  bytes. A service may have printed secrets: they are shown like the rest, nothing is masked, and whoever
  keeps the output keeps them.

Limits of what it can tell:

- `running` is not ready (#18).
- On Unix `gone` does not mean that the port is free: a killed process can still have its files open (#84).
- Children of a service whose own process has exited are not seen.
- A hung supervisor looks like one that takes longer than 3 s.
- A process that is not ours to query (on macOS one that runs as another user) looks `gone` without its
  supervisor, unless access to that is denied, too. Where the OS gives no start time (other than Linux, macOS
  and Windows) a reused pid looks alive.
- The last output may reach the log a moment after the exit is seen.
- Not checked: `bp up` run elevated and `bp status` not, on Windows.

## `bp events`

`bp events --json` is the change stream (#26): a snapshot of all pods, then a JSON document per line for each change.
The lines are in [commands.md](../commands.md#events).

- **A command of its own, not `bp status --watch --json`.** `status` is one document about one pod, and its exit code is
  the health of that pod. A stream has another shape, another end and another meaning of the exit code, and `gc.cleaned`
  is about pods whose worktree nobody could pass. Each line stands for itself, so a plugin (#27) can get the same
  document on stdin.
- **The watcher finds out itself; nobody reports to it.** Every 250 ms it compares what is recorded (`pod.json`, the ledger) and
  the recorded processes with its last look. So `up`, `down` and `gc` cannot be blocked, slowed down or broken by a
  watcher; what a killed `bp` or supervisor could not have reported is seen all the same; and pods that 0.4.0 works on are
  in the stream, too. Files are read only if their size or time changed. The price: what comes and goes between two
  looks is not told, or only its end.
- Rejected: a journal of events that `up`, `down` and `gc` append to. Whoever is killed does not write, so the watcher
  would have to look at the processes anyway, and the journal would be one more file to lock, rotate and fail at.
  Subscriptions to the supervisors: a pod without services has none, a killed one says nothing, and it serves one
  request at a time. A daemon for all pods: one more thing to install, update and find dead. Notifications of the
  file system: another interface on each OS, for files only.
- **On connecting** the first line is a snapshot, and changes are told relative to that very look, so there is no gap.
  Subscribe first, then ask `status` for details.
- **All pods of the home, no path.** Each event names its pod, and a reader can filter. A filter can be added later,
  but not taken away.
- **Nobody waits for news that cannot come.** The process of the supervisor is watched as well: `supervisor.exited`, with its
  services as they are, and `service.exited` for each once it does not run (#56). `pod.failed` was added to the
  events planned first: `up` or `down` ended without finishing, which is seen by the free pod lock. Each running service gets
  exactly one `service.exited` before the pod is gone.
  A refused `up` leaves nothing to see, so whoever runs it has to watch its exit code.
- **A deliberate end is no crash.** `down` and `gc` mark the pod `unfinished: down` before they stop anything; from then
  on a service is `stopped`, and the end of the supervisor is not told. If a process is found gone, the files are looked at
  once more, as `down` may just have begun. That ends with `pod.failed`: the mark stays, but nobody stops anything any more.
- **`gc.cleaned` instead of `pod.down`**, not after it. To tell them apart `gc` adds `by: "gc"` to the entries of its
  teardown in the ledger, which the watcher finds in the history. It is optional, and older versions ignore it, as they do
  `run_id`. If it is missing (`gc` of 0.4.0, or one that had nothing left to destroy and so recorded nothing), it is
  `pod.down`.
- **Which ledger in the history is that of a pod** is told by which ones were there before it, not by time: the time in the
  name is taken before the ledger is moved, and a look may come between that and the removal of `pod.json`.
- **A pod is gone only if a teardown left its ledger in the history.** Records that are missing otherwise, like those that
  cannot be read, mean that nothing is known, and `pod.down` would say that nothing is left. They are read again every 2 s,
  as nothing about the files may tell that they are readable again.
- **The supervisor is asked only for the exit status** of a service whose process is gone, with the limit of `bp status`.
  A pod lock is tried only while a pod is unfinished; a free one is held for a moment, once.
- **The reader is gone** when a write fails: exit code 0. As nothing may happen for days, a `heartbeat` is written after
  10 s of silence, and a watcher that nobody reads does not stay. Ctrl+C has no handler: there is nothing to undo, and
  each line is written in one piece. The working directory is the home, or on Windows the watcher would keep the directory
  it was started in from being removed.
- `--json` is required: there is no text form, and one can be added without changing what a call means today.
- **A home that cannot be read**, or that was there and is not any more (a drive that is offline), ends the
  stream with an error document in one line and exit code 1. One pod that cannot be read does not: a line on stderr, and
  it stays what it was.

Limits: a supervisor that hangs is not noticed (`bp status` tells), nor is a change of ports, files or commands. If a
service of one that hangs ends, the news of all pods waits for its answer, and the exit status is lost. That takes up to 3 s
for each such pod, as they are asked one after the other.

## File sync (Mutagen)

Plain resources, no special-casing in the core beyond a readiness hook:

- sidecar pattern: labelled volume + small container running the sync agent; the app container mounts the
  volume, so recreating the app does not break the sync;
- readiness: `mutagen sync flush` before services start and before `bp exec` (sync can stall silently);
- teardown: terminate the session **before** deleting the local directory, then remove the volume / remote
  copy (the classic disk leak);
- ignores are passed as an argument array, never through a shell (Git Bash rewrites `/data` into a
  Windows path).

Docker Desktop's built-in synchronized file shares require a paid subscription; open-source Mutagen with the
`docker://` transport does not.

## Containers and caches

- Remove containers with their anonymous volumes (`rm -v`), plus volumes, networks and images created for
  the worktree (tag + label).
- Build cache cannot be filtered by label: enforce an age / size limit instead.

## Integrations and vendor lock-in

- The core never calls IDEs or orchestrators and works without any of them.
- Inbound: any tool calls `bp up <path>` / `bp down <path>` (e.g. from worktree hooks).
- Outbound: lifecycle events (`pod.up`, `service.started`, `service.exited`, `pod.down`, `gc.cleaned`) as a
  stream, see [`bp events`](#bp-events), and delivered as JSON on stdin to external plugins `bp-<name>` on `PATH`, with a
  timeout; a failing plugin never breaks `up` / `down`. See [External plugins](#external-plugins).
- The `--json` output and event schema are a versioned public API.
- Agents are its first consumers, and IDE hooks that act for them. Their interface is the CLI with `--json`, plus an
  agent skill (#55). An MCP server would be an optional adapter under `integrations/`, built only for a real client
  without a shell. See "The contract of `--json`".
- Exit codes are part of it, the same with and without `--json`:

  | Code | Meaning | Command |
  |---|---|---|
  | `0` | done; `status`: healthy, or no pod | all |
  | `1` | it could not be done or looked at | all |
  | `2` | usage error | all |
  | `3` | resources are left behind | `down`, `gc` |
  | `4` | the pod is degraded: act on the hint | `status` |
  | `5` | the pod is busy: `up`, `down`, `exec` or `gc` is at work, wait | `status` |
  | `6` | admission limit reached | `up` |

  Once `exec` runs its program, the program determines the exit code instead.

  `4` and `5` differ because whoever sees `4` acts on the pod, possibly taking it down, which would be wrong in the
  middle of somebody else's `up`.
- Example: an Orca plugin opens a log tab (`bp logs -f <service>`) when a person asks for it; closing the tab
  does not stop the service. Orca also attributes listening ports to a worktree by process cwd, so services
  started with cwd inside the worktree show up without any plugin; container-published ports do not.

### The contract of `--json`

The documents are in [commands.md](../commands.md#json). The rules behind them:

- One document on stdout, at the end, with `schema`; an error has one, too. Progress and notices are on stderr.
  `events` prints a document per line instead.
- Schema 1 is frozen: removing or changing a field takes schema 2, a new field or value does not. So a field is shown
  only if a caller acts on it, as it cannot be taken back.
- `data` of a resource is listed field by field for each kind, not the ledger record or a filtered form of it: a new
  ledger field must not become public by accident. Rendered command lines (`create`, `destroy`, `run`) are not shown;
  they may hold secrets nobody asked for.
- `logs` has no `--json`, not even for errors: its stdout is the bytes of the service, and with `-f` an error document
  would follow them in the same stream. Exit code `1` and stderr have to do.
- An error has a code of its own only where the caller does something else next:

  | Code | Next step |
  |---|---|
  | `not_a_worktree` | pass another path; also for the main checkout, if there are file rules |
  | `no_config` | none, the project does not use `bp` |
  | `config_invalid` | correct the configuration |
  | `limit_reached` | free capacity before creating a new pod (exit 6) |
  | `down_first` | `down`, then `up`: refused, nothing was created |
  | `other_home` | use the home that has the pod, no `down` in this one: refused, nothing was created or removed |
  | `incomplete` | fix the cause, then `down`, then `up`: stopped midway |
  | `failed` | read the message; also for a supervisor that hangs, as `down` would wait for it and is not needed, or that denies access |

  `down_first` and `incomplete` are two codes, as without the fix the second would go round in circles.
- Rejected codes: a busy pod (never an error, `up` and `down` wait); no free port (it happens midway, so the next step
  is that of `incomplete`); a file in use (it concerns one resource of `down`, whose `error` names the process where the
  system tells, and `down` is run again whatever the reason was). A code can be added later.
- Rejected: classifying every error. There are about a hundred places, and a caller would treat most alike.
- Messages name the command `branchpod`, not `bp`, which need not be installed. Not the name in `argv[0]`: whoever
  reads the message may not be who typed the command.

### External plugins

`bp-<name>` on `PATH` (#27) is for whoever wants to be run when something happens, without keeping a process: a
notification, a line in a chat. An integration that lives as long as its editor reads the stream instead. The contract is
in [plugins.md](../plugins.md).

- **`up`, `down` and `gc` run the plugins themselves**, each for what it did. They look at the pod before and after their
  work, under its lock, and compare the looks with the code of `bp events`: the same documents, and no second format.
  - The price: a crash, the end of a killed supervisor or of a killed `up` is not told, as nobody of ours is there. That
    takes a watcher, and there is one: `bp events --json` can be piped into the same program.
  - Rejected: the supervisor. A pod without services has none, a killed one tells nothing, and it serves one request at a
    time. A watcher that runs plugins in the background: the global daemon again. A detached process that delivers after
    `bp` has ended: no delay, but nobody to report a failure to, one more process to clean up, and the Job Object of an
    IDE hook may kill it anyway.
- **Only plugins that the user enables are run**, by `[plugin.<name>]`. Running whatever is called `bp-*` was rejected:
  another tool named `bp` exists (see "Name"), package managers put programs of dependencies on `PATH`, and installing
  something must not make every later `up` run it. It would also take a look into each directory of `PATH`, which can be
  a network drive. Without a plugin nothing is looked at, neither `PATH` nor the pod.
  - Only in the main checkout's local file, like admission limits: which programs are installed is personal, and a project
    that enabled one would give everybody without it a warning each time. Allowing the project file can be added
    later, but not taken away. It is not a matter of trust: a project can run anything by `create`.
  - They are no part of the config hash: they make nothing in the pod.
  - `up` records names and limits in `pod.json`, as `down` and `gc` do not read the config. The field is optional, and older
    versions ignore it. The path of the program is not recorded: it is looked up each time.
- **After everything else.** The lock is released and the result printed, the `--json` document included, before the first
  plugin starts. So a plugin may call `bp` for the same pod, and nothing it does can change the result or the exit code. Another
  command may get in between: then a plugin is told of a pod that is not there any more, as a reader of the stream can be.
- **One process per plugin and command, with all events**, a document per line and then the end of input. One process per event
  would multiply starts, which an antivirus makes slow, and time limits: `gc` can have dozens of events.
- **All at the same time, each with a limit**: 5 s, or up to 60 s in the config. `bp` waits for them, otherwise it could neither
  stop nor report them. The longest delay is the longest limit plus 2 s for the end of their processes, for any number of
  them. The lookup on `PATH` and the start of a process itself have no limit.
  - The look before the work asks no supervisor: how something ended before is not told. So one that hangs does not hold up
    `gc`, which would wait for each in turn. The look after `up` asks, but only about a service that is over already.
- **The process tree** of a plugin is killed when its time is up, and also when it has exited: what it leaves running would be
  ours, and nobody would clean it up. It is the tree of the readiness hook: a Job Object on Windows, the process group elsewhere.
  - Ctrl+C at a terminal does not reach that group. So on macOS and Linux `bp` holds `SIGINT`, `SIGTERM` and `SIGHUP`,
    unless they are ignored, while plugins run: it kills the groups and then ends by that signal. Only then, so nothing
    changes without plugins. The price: a start that hangs, from a dead network drive for example, cannot be interrupted by
    them until it returns. The lookup can, it comes before that. Nothing helps against `SIGKILL`; a helper process that watches us was not found worth it.
- **No arguments, stdout discarded**, stderr in the run log, its end in the warning if the plugin fails. The working directory is
  the home, never the worktree, which could then not be removed on Windows. No arguments also means that there is nothing to
  quote for `cmd.exe` when the plugin is a batch file. The document says all there is to say; an argument can be added later.
- **Failures are a warning on stderr and in the run log.** Not in the `--json` document: it is printed already, and an agent
  that saw an error there would repair a healthy pod.
- **Lookup.** The first directory of `PATH` with an executable file, on Windows with an extension in the order of `PATHEXT` as far
  as it can be started without a shell (`.com`, `.exe`, `.bat`, `.cmd`). `bp` looks itself and starts an absolute path: `std` would
  also search its own directory and the system's. Entries that are not absolute are skipped, as they mean the current directory,
  and so are those in the worktree and its main checkout: `npm run` puts `node_modules/.bin` first. As it may do that in one
  worktree to bring up or clean another, the worktree around the current directory and its main checkout count, too. The price:
  plugins kept in a repository are not found from within it. That gives a warning, so nobody has to guess.
- **No recursion.** `BRANCHPOD_PLUGIN` names the plugins that a `bp` runs under, and none of them is told what it does
  itself. Other plugins are. So a chain of plugins that call `bp` ends, at the latest when each has had its turn.

### Editor and IDE plugins

The contract is designed for editor integrations from day one; the plugins themselves are built one at a
time, driven by real use:

1. **Orca** first — used daily by the author, so it validates the contract.
2. **VS Code** second — the largest audience and an open API: pods and services in a tree view, logs in
   the Output panel, status bar item, up / down actions.
3. **JetBrains** on demand — a single plugin covers PhpStorm, IntelliJ IDEA, WebStorm and the rest of the
   platform, but it is the most expensive to build and maintain.

What the contract must provide for them: `bp status --json`, a change stream
([`bp events --json`](#bp-events)), and stable identifiers for pods, services and resources.

Plugins live in this repository under `integrations/<name>` (one pull request can change the contract and
every client), each with its own toolchain and release channel (VS Code Marketplace, JetBrains Marketplace,
the Orca plugin catalog).

The [Orca plugin](../../integrations/orca/README.md) (#28) set these rules, which hold for the next ones as well:

- It uses the `--json` documents and `events` alone: no text output, nothing from the home of `bp`.
- It changes nothing by itself: `up` and `down` run only when a person asks for them. So it does not open a log tab on
  `service.started` either, as was planned: with several pods that is a flood of tabs nobody asked for.
- `down` asks first, naming the worktree, the copied files and the commands whose teardown runs. When the answer comes
  it looks again, and asks anew if the pod is not the one that was asked about. An answer names its question, so that a
  press on one that was replaced does not count for the new one. `gc`, `prune` and a
  "restart" are not offered: the first two act beyond one pod, the last would hide a `down`.
- A command that exits with `2` and prints no document is one that this `bp` does not know, so `bp` is too old. The
  version is not compared: `--version` is text.
- Without `events` it still works, looking at the pods when asked.
- An editor may keep variables of the user's shell from its plugins. With another `BRANCHPOD_HOME` or another Docker a
  `down` can hit what belongs to another pod, as the pods of a worktree have the same id in every home. So both can be set
  for the plugin, and it runs nothing while a setting is wrong. `up` and `down` refuse a worktree with a pod in another home
  (see "The mark"), but not one that uses another Docker.
- `tests/recorded.rs` holds this build to the documents that the tests of the plugin play.

## Implementation

- **Rust.** A single binary with no runtime; first-class access to Windows APIs (Job Objects, named
  pipes, junctions); argument-array process spawning by default; paths as OS strings.
- **Supported operating systems:** Windows 10 and 11, macOS, Linux. The floor is what Rust requires
  of its targets at our MSRV (1.89), per the rustc platform support page; `bp` adds no older-OS
  workarounds:
  - Windows: 10+ (Server 2016+) since Rust 1.78 for the `*-pc-windows-*` targets. CI runs
    `windows-latest`, a Windows Server image; Windows 10 itself is not tested.
  - macOS: 11.0+ (Big Sur) on Apple silicon, 10.12+ (Sierra) on x86_64. CI runs `macos-latest`
    (Apple silicon).
  - Linux (glibc): kernel 3.2+ on x86_64, 4.1+ on ARM64, glibc 2.17+. CI runs `ubuntu-latest`.
- **TOML config.** `branchpod.toml` is read from the worktree (each branch carries its own version);
  `branchpod.local.toml` is read from the main checkout (git-ignored files do not exist in a fresh
  worktree) and layered on top: tables merge key by key, arrays are replaced. Without a project file the
  local file alone is the configuration and must set `version` itself, so `bp` works for a project whose
  team does not commit a config; with neither file it is an error naming both places. Chosen over YAML for the
  absence of implicit typing (`no`, `0755`) and significant indentation, and for comment-preserving edits
  (`toml_edit`) needed by future `bp init` / `bp config set`. The schema has a required `version`.
- **Variables** are written `{{name}}` (`port.<name>`, `command.<name>.stdout`, `command.<name>.file`, `pod.id`,
  ...). An unknown name is an error, never an empty string.
- **Filters** are written `{{name | filter}}`: left to right, without arguments, each from string to string.
  The variable is checked first; an unknown or empty filter (`{{a || b}}`) is an error.
  - `json` escapes a value for use inside a JSON string (`"`, `\` and U+0000 to U+001F, RFC 8259). It adds
    **no quotes**, so that the value can be a part of one: `"{{worktree | json}}/src"`. The result also fits
    a TOML basic string, unless the value contains U+007F.
  - `slash` writes a Windows path with `/`: `C:/work/feature-x`, `//server/share`. A value that starts with
    `\\?\UNC\server\share` (how a worktree on a network share is spelled) becomes `//server/share` too. Any
    other `\\?\` path in a value is an error on Windows, since `/` is not a separator there. On Unix it
    changes nothing: `\` is an ordinary character of a file name. Combined, `slash` comes first:
    `{{worktree | slash | json}}`.
  - Text of another tool that happens to be a valid reference, such as `{{ branch | json }}`, used to be an
    error and is now rendered: write `{{{{ branch | json }}`, or set `vars = false` for the file.
  - Rejected: a variable per spelling (`worktree.slash`), which multiplies with every path.
- **Literal `{{`** is written `{{{{`, in command arguments and templates alike, for tools that use the same
  brackets (Go templates in `docker` / `podman --format`, `kubectl -o go-template`, Helm):
  `["docker", "inspect", "-f", "{{{{.Config.Image}}", "app"]` passes `{{.Config.Image}}`. Input is read
  left to right, so `{{{{{{port.web}}}}` renders as `{{8003}}`. Only the opening bracket has an escape: a
  `}}` outside a reference is already literal, and making `}}}}` mean `}}` would silently change valid
  text such as minified JSON (`{"a":{"b":{"c":{}}}}`). `{{{{` was an error before, so the escape changes
  no working config. Rejected: `{{ "{{" }}` (verbose, needs quote-aware parsing and escaped quotes in TOML)
  and a backslash (collides with Windows paths such as `C:\{{pod.id}}`).
- **Ledger** is JSON Lines per pod in the user data directory (`$BRANCHPOD_HOME` overrides it); a torn last
  line is tolerated, corruption elsewhere is reported. Pods are found by their recorded worktree path, so
  a deleted worktree is still found.
- **The home is always absolute.** A relative `$BRANCHPOD_HOME` (or default) is made absolute once, against
  the directory `bp` is called from, and not canonicalized: the home need not exist yet. An empty value
  means "not set".
- **Pod id** is `<slug>-<8 hex of the path hash>`, limited to `[a-z0-9-]` for use in labels.
- The binary is installed as `branchpod`; `bp` is an optional alias (see "Name").
- **Releases.** A tag `v<version>` on a commit of `main` makes CI build the Windows binary and attach it, with its
  SHA256, to a draft; publishing is done by hand. Only the job that makes the draft can write, and it runs no code
  of the project. The C runtime is linked statically: a clean Windows does not have `VCRUNTIME140.dll`. The
  binary is not signed; the hash next to it shows a damaged download, not where the file comes from.

## Name

`branchpod`, short binary `bp` (optional alias: `bp` is taken on crates.io by a clipboard tool, so the
installer must not overwrite an existing `bp`).

Rejected: `grove` (taken; neighbour project grove-wt), `branchbox` (active neighbour project with the same
idea, macOS/Linux, devcontainer/compose — a useful reference), `bb` (babashka), `workfork` ("fork"
suggests repository or process forks).

## Prior art

- worktrunk — worktree manager with hooks, `copy-ignored` with reflink, experimental `tether`; no resource
  ledger or gc for hook-created resources.
- grove-wt — worktree creation, task DAG, CoW copy, btrfs subvolumes; no services, ports or gc.
- BranchBox — per-feature devcontainer / compose environments; cleans its compose project, not standalone
  volumes/networks; no Windows.
