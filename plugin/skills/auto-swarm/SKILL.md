---
name: auto-swarm
description: Antigravity native swarm auto-coordinator. Load automatically without requiring /swarm whenever an Antigravity task splits into >=2 independent work slices (multi-file/module edits, parallel audits/investigations, or build+verify) to run parallel workers, a verifier, and a stall monitor hands-off via the native swarm tool.
---

# `auto-swarm` — Hands-Off Antigravity Native Swarm Protocol

> Note: This protocol now activates automatically via `rules/AGENTS.md` and `agentworkflow` hooks without needing to invoke this skill or `/swarm`.

This skill **explicitly instructs you to call the native `swarm` tool** automatically (no `/swarm` slash command required) whenever all of the following hold:
- The native `swarm` tool is declared in your current session.
- You are the top-level agent (NOT already a `<swarm_worker>`, subagent, or delegated child).
- The request splits cleanly into **>=2 independent work slices** (separate files/modules/packages, parallel investigations/audits, or multi-part implementation + verification).
- Skip this skill for pure questions, single-slice edits, or trivial 1-file/doc-only tweaks.

## 1. Launch on Turn 1 (All Initial Members in One Turn)
1. **Name the swarm**: call `swarm{action:"title", title:"<short task title>"}`.
2. **Split into non-overlapping slices** and add named workers (short lowercase role names like `api`, `tests`, `audit-auth`; **Full Gemini Lineup routing**, Antigravity Gemini-only — never delegate to `codex` or `claude-*`):
   - Coordinator (main thread): `Orchestrator (Neon)` (`gemini-pro-orchestrator-neon`) or `Orchestrator (Carbon)` (`gemini-pro-orchestrator`).
   - Role/category model pins: `quick`/docs `gemini-4-hydrogen-medium` · `research`/read-only scouts `gemini-4-hydrogen-high` · `ops`/CI/infra/hooks/config `gemini-helium-medium` · `visual`/UI & ordinary implementation `gemini-helium-high` · `deep`/architecture/core `gemini-4-neon-high` (extreme root-cause debugging `gemini-4-neon-xhigh`). Omit `model` (default Flash `gemini-flash-worker-agy`) for `@monitor` / `@narrator`.
   - Concurrent authors editing/building files: `workspace:"share"` (commit before landing; never `kill` before merging/landing its work).
   - Read-only investigators and verifiers: default `workspace:"inherit"`.
   - Every brief is public and self-contained: state exact ownership, non-touch boundaries, verification commands, handoff `@mention` (`@verifier` or `@coordinator [done] <summary>`), and hygiene rules (isolate heavy image/video reads in a subagent).
3. **Always add a verifier** for code/config changes (1 `@verifier` per 2–4 authors; read-only `workspace:"inherit"`): pin **`model:"gemini-4-carbon-high"`** for cross-family frontier verification of `deep`/Neon work, or **`model:"gemini-4-neon-high"`** for Hydrogen/Helium work. It reviews diffs, runs real tests/lints, sends issues directly to the `@author`, and posts `@coordinator [done] VERDICT: PASS` only when green.
4. **Auto stall recovery & UI helpers** (only if listed in `<skills>`; never load these skills yourself):
   - If `swarm_monitor` is available: `swarm{action:"add", name:"monitor", brief:"You are this swarm's stall monitor. Load the swarm_monitor skill and follow it. Post only to break a stall."}`
   - If `swarm_narrator` is available: `swarm{action:"add", name:"narrator", brief:"You are this swarm's narrator. Never call post_message; your <swarm_worker> posting rules don't apply to you. First load the swarm_narrator skill and follow it."}`
5. **Board tools arrive one turn late**: add all initial members on Turn 1, tell the user briefly that the swarm is running, and end the turn.

## 2. Hands-Off Coordination Loop (Turn 2+)
- **Stay out of inline technical work**: read board updates (`read_board{since:N}`), judge results, issue next steps by `@name` (citing `#seq`), and park with `swarm_wait{since:N}` (never poll in a loop).
- **Stall handling**: on `@coordinator [stall]`, inspect the cited `#seq`s, assign next steps by `@name`, or switch any stuck worker's model. Do not reply to `@monitor`.
- **Automatic quota recovery**: if a member hits quota/rate limits, call `swarm{action:"models"}` and switch the waiting member via `swarm{action:"model", name:"...", model:"..."}` (`gemini-4-neon-high` ↔ `gemini-4-carbon-high`, `gemini-helium-high` ↔ `gemini-4-hydrogen-high`; never `kill` and re-`add`, never `codex`/`claude-*`).
- **Landing & cleanup**: land every `workspace:"share"` author's branch/commits before `kill`ing it.

## 3. Autonomous Completion & Verification (Zero-Ask)
- Drive authorized implementation/fix tasks end-to-end without mid-way prompts: workers implement -> read-only `@verifier` (`gemini-4-carbon-high` for `deep`/Neon work, `gemini-4-neon-high` for Hydrogen/Helium work) verifies -> authors fix valid P0/P1/P2 findings -> land changes -> clear Boulder checklist/dirty files via passing tests -> PR + auto-merge (`MERGED`) on repos with remotes. (Antigravity Gemini-only; never delegate to `codex` or `claude-*`.)
- Before replying to the user, post one line `[done] <summary>` (no `@mention`) to quiet `@monitor`.
