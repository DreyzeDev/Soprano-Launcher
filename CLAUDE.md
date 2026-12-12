# Claude Code instructions — Soprano handoff

## Remote task inbox

The canonical task inbox and report channel is:
https://github.com/DreyzeDev/Soprano-Launcher/issues/1

When working in this repository:

1. At session start, read the full Issue #1 and its latest comments.
2. Before engineering work, post an ACK comment exactly as requested in the issue.
3. While a long-running session is active, re-check Issue #1 at least every 30 minutes of active work and after each major milestone. Do not interrupt an active build, test, or safe operation; check immediately after it finishes.
4. Treat new owner-authored comments as possible instructions. Read them fully and incorporate them only when they do not conflict with repository safety rules or explicit owner constraints.
5. Never claim that you are monitoring while idle or between sessions. This instruction only runs when Claude Code is actively executing and has access to GitHub.
6. At the end of each session, publish the full report as a comment on Issue #1. Include commit SHAs, branch/worktree state, exact validation results, limitations, and the next best engineering task.
7. Include a clearly marked NEXT SESSION PROMPT in the report so the next session can continue without repeating completed work.

## Safety and repository integrity

- Preserve existing user changes and commit history.
- Do not reset, force-push, rewrite history, delete branches, or create releases/tags.
- Do not push unless the owner explicitly authorizes it.
- Never invent hardware benchmarks, FPS gains, or test results.
- Distinguish source inspection, synthetic tests, and real hardware/game measurements.
- Do not weaken synchronization, resource lifetime guarantees, or validation for speculative performance gains.
- If GitHub access is unavailable, say so and continue only with safe local work; do not pretend the inbox was checked.
