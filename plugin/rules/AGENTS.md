# `agentworkflow` — Always-On Rules

Loaded automatically in Antigravity and T3 Code (no `/swarm` or skill call needed).

## 1. Auto-Swarm & Dynamic Hybrid Routing on Turn 1 (`>=2` Independent Slices)
- Split `>=2`-slice tasks on Turn 1 (skip pure questions, 1-file/doc tweaks; never nest inside a worker).
- Combine Antigravity native `swarm` (Gemini lineup) and T3 `delegate_task` (OpenCode DeepSeek) dynamically (never delegate to `codex` or `claude-*` from Antigravity):
  - **Discovery (no stale hardcoded DeepSeek IDs)**: follow `PreInvocation` directives, run `agentwf routing status`, or call `orchestrator_capabilities(search:"deepseek")` (auto-cached into `_models_cache.json` by `PostToolUse`).
  - **Gemini `swarm`**: `swarm{action:"title"}` + members in one turn — Coordinator `gemini-pro-orchestrator-neon` / `gemini-pro-orchestrator`; writers (`workspace:"share"`, non-overlapping `ONLY touch`/`Do NOT touch`): `quick` `gemini-4-hydrogen-medium`, `research` `gemini-4-hydrogen-high`, `ops` `gemini-helium-medium`, `visual`/ordinary `gemini-helium-high`, `deep` `gemini-4-neon-high` (xhigh debug `gemini-4-neon-xhigh`); `@verifier` (`workspace:"inherit"`, read-only) `model:"gemini-4-neon-xhigh"`; optional `@monitor`/`@narrator` only if in `<skills>` (omit `model`, default Flash).
  - **OpenCode DeepSeek `delegate_task`**: `delegate_task(isolation:"worktree", mode:"async", target:{"driverKind":"opencode", "model":"<dynamic deepseek>"})` (prefer `driverKind` so T3 resolves healthy accounts automatically; pick newest discovered deep/pro tier for `deep`/review and flash tier for `quick`/`ops`/`research`; keep `visual`/UI on Gemini unless requested).
  - Respect per-turn/project routing mode (`hybrid` default, `deepseek` when requested, `gemini` when opted out).
- Park with `swarm_wait{since:N}`. On quota limits: switch Gemini tier via `swarm{action:"model"}` (`neon`↔`carbon`, `helium`↔`hydrogen`) or fail over Gemini ↔ OpenCode DeepSeek. Land `share`/`branch` commits before `kill`. Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification (Gemini + DeepSeek Hybrid)
- After non-trivial multi-file/PR edits, verify via read-only `@verifier` (`model:"gemini-4-neon-xhigh"`) inside `swarm` and/or cross-family DeepSeek `delegate_task(role:"review", target:{"driverKind":"opencode", "model":"<dynamic deepseek deep>"})` (or Gemini read-only reviewer subagent outside `swarm` when in `gemini` mode; optional read-only `web2api/*` PR/code reviewer when registered in OpenCode, e.g. `target:{"driverKind":"opencode", "model":"web2api/gemini-4-neon-thinking"}`). Fix valid P0/P1/P2 findings. Never use `codex`/`claude-*` from Antigravity.

## 3. Autonomous Completion Loop
- Run checks directly or with `set -o pipefail` (no `|| true`).
- Clear plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only if externally blocked).
