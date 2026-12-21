# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm on Turn 1 (`>=2` Independent Slices)
- Split `>=2`-slice tasks on Turn 1 via native `swarm` (skip pure questions, 1-file/doc tweaks; never nest inside a worker).
- Call `swarm{action:"title"}` + add members in one turn (Full Gemini Lineup, Gemini-only; never `codex`/`claude-*`):
  - Coordinator: `gemini-pro-orchestrator-neon` or `gemini-pro-orchestrator`.
  - Writers (`workspace:"share"`, non-overlapping `ONLY touch`/`Do NOT touch`): `quick` `gemini-4-hydrogen-medium`, `research` `gemini-4-hydrogen-high`, `ops` `gemini-helium-medium`, `visual`/ordinary `gemini-helium-high`, `deep` `gemini-4-neon-high` (xhigh debug `gemini-4-neon-xhigh`).
  - `@verifier` (`workspace:"inherit"`, read-only): `gemini-4-carbon-high` (`deep`/Neon) or `gemini-4-neon-high` (Hydrogen/Helium); posts `VERDICT: PASS|FAIL`.
  - Optional `@monitor`/`@narrator` only if in `<skills>` (omit `model`, default Flash).
- Park with `swarm_wait{since:N}`. On quota limits: `swarm{action:"model"}` (`neon`↔`carbon`, `helium`↔`hydrogen`). Land `share`/`branch` commits before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification (Gemini-Only)
- After non-trivial multi-file/PR edits, verify via read-only `@verifier` (`gemini-4-carbon-high` for `deep`/Neon, `gemini-4-neon-high` otherwise; or Gemini reviewer subagent outside `swarm`) and fix valid P0/P1/P2 findings. Never use `codex`/`claude-*`.

## 3. Autonomous Completion Loop
- Run checks directly or with `set -o pipefail` (no `|| true`).
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only if externally blocked).
