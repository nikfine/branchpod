# Orca plugin

Shows the pods of your [Orca](https://github.com/stablyai/orca) workspaces, and brings them up and down.

- **Panel** in the right sidebar: the pod of the current workspace first, then all others in this branchpod home, with
  their state, services and ports. A button opens a port in the browser, another one the log of a service in a new
  terminal tab. For a workspace without a pod it says why, or offers to bring one up.
- **Status bar**: how many pods there are and how many may be (`pods 2/4`), as a warning when another one does not fit.
- **Command palette**: bring up, take down, follow the log, look again, each for the current workspace.
- **Notifications**: a service ended by itself, or `up` was refused at the limit.

The plugin brings nothing up or down by itself.

**`down` deletes** copied files with every edit made to them, and runs the teardown of the commands in your
configuration, which may delete containers and their data. So the plugin asks first and names the worktree, the files and
the commands. The palette command only opens that question; the answer is given in the panel.

## Requirements

- Orca 1.4.326 or newer, the desktop app.
- `branchpod` on the `PATH` that Orca has. Restart Orca after installing it.
- `branchpod` 0.5.0 or newer for a live view. With 0.4.0, which has no `events`, the panel says so and shows only what it
  finds when you open or refresh it, switch the workspace or use its buttons. It then has no notifications of services
  that ended, and lists services only for the current workspace.

## Install

From a checkout of this repository:

```
orca plugin install ./integrations/orca
```

Orca lists what the plugin may do and prints the command that approves it. To work on the plugin, use
`orca plugin dev load ./integrations/orca` instead; for its tests see
[CONTRIBUTING.md](../../CONTRIBUTING.md#checking-the-orca-plugin).

## What it may do

The plugin runs `branchpod`, and Orca lets only a *trusted worker* run programs: a process with the access of your user
account, not a sandbox. Beyond that it asks for:

| Capability | What for |
|---|---|
| `workspace:read` | Which workspace is open, and the paths of all, to find the pod of each |
| `terminal:send` | Opening a terminal tab with `branchpod logs -f <service>`. It types into no other terminal |
| `notifications:show` | The two notifications above |

It runs `ls`, `status`, `usage` and one `events` to look, and `up` and `down` when you ask for them. It reads their
`--json` output only, never the files of the branchpod home, and sends nothing anywhere.

## Limits

- **Workspaces of this computer only**, not those behind SSH or in WSL.
- **The environment of a plugin is not that of your shell.** Orca passes on only a few variables, so `BRANCHPOD_HOME`,
  `BP_MAX_PODS`, `BP_MIN_FREE_MEMORY`, `DOCKER_HOST` and those that your own commands need do not reach `branchpod` here.
  With another `BRANCHPOD_HOME` in your shell, the plugin shows other pods than your terminal. Put limits into the
  configuration.
- **On Windows, an `up` or `down` ends when Orca quits or reloads the plugin** in the middle of it. The pod is then shown
  as unfinished, and `down` clears it up. Services that run already are not affected.
- That another `branchpod` command is at work on a pod may show late or not at all, as its start is no event. Its end
  shows within 30 seconds. What happened while the connection to `branchpod events` was lost is shown, but not notified.
- How many pods may be is known only while a worktree with a branchpod configuration is open.
- A log opens in the background: Orca lets a plugin focus a terminal only with a wider capability. The palette cannot
  open a port, as Orca allows a plugin to open the browser only right after a press in a panel.
- Ports open as `http://localhost:<port>`: `branchpod` knows no scheme or path.
- `gc`, `prune` and a "restart" are left to the command line, because they delete more than one confirmation can name.
