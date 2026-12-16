# Agent skill

[`branchpod/SKILL.md`](branchpod/SKILL.md) teaches a coding agent to use `branchpod` in your project. It needs
`branchpod` 0.3.0 or newer.

## Install

Copy the directory `branchpod` into your project and commit it, so that every worktree has it:

| Agent | Directory |
|---|---|
| Claude Code | `.claude/skills/branchpod/` |
| Codex, Gemini CLI, GitHub Copilot | `.agents/skills/branchpod/` |

For all your projects instead, use the same directory in your home. The skill is versioned with `branchpod`: copy it
again after an upgrade.

## Agents without skills

Copy it to `.agents/skills/branchpod/` all the same, and add this to `AGENTS.md`, `CLAUDE.md` or whatever file your
agent reads:

```markdown
## Worktree environment

This project uses `branchpod` for ports, copied files, containers and dev servers of a git worktree. Read
`.agents/skills/branchpod/SKILL.md` and follow it before you need a port, URL, dev server or its logs, and before you
create, move or remove a worktree. Never run `branchpod down` without having read it.
```
