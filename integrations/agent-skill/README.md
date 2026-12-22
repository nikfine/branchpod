# Agent skill

[`branchpod/SKILL.md`](branchpod/SKILL.md) teaches a coding agent to use `branchpod` in your project. It needs
`branchpod` 0.4.0 or newer on `PATH`. The agent learns when to inspect a pod, resume it without teardown,
run a foreground command and ask before deleting data.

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

This project uses `branchpod` 0.4.0 or newer. Read `.agents/skills/branchpod/SKILL.md` before using or changing
a worktree environment, diagnosing a hook, or creating, moving or removing a worktree.

For `status`, `up`, `down` and `gc`, require the hook's visibility of the supervisor process and control channel.
If unsure, stop and request access. Start with `branchpod status --json` inside the target worktree; from
elsewhere pass its root explicitly to `status`, `config` and `down` and verify `pod.worktree`.
Use `branchpod ls --json` to find pods and `branchpod usage --json` to check capacity for another pod.
Do not assume a running service is ready.
Keep secrets out of arguments and redact logs before sharing. Check for data loss before `down`; never run
`gc` or `prune --yes` without explicit approval.
```
