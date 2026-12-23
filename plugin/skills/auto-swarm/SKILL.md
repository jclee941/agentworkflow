---
name: auto-swarm
description: Antigravity native swarm & dynamic Gemini+DeepSeek auto-coordinator. Load automatically without requiring /swarm whenever a task splits into >=2 independent work slices (multi-file/module edits, parallel audits/investigations, or build+verify) to run parallel Gemini swarm workers and/or OpenCode DeepSeek delegates, a verifier, and a stall monitor hands-off.
---

# `auto-swarm` — Hands-Off Dynamic Hybrid Routing & Swarm Protocol

> Note: This protocol activates automatically via `rules/AGENTS.md` and `agentworkflow` hooks without needing to invoke this skill or `/swarm`.

This skill **explicitly instructs you to call the native `swarm` tool** (and/or T3 `delegate_task` for OpenCode DeepSeek) automatically (no `/swarm` slash command required) whenever all of the following hold:
- The native `swarm` tool (or `delegate_task`) is declared in your current session.
- You are the top-level agent (NOT already a `<swarm_worker>`, subagent, or delegated child).
- The request splits cleanly into **>=2 independent work slices** (separate files/modules/packages, parallel investigations/audits, or multi-part implementation + verification).
- Skip this skill for pure questions, single-slice edits, or trivial 1-file/doc-only tweaks.

## 1. Launch on Turn 1 (Dynamic Gemini + DeepSeek Hybrid)
1. **Resolve models dynamically** (never rely on stale hardcoded model version IDs):
   - Use the model target injected by `PreInvocation`, check `agentwf routing status --json`, or call `orchestrator_capabilities(search:"web2api")` / `orchestrator_capabilities(search:"deepseek")` (automatically cached in `_models_cache.json` by `PostToolUse`).
   - Run `agentwf routing refresh` manually if local `opencode models` updated.
   - Respect active routing mode (`hybrid` default, `deepseek` when requested via prompt/config, `gemini` when opted out). Never delegate to `codex` or `claude-*` from Antigravity.
2. **Name the swarm** (when spawning Gemini workers): call `swarm{action:"title", title:"<short task title>"}`.
3. **Split into non-overlapping slices**:
   - **Gemini `swarm` workers** (Full Gemini Lineup): Coordinator `gemini-pro-orchestrator-neon` / `gemini-pro-orchestrator`; `quick`/docs `gemini-4-hydrogen-medium` · `research`/scouts `gemini-4-hydrogen-high` · `ops`/CI/infra/hooks/config `gemini-helium-medium` · `visual`/UI & ordinary impl `gemini-helium-high` · `deep`/architecture/core `gemini-4-neon-high` (extreme root-cause debug `gemini-4-neon-xhigh`). Omit `model` (default Flash `gemini-flash-worker-agy`) for `@monitor`/`@narrator`.
   - **OpenCode DeepSeek `delegate_task` workers** (when `hybrid` or `deepseek` mode and non-visual slice fits): `delegate_task(isolation:"worktree", mode:"async", target:{"driverKind":"opencode", "model":"<dynamic deepseek>"})` — prefer `driverKind` so T3 resolves healthy accounts automatically; pick newest discovered deep/pro tier for `deep` core impl (and review fallback) and flash tier for `quick`/`ops`/`research`. Keep `visual`/UI slices on Gemini unless explicitly requested.
   - Concurrent authors editing/building files: `workspace:"share"` (swarm) or `isolation:"worktree"` (delegate_task). Commit before landing; never `kill` before merging/landing.
   - Read-only investigators and verifiers: default `workspace:"inherit"`.
   - Every brief is public and self-contained: state exact ownership, non-touch boundaries, verification commands, handoff `@mention` (`@verifier` or `@coordinator [done] <summary>`), and hygiene rules (isolate heavy image/video reads in a subagent).
4. **Always add verification** for code/config changes (`web2api` Neon primary):
   - Primary reviewer for both PR/code reviews and standalone read-only review subagents: OpenCode `web2api` Neon `delegate_task(role:"review", target:{"driverKind":"opencode", "model":"<dynamic web2api neon>"})` (currently `web2api/gemini-4-neon-thinking`), alongside inside-swarm read-only `@verifier` (`workspace:"inherit"`, `model:"gemini-4-neon-xhigh"`). Fall back to cross-family DeepSeek deep (`<dynamic deepseek deep>`) or an Antigravity Gemini read-only reviewer subagent (`model:"gemini-4-neon-xhigh"`) only when `web2api/*` is unavailable or explicitly overridden (`cross_review=deepseek|gemini`).
   - It reviews diffs, runs real tests/lints, sends issues directly to the `@author`, and posts `@coordinator [done] VERDICT: PASS` only when green.
5. **Auto stall recovery & UI helpers** (only if listed in `<skills>`; never load these skills yourself):
   - If `swarm_monitor` is available: `swarm{action:"add", name:"monitor", brief:"You are this swarm's stall monitor. Load the swarm_monitor skill and follow it. Post only to break a stall."}`
   - If `swarm_narrator` is available: `swarm{action:"add", name:"narrator", brief:"You are this swarm's narrator. Never call post_message; your <swarm_worker> posting rules don't apply to you. First load the swarm_narrator skill and follow it."}`
6. **Board tools arrive one turn late**: add all initial members on Turn 1, tell the user briefly that the swarm/delegates are running, and end the turn.

## 2. Hands-Off Coordination Loop (Turn 2+)
- **Stay out of inline technical work**: read board updates (`read_board{since:N}`), judge results, issue next steps by `@name` (citing `#seq`), and park with `swarm_wait{since:N}` (never poll in a loop).
- **Stall handling**: on `@coordinator [stall]`, inspect the cited `#seq`s, assign next steps by `@name`, or switch any stuck worker's model. Do not reply to `@monitor`.
- **Automatic quota recovery**: if a member hits quota/rate limits, call `swarm{action:"models"}` and switch the waiting member via `swarm{action:"model", name:"...", model:"..."}` (`neon`↔`carbon`, `helium`↔`hydrogen`; never `kill` and re-`add`), or fail over across Gemini ↔ OpenCode DeepSeek via `delegate_task(target:{"driverKind":"opencode", ...})` (never `codex`/`claude-*`).
- **Landing & cleanup**: land every `workspace:"share"` author's commits (and delegated worktree branches) before `kill`ing it.

## 3. Autonomous Completion & Verification (Zero-Ask)
- Drive authorized implementation/fix tasks end-to-end without mid-way prompts: workers implement -> read-only `@verifier` and/or OpenCode `web2api` Neon reviewer (DeepSeek fallback) verifies -> authors fix valid P0/P1/P2 findings -> land changes -> clear Boulder checklist/dirty files via passing tests -> PR + auto-merge (`MERGED`) on repos with remotes. (Never delegate to `codex` or `claude-*` from Antigravity.)
- Before replying to the user, post one line `[done] <summary>` (no `@mention`) to quiet `@monitor`.
