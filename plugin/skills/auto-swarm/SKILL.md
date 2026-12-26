---
name: auto-swarm
description: Antigravity native swarm auto-coordinator (Full Gemini Lineup + read-only @verifier, optional opt-in DeepSeek workers). Load automatically without requiring /swarm whenever a task splits into >=2 independent work slices (multi-file/module edits, parallel audits/investigations, or build+verify) to run parallel Gemini swarm workers, a verifier, and a stall monitor hands-off.
---

# `auto-swarm` — Hands-Off Native Swarm Protocol

> Note: This protocol activates automatically via `rules/AGENTS.md` and `agentworkflow` hooks without needing to invoke this skill or `/swarm`.

This skill **explicitly instructs you to call the native `swarm` tool** automatically (no `/swarm` slash command required) whenever all of the following hold:
- The native `swarm` tool is declared in your current session.
- You are the top-level agent (NOT already a `<swarm_worker>`, subagent, or delegated child).
- The request splits cleanly into **>=2 independent work slices** (separate files/modules/packages, parallel investigations/audits, or multi-part implementation + verification).
- Skip this skill for pure questions, single-slice edits, or trivial 1-file/doc-only tweaks.

## 1. Launch on Turn 1 (Native Gemini Swarm Default)
1. **Name the swarm**: call `swarm{action:"title", title:"<short task title>"}`.
2. **Split into non-overlapping slices** (Full Gemini Lineup; never delegate to `codex` or `claude-*` from Antigravity):
   - Coordinator (main thread): `Orchestrator (Neon)` (`gemini-pro-orchestrator-neon`) or `Orchestrator (Carbon)` (`gemini-pro-orchestrator`).
   - Role/category model pins: `quick`/docs `gemini-4-hydrogen-medium` · `research`/read-only scouts `gemini-4-hydrogen-high` · `ops`/CI/infra/hooks/config `gemini-helium-medium` · `visual`/UI & ordinary implementation `gemini-helium-high` · `deep`/architecture/core `gemini-4-neon-high` (extreme root-cause debugging `gemini-4-neon-xhigh`). Omit `model` (default Flash `gemini-flash-worker-agy`) for `@monitor` / `@narrator`.
   - Concurrent authors editing/building files: `workspace:"share"` (commit before landing; never `kill` before merging/landing its work).
   - Read-only investigators and verifiers: default `workspace:"inherit"`.
   - Every brief is public and self-contained: state exact ownership, non-touch boundaries, verification commands, handoff `@mention` (`@verifier` or `@coordinator [done] <summary>`), and hygiene rules (isolate heavy image/video reads in a subagent).
3. **Optional OpenCode DeepSeek workers (explicit opt-in only)**:
   - Only when explicitly requested via prompt (`"딥시크로"`) or configured via `agentwf routing set --mode hybrid|deepseek`, non-visual slices may run via `delegate_task(isolation:"worktree", mode:"async", target:{"driverKind":"opencode", "model":"<dynamic deepseek>"})` (discover models via `PreInvocation`, `agentwf routing status --json`, or `orchestrator_capabilities(search:"deepseek")`; run `agentwf routing refresh` if local `opencode models` updated). Keep `visual`/UI slices on Gemini unless explicitly requested.
4. **Always add a verifier** for code/config changes (Native Gemini Only):
   - Add read-only `@verifier` (`workspace:"inherit"`, `model:"gemini-4-neon-xhigh"`) inside `swarm` (1 `@verifier` per 2–4 authors), or run an Antigravity Gemini read-only reviewer subagent (`model:"gemini-4-neon-xhigh"`) outside `swarm`. Never use DeepSeek, `codex`, or `claude-*` for reviews.
   - It reviews diffs, runs real tests/lints, sends issues directly to the `@author`, and posts `@coordinator [done] VERDICT: PASS` only when green.
5. **Auto stall recovery & UI helpers** (only if listed in `<skills>`; never load these skills yourself):
   - If `swarm_monitor` is available: `swarm{action:"add", name:"monitor", brief:"You are this swarm's stall monitor. Load the swarm_monitor skill and follow it. Post only to break a stall."}`
   - If `swarm_narrator` is available: `swarm{action:"add", name:"narrator", brief:"You are this swarm's narrator. Never call post_message; your <swarm_worker> posting rules don't apply to you. First load the swarm_narrator skill and follow it."}`
6. **Board tools arrive one turn late**: add all initial members on Turn 1, tell the user briefly that the swarm is running, and end the turn.

## 2. Hands-Off Coordination Loop (Turn 2+)
- **Stay out of inline technical work**: read board updates (`read_board{since:N}`), judge results, issue next steps by `@name` (citing `#seq`), and park with `swarm_wait{since:N}` (automatically tracks board messages and verdicts; never poll in a loop).
- **Stall handling**: on `@coordinator [stall]`, inspect the cited `#seq`s, assign next steps by `@name`, or switch any stuck worker's model. Do not reply to `@monitor`.
- **Automatic quota recovery**: if a member hits quota/rate limits, call `swarm{action:"models"}` and switch the waiting member via `swarm{action:"model", name:"...", model:"..."}` (`neon`↔`carbon`, `helium`↔`hydrogen`; never `kill` and re-`add`).
- **Landing & cleanup**: land every `workspace:"share"` author's commits (and any opted-in delegated worktree branches) before `kill`ing it (`PreToolUse` denies killing unlanded workers).

## 3. Autonomous Completion & Verification (Zero-Ask)
- Drive authorized implementation/fix tasks end-to-end without mid-way prompts: workers implement -> read-only `@verifier` (or Antigravity Gemini read-only reviewer subagent) verifies -> authors fix valid P0/P1/P2 findings -> land changes -> clear Boulder checklist/dirty files via passing tests -> PR + auto-merge (`MERGED`) on repos with remotes. (Never use DeepSeek, `codex`, or `claude-*` for reviews.)
- Before replying to the user, post one line `[done] <summary>` (no `@mention`) to quiet `@monitor`.
