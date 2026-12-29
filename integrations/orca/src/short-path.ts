/** Fits one line of a card in a panel of usual width, with room to spare for a narrower one. */
const LONGEST = 36

/** The end of a path, which tells more than its start: `…\project\worktree`. Whole directories are left out; only a
 *  last name that is too long by itself is cut. */
export function shortPath(path: string, longest = LONGEST): string {
  const length = (some: string): number => [...some].length
  if (length(path) <= longest) return path
  // Elsewhere than on Windows a name may have a backslash in it.
  const unix = path.startsWith('/')
  const separator = unix ? '/' : '\\'
  const names = path.split(unix ? '/' : /[\\/]/).filter(Boolean)
  let end = names.pop() ?? path
  if (length(end) + 2 > longest) {
    // Not with an accent whose letter is gone.
    return `…${[...end].slice(1 - longest).join('').replace(/^\p{M}+/u, '')}`
  }
  for (let name = names.pop(); name !== undefined; name = names.pop()) {
    const more = `${name}${separator}${end}`
    if (length(more) + 2 > longest) break
    end = more
  }
  return `…${separator}${end}`
}
