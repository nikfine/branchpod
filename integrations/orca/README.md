# Orca plugin

Shows the pods of your [Orca](https://github.com/stablyai/orca) workspaces, and brings them up and down.

- **Panel** in the right sidebar: the pod of the current workspace first, then all others in this branchpod home, with
  their state, services and ports. The dot before the name is green for a healthy pod; any other state has a word below
  the name, and the expanded card of a degraded pod says what is wrong. The icons after the name take a pod down and
  bring a degraded one up again; the one at the right expands or collapses the card. The card of the current workspace
  is expanded and all others are collapsed, unless you choose otherwise; Orca keeps your choice. A press on the path of
  another pod opens its workspace. A press on a port copies its number, and a button opens the log of a service in a
  new terminal tab. For a workspace without a pod the panel says why, or offers to bring one up.
- **Status bar**: how many pods there are and how many may be (`pods 2/4`), as a warning when another one does not fit.
  A press shows the panel and looks again.
- **Command palette**: show the panel; bring up, take down, follow the log, look again, each for the current workspace.
- **Notifications**: a service ended by itself, or `up` was refused at the limit.

The plugin brings nothing up or down by itself.

**`down` deletes** copied files with every edit made to them, and runs the teardown of the commands in your
configuration, which may delete containers and their data. So the plugin asks first and names the worktree, the files and
the commands. The palette command only opens that question; the answer is given in the panel, and counts only for the
question that was on the screen. If the pod has changed by then, the plugin asks again. It
[cannot tell in every case](#limits), so do not make the pod anew elsewhere while the question is open.

> **Do you set `BRANCHPOD_HOME`, `XDG_DATA_HOME` (Linux), `DOCKER_HOST` or `DOCKER_CONTEXT` for your terminals?** Do
> not use the plugin before you have [set them for it as well](#settings): it can delete containers of your pods.

## Requirements

- Orca 1.4.326 or newer, the desktop app.
- `branchpod` on the `PATH` that Orca has. Restart Orca after installing it.
- `branchpod` 0.5.0 or newer for a live view. With 0.4.0, which has no `events`, the panel says so and shows only what it
  finds when you open or refresh it, switch the workspace or use its buttons. It then has no notifications of services
  that ended, and lists services only for the current workspace and for degraded pods.

## Install

From a checkout of this repository:

```
orca plugin install ./integrations/orca
```

Orca lists what the plugin may do and prints the command that approves it. To work on the plugin, use
`orca plugin dev load ./integrations/orca` instead; for its tests see
[CONTRIBUTING.md](../../CONTRIBUTING.md#checking-the-orca-plugin).

## Settings

Orca does not hand your variables on to a plugin, only a fixed few such as `PATH` and the home directory. What
`branchpod` or the commands of your configuration need besides has to be set in Orca's Settings, under this plugin:

- **Branchpod home**: what `BRANCHPOD_HOME` is in your terminals, as a full path. If they set `XDG_DATA_HOME` on Linux
  instead, the directory `branchpod` in it. Nothing is filled in for `~`, `%NAME%` or `$NAME`. A path with a mistake
  looks like a home without pods, so check that the panel shows the same pods as `branchpod ls`.
- **Environment**: any others, one `NAME=value` per line, for example `DOCKER_HOST`, `DOCKER_CONTEXT`, `BP_MAX_PODS` or
  `BP_MIN_FREE_MEMORY`. Orca stores it as plain text, so keep secrets out of it.

**If your terminals use another home or another Docker than the plugin, it can delete the containers of your pods.** With
another home it shows no pod for a worktree that has one and offers to bring one up. `branchpod` 0.5.0 refuses that and
names the other home: set it here. Version 0.4.0 does not, and 0.5.0 cannot tell if 0.4.0 made the pod. Then `up` may fail
because the names are taken. The `down` that comes next runs its teardown for those same names, as the pods of a worktree
have the same id in every home: the containers of the pod from your terminal are gone, and the answer is still "Nothing is
left". With another Docker, `down` can say the same while the containers go on running in the one it did not ask.

The `up` may just as well go through: a `create` that accepts a container which is there already, as
`docker compose up -d` does, gives the other home a healthy pod with the containers of the first. Nothing tells the plugin
that they are not its own, and `down` deletes them with their data.

After a change the plugin starts over with the new settings. It runs nothing while one of them is wrong. The terminal of
a log is one of your own, so it uses the variables of your shell.

On Windows the plugin adds `ProgramFiles` if Orca leaves it out, because Docker looks there for `docker compose`.

## What it may do

The plugin runs `branchpod`, and Orca lets only a *trusted worker* run programs: a process with the access of your user
account, not a sandbox. Beyond that it asks for:

| Capability | What for |
|---|---|
| `workspace:read` | Which workspace is open, and the paths of all, to find the pod of each |
| `workspace:write` | Opening the workspace of a pod when you press its path. Orca has no smaller capability for that: this one also covers renaming workspaces, hiding projects, focusing terminals, opening files and running Orca's own commands, none of which the plugin does |
| `terminal:send` | Opening a terminal tab with `branchpod logs -f <service>`. It types into no other terminal |
| `notifications:show` | The two notifications above |
| `settings:own` | Reading its own two settings |

It runs `ls`, `status`, `usage` and one `events` to look, and `up` and `down` when you ask for them. It reads their
`--json` output only, never the files of the branchpod home, and sends nothing anywhere.

Orca has no method for a plugin to show its panel. So when you press the item in the status bar or choose "Show the pods"
in the palette, and only then, the plugin runs the `orca` program of the Orca that it runs in, by the full path that Orca
gives it and without a shell: `orca plugin list --json` to find its own key, and `orca plugin open <key> --panel pods`. If
that does not work within 10 seconds, it only looks again, and `orca plugin logs <key>` says why.

Orca lets no plugin write to the clipboard. So when you press a port, and only then, the plugin runs a program of your
system, by its full path and without a shell, and gives it the number of the port and nothing else:

- Windows: `clip.exe` in `System32`;
- macOS: `/usr/bin/pbcopy`;
- Linux: `/usr/bin/wl-copy`, and if that is missing or fails, `/usr/bin/xclip`.

## Limits

- **Workspaces of this computer only**, not those behind SSH or in WSL.
- **The environment of a plugin is not that of your shell**: see [Settings](#settings).
- **On Windows, an `up` or `down` ends when Orca quits, updates or reloads the plugin** in the middle of it, for example
  while an image is downloaded for the first time. Do not quit Orca before it is done. The pod is then shown as
  unfinished, and `down` cannot always clear it up: a `docker run` that was under way may still make its container after
  that, and nobody has recorded its id. A `destroy` that uses the output of `create` then fails each time, `up` refuses the
  worktree, and the container has to be removed by hand. Give containers a name with the pod in it, such as
  `bp-{{pod.id}}`, and use that name in `destroy`. Then `down` finds them.
- **`down` may take a pod that was made anew after the question.** With live events the plugin drops the question then.
  Without them, as with 0.4.0 or while the connection is lost, it has only what `status` says when you answer. A new pod
  with the same names, without services and with commands that print nothing looks like the old one, and goes with its
  data. Even with events a moment is left between that last look and the start of `down`.
- That another `branchpod` command is at work on a pod may show late or not at all, as its start is no event. Its end
  shows within 30 seconds. What happened while the connection to `branchpod events` was lost is shown, but not notified.
- How many pods may be is known only while a worktree with a branchpod configuration is open.
- A log opens in the background: the plugin does not switch to it.
- Orca has tooltips only for buttons. So the full path of a pod is not shown for the open workspace, nor for a pod that
  has no workspace in Orca, until you are asked about taking it down.
- A port is only copied, not opened: `branchpod` does not know what listens there.
- On Linux, copying a port needs `wl-copy` (package `wl-clipboard`) or `xclip` in `/usr/bin`. Orca does not hand on what
  tells them the display, so set it in [Environment](#settings): `DISPLAY` and often `XAUTHORITY` for `xclip`, and
  `WAYLAND_DISPLAY` for `wl-copy` unless it is `wayland-0`. If no program does it, the panel says so with the number of
  the port.
- `gc`, `prune` and a "restart" are left to the command line, because they delete more than one confirmation can name.
