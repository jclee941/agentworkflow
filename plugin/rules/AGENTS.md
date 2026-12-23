# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm & Dynamic Hybrid Routing on Turn 1 (`>=2` Independent Slices)
- Split `>=2`-slice tasks on Turn 1 (skip pure questions, 1-file/doc tweaks; never nest inside a worker).
- Combine Antigravity native `swarm` (Gemini lineup) and T3 `delegate_task` (OpenCode DeepSeek) dynamically (never delegate to `codex` or `claude-*` from Antigravity):
  - **Discovery (no stale hardcoded model IDs)**: follow `PreInvocation` directives, run `agentwf routing status`, or call `orchestrator_capabilities(search:"web2api")` / `orchestrator_capabilities(search:"deepseek")` (auto-cached into `_models_cache.json` by `PostToolUse`).
  - **Gemini `swarm`**: `swarm{action:"title"}` + members in one turn — Coordinator `gemini-pro-orchestrator-neon` / `gemini-pro-orchestrator`; writers (`workspace:"share"`, non-overlapping `ONLY touch`/`Do NOT touch`): `quick` `gemini-4-hydrogen-medium`, `research` `gemini-4-hydrogen-high`, `ops` `gemini-helium-medium`, `visual`/ordinary `gemini-helium-high`, `deep` `gemini-4-neon-high` (xhigh debug `gemini-4-neon-xhigh`); `@verifier` (`workspace:"inherit"`, read-only) `model:"gemini-4-neon-xhigh"`; optional `@monitor`/`@narrator` only if in `<skills>` (omit `model`, default Flash).
  - **OpenCode DeepSeek `delegate_task`** (implementation/research/ops): `delegate_task(isolation:"worktree", mode:"async", target:{"driverKind":"opencode", "model":"<dynamic deepseek>"})` (prefer `driverKind` so T3 resolves healthy accounts automatically; pick newest discovered deep/pro tier for `deep` core impl and flash tier for `quick`/`ops`/`research`; keep `visual`/UI on Gemini unless requested).
  - Respect per-turn/project routing mode (`hybrid` default, `deepseek` when requested, `gemini` when opted out).
- Park with `swarm_wait{since:N}`. On quota limits: switch Gemini tier via `swarm{action:"model"}` (`neon`↔`carbon`, `helium`↔`hydrogen`) or fail over Gemini ↔ OpenCode DeepSeek. Land `share`/`branch` commits before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification & Read-Only Review Subagents (`web2api` Neon Primary)
- After non-trivial multi-file/PR edits — and for standalone read-only review subagents — use OpenCode **`web2api` Neon** first (`delegate_task(role:"review", target:{"driverKind":"opencode", "model":"<dynamic web2api neon>"})`, currently `web2api/gemini-4-neon-thinking`), alongside inside-swarm read-only `@verifier` (`model:"gemini-4-neon-xhigh"`). Fall back to cross-family DeepSeek deep (`<dynamic deepseek deep>`) or an Antigravity Gemini read-only reviewer subagent (`model:"gemini-4-neon-xhigh"`) only when `web2api/*` is unavailable or explicitly overridden (`cross_review=deepseek|gemini`). Fix valid P0/P1/P2 findings. Never use `codex`/`claude-*` from Antigravity.

## 3. Autonomous Completion Loop
- Run checks directly or with `set -o pipefail` (no `|| true`).
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only if externally blocked).
