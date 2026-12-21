# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm on Turn 1 (`>=2` Independent Slices)
- Split top-level tasks with `>=2` independent slices immediately on Turn 1 via native `swarm` (skip pure questions, single-slice edits, or trivial 1-file/doc tweaks; never nest inside a worker/child).
- Call `swarm{action:"title"}` and add initial members in one turn:
  - Concurrent writers: `workspace:"share"`, strict non-overlapping ownership (`ONLY touch` / `Do NOT touch`).
  - `@verifier`: `workspace:"inherit"`, read-only, posts `VERDICT: PASS` or `VERDICT: FAIL`.
  - Optional `@monitor` / `@narrator` only when listed in `<skills>`.
- Park with `swarm_wait{since:N}` (no polling). Land `share`/`branch` commits (`git cherry-pick` or `git merge`) before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification (Antigravity-Only)
- After non-trivial multi-file/PR edits, verify via read-only `@verifier` inside native `swarm` (or an Antigravity-only read-only reviewer subagent outside `swarm`) and fix valid P0/P1/P2 findings. Never delegate to `codex`.

## 3. Autonomous Completion Loop
- Run verification directly or under `set -o pipefail`; never mask failures with `|| true` or trailing commands.
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only when externally blocked).
