# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity, Codex, and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm on Turn 1 (`>=2` Independent Slices)
- Split top-level tasks with `>=2` independent slices immediately on Turn 1 via native `swarm` (skip pure questions, single-slice edits, or trivial 1-file/doc tweaks; never nest inside a worker/child).
- Call `swarm{action:"title"}` and add initial members in one turn:
  - Concurrent writers: `workspace:"share"`, strict non-overlapping ownership (`ONLY touch` / `Do NOT touch`).
  - `@verifier`: `workspace:"inherit"`, read-only, posts `VERDICT: PASS` or `VERDICT: FAIL`.
  - Optional `@monitor` / `@narrator` only when listed in `<skills>`.
- Park with `swarm_wait{since:N}` (no polling). Land `share`/`branch` commits (`git cherry-pick` or `git merge`) before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Cross-Provider Review (T3 Code)
- After non-trivial multi-file/PR edits (including landed swarm work), run `delegate_task(role:"review", mode:"async")` on a peer provider (`codex` <-> `antigravity`) and fix valid P0/P1/P2 findings.

## 3. Autonomous Completion Loop
- Run verification directly or under `set -o pipefail`; never mask failures with `|| true` or trailing commands.
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only when externally blocked).
