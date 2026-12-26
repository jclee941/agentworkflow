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
- Park with `swarm_wait{since:N}` (`PostToolUse` tracks board messages and `VERDICT: PASS|FAIL` automatically). On quota limits: switch Gemini tier via `swarm{action:"model"}` (`neon`↔`carbon`, `helium`↔`hydrogen`). Land `share`/`branch` commits before `kill` (`PreToolUse` denies killing unlanded workers). Post `[done] <summary>` (no `@`) before replying.

## 2. Independent Verification (Native Gemini Only)
- After non-trivial multi-file/PR edits, verify via read-only `@verifier` (`model:"gemini-4-neon-xhigh"`) inside `swarm` (or an Antigravity Gemini read-only reviewer subagent with `model:"gemini-4-neon-xhigh"` outside `swarm`) and fix valid P0/P1/P2 findings. Never use DeepSeek, `codex`, or `claude-*` for reviews.
- `PreToolUse` guards `gh pr create` / `pull_request_create` on failed verification, issue/PR conflicts, and duplicates (manage global policy with `agentwf config status|set`).

## 3. Autonomous Completion Loop
- Run checks directly or with `set -o pipefail` (no `|| true`).
- Progress cleanly across phases (`explore → plan → implement → verify → review → ship → done`), clearing plan checkboxes, unlanded workers, verifier failures, and quality findings; respect Stop hooks (`agentwf pause` only if externally blocked).

## 4. GitHub Milestones (Strict Keep-Current)
- Sync/check live open milestones (`agentwf milestone sync` or `gh api 'repos/{owner}/{repo}/milestones?state=open&per_page=100'`) when cache is missing or stale before filing or claiming issues/PRs.
- Assign every actionable issue and PR to the active operational milestone (`gh api -X PATCH repos/{owner}/{repo}/issues/<n> -F milestone=<m>` or `agentwf milestone assign --apply`); PR milestone MUST match its `Closes #<n>` issue milestone.
- Skip permanent ledger/state issues (`improvement-loop-ledger`, `improvement-loop-state`, or `milestone_exclude_issues`).
- Keep milestones current: close completed (`open_issues == 0`: `agentwf milestone close --number <m>`); roll/migrate overdue (`due_on < today`: `agentwf milestone update --number <m> --due YYYY-MM-DD`); create next milestone when none fits (`agentwf milestone create`); run `agentwf milestone audit --strict` during triage/sweeps.
- Auto-enforced on Stop whenever open milestones exist (`require_milestone` defaults to `auto`; set `false` only to opt out).

## 5. GitHub Duplicate Issue & Active Work Guard
- Before filing a new issue or opening a parallel PR, run `agentwf issue check-dup --title "..." --refresh` (or follow `[github-dup]` hints / `agentwf issue sync`).
- Never file a duplicate open issue or open a second PR closing an issue (`Closes #<n>`) or modifying files already targeted by an open PR without coordinating or closing the duplicate.
- Run `agentwf issue audit --strict` during triage sweeps; if a flagged match is intentionally distinct, run `agentwf issue ack-dup -c <id> --number <n>`.
