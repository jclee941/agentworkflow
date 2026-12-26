# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm on Turn 1 (`>=2` Independent Slices)
- Split `>=2`-slice tasks on Turn 1 via native `swarm` (skip pure questions, 1-file/doc tweaks; never nest inside a worker).
- Call `swarm{action:"title"}` + add members in one turn (Full Gemini Lineup; never delegate to `codex` or `claude-*` from Antigravity):
  - Coordinator: `gemini-pro-orchestrator-neon` or `gemini-pro-orchestrator`.
  - Writers (`workspace:"share"`, non-overlapping `ONLY touch`/`Do NOT touch`): `quick` `gemini-4-hydrogen-medium`, `research` `gemini-4-hydrogen-high`, `ops` `gemini-helium-medium`, `visual`/ordinary `gemini-helium-high`, `deep` `gemini-4-neon-high` (xhigh debug `gemini-4-neon-xhigh`).
  - `@verifier` (`workspace:"inherit"`, read-only): `model:"gemini-4-neon-xhigh"`; posts `VERDICT: PASS|FAIL`.
  - Optional `@monitor`/`@narrator` only if in `<skills>` (omit `model`, default Flash).
- **Optional OpenCode DeepSeek workers (explicit opt-in only)**: Only when explicitly requested in the prompt (`"딥시크로"`) or configured via `agentwf routing set --mode hybrid|deepseek`, run non-visual slices via `delegate_task(isolation:"worktree", mode:"async", target:{"driverKind":"opencode", "model":"<dynamic deepseek>"})` (discover models via `PreInvocation`, `agentwf routing status`, or `orchestrator_capabilities(search:"deepseek")`; keep `visual`/UI on Gemini unless requested).
- Park with `swarm_wait{since:N}`. On quota limits: switch Gemini tier via `swarm{action:"model"}` (`neon`↔`carbon`, `helium`↔`hydrogen`). Land `share`/`branch` commits before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification (Native Gemini Only)
- After non-trivial multi-file/PR edits, verify via read-only `@verifier` (`model:"gemini-4-neon-xhigh"`) inside `swarm` (or an Antigravity Gemini read-only reviewer subagent with `model:"gemini-4-neon-xhigh"` outside `swarm`) and fix valid P0/P1/P2 findings. Never use DeepSeek, `codex`, or `claude-*` for reviews.

## 3. Autonomous Completion Loop
- Run checks directly or with `set -o pipefail` (no `|| true`).
- When a repo defines open milestones, assign new/claimed actionable issues & PRs to the active operational milestone (match PR milestone to `Closes #<n>`, skip permanent ledger/state issues) and keep them current (`agentwf milestone sync|audit`).
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only if externally blocked).
