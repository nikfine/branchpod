// The contract of the panel and the worker. The worker decides what there is to see, the panel draws it.

export type ToolState = 'starting' | 'ready' | 'missing' | 'too_old' | 'schema' | 'failed'
/** `unsupported`: this branchpod has no `events`. `retrying`: the stream ended and will be started again. */
export type LiveState = 'starting' | 'on' | 'unsupported' | 'retrying' | 'schema'

export type Service = { name: string; state: string; exit: string | null }
export type Port = { name: string; port: number }

/** The last `up` or `down` that this plugin ran for a worktree. */
export type Operation = {
  kind: 'up' | 'down'
  /** Of the worktree. */
  path: string
  state: 'running' | 'done' | 'failed'
  title: string
  details: string[]
}

export type Pod = {
  id: string
  /** Of the workspace, or the last part of the path if Orca has none for it. */
  name: string
  worktree: string | null
  /** Whether Orca has a workspace for it, which can be opened, also with a terminal in it. */
  workspace: boolean
  /** As `branchpod ls` has it: healthy, degraded, busy, orphaned, unknown, or something newer. */
  state: string
  unfinished: 'up' | 'down' | 'other' | null
  services: Service[]
  ports: Port[]
  problems: string[]
  hint: string | null
  operation: Operation | null
}

/** The workspace that Orca shows. */
export type Current = {
  state:
    | 'looking'
    | 'none'
    | 'not_local'
    | 'not_a_worktree'
    | 'no_config'
    | 'config_invalid'
    | 'failed'
    | 'no_pod'
    | 'pod'
  name: string | null
  path: string | null
  /** For people: what is the matter, unless there is a pod. */
  message: string
  pod: Pod | null
  /** Of a worktree without a pod. */
  operation: Operation | null
}

/** A `down` that waits for a person to confirm it. */
export type Confirmation = {
  /** Of the question. The answer names it, as another question may have come since it was drawn. */
  id: string
  pod: string
  name: string
  worktree: string
  files: string[]
  commands: string[]
  /** That it takes the place of another question, and why, so that the person looks again. */
  note: string | null
  /** What else there is to think of. */
  warning: string | null
}

export type Usage = {
  pods: number
  max: number | null
  /** Why another pod does not fit; `null` if it does, or if that is not known. */
  full: string | null
}

export type View = {
  tool: { state: ToolState; message: string }
  live: { state: LiveState; message: string }
  usage: Usage
  current: Current
  others: Pod[]
  /** Operations on worktrees that are neither of a pod nor open. */
  results: Operation[]
  confirm: Confirmation | null
}

declare module 'orca' {
  interface PluginRequests {
    /** What there is to see now. Looks again in the background. */
    'view.get': { output: View }
    /** Looks again, and tries a branchpod that was missing or too old once more. */
    'view.refresh': { output: View }
    /** Starts `up` for the worktree at `path`; the view tells how it goes. */
    'pod.up': { input: { path: string }; output: null }
    /** Asks for the confirmation of a `down`. Deletes nothing. */
    'down.ask': { input: { pod: string }; output: null }
    'down.cancel': { output: null }
    /** Starts the `down` that was asked for. Refused if that is not the open question any more, or if nobody can
     *  have read it yet. If the pod has changed since, it is asked for once more instead. */
    'down.confirm': { input: { question: string }; output: null }
    /** Removes the result of the last `up` or `down` from the view. */
    'operation.dismiss': { input: { path: string }; output: null }
    /** Shows the workspace of the pod in Orca. */
    'workspace.open': { input: { pod: string }; output: null }
    'logs.open': { input: { pod: string; service: string }; output: null }
    /** Puts the number of the port with this name on the clipboard. Fails if that did not go well. */
    'port.copy': { input: { pod: string; name: string }; output: null }
  }
  interface PluginPanelEvents {
    'view.changed': View
  }
}
