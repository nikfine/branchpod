// Which pod belongs to which workspace: Orca and branchpod may spell the path of a worktree differently.
import { realpath } from 'node:fs'

export type Workspace = { id: string; name: string; path: string }

/** Equal for two spellings of a path. For comparison only: branchpod gets paths as they are. */
export function pathKey(path: string, platform: string = process.platform): string {
  if (platform !== 'win32') {
    const plain = path.length > 1 ? path.replace(/\/+$/, '') : path
    // macOS takes both forms of an accented letter for the same name; Linux does not.
    return platform === 'darwin' ? plain.normalize('NFC') : plain
  }
  return path
    .replaceAll('/', '\\')
    .replace(/^\\\\\?\\UNC\\/i, '\\\\')
    .replace(/^\\\\\?\\/, '')
    .replace(/\\+$/, '')
    .toLowerCase()
}

/** Whether branchpod on this computer can work on a workspace: not on one behind SSH or in WSL. */
export function isLocal(workspace: { path: string; hostId: string | null }, platform: string = process.platform): boolean {
  if (workspace.hostId !== null && workspace.hostId !== 'local') return false
  if (platform !== 'win32') return true
  return !workspace.path.startsWith('/') && !/^\\\\(\?\\UNC\\)?wsl(\.localhost|\$)\\/i.test(workspace.path.replaceAll('/', '\\'))
}

/** The path as the file system has it, with links, short names and letter case resolved, as branchpod
 *  records it; `null` if there is nothing. */
export function realPath(path: string): Promise<string | null> {
  return new Promise((resolve) => realpath.native(path, (error, real) => resolve(error ? null : real)))
}

/** The workspace of each pod, by pod id. The file system is asked only if spelling alone does not tell. */
export async function matchPods(
  pods: readonly { id: string; worktree: string | null }[],
  workspaces: readonly Workspace[],
  resolvePath: (path: string) => Promise<string | null> = realPath,
  platform: string = process.platform
): Promise<Map<string, Workspace>> {
  const matched = new Map<string, Workspace>()
  let open = pods.flatMap((pod) => (pod.worktree === null ? [] : { id: pod.id, key: pathKey(pod.worktree, platform) }))
  const take = (key: string, workspace: Workspace): boolean => {
    const pod = open.find((one) => one.key === key)
    if (!pod) return false
    matched.set(pod.id, workspace)
    open = open.filter((one) => one !== pod)
    return true
  }
  const rest = workspaces.filter((workspace) => !take(pathKey(workspace.path, platform), workspace))
  if (open.length === 0) return matched
  const real = await Promise.all(rest.map((workspace) => resolvePath(workspace.path)))
  rest.forEach((workspace, i) => {
    const path = real[i]
    if (path) take(pathKey(path, platform), workspace)
  })
  return matched
}
