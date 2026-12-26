# `agentworkflow` — Project Instructions

## Runtime & Stack
- Rust (edition 2021, MSRV 1.75+) single native binary (`agentwf`) with minimal compile-time dependencies (`serde`, `serde_json` only; zero external runtime dependencies).
- Synchronous `PreInvocation` / `PostToolUse` / `Stop` hooks target **<5ms** cold-start latency and MUST stay under **15ms** on the critical path.
- Always truncate Unicode/Korean strings on UTF-8 char boundaries, never byte indices.

## Strict Antigravity Protojson & Codex Hook Compliance
- `hooks.json` handler stdout MUST strictly match Antigravity's documented camelCase schemas (`SessionStart` / `PreInvocationHookResult` / `PostToolUse` / `Stop` `{"decision": "continue", "reason": "..."}`) and Codex schemas via `agentwf hook --codex` (`SessionStart` / `UserPromptSubmit` / `PostToolUse` / `Stop` `{"decision": "block", "reason": "..."}`).
- All output structs MUST use `#[serde(deny_unknown_fields, rename_all = "camelCase")]` (or `#[serde(deny_unknown_fields)]` for flat Codex outputs); never emit unknown top-level keys (e.g., `additionalContext` on Antigravity), because strict deserialization drops the entire output.

## CLI Surface (Phases 1–8)
- Core state: `status`, `init [--plan PATH]`, `pause`, `resume`, `done`, `clear (-c ID | --all | --older-than DAYS)`
- Plan loop: `plan status|bind|clear` (`plan_file` in state, auto-bound on plan file edits; fenced code blocks ignored)
- Swarm ledger: `swarm status|clear` (`SwarmTracking` in `state.swarm`, zero-skill `plugin/rules/AGENTS.md`, unlanded/verifier/overlap gates, `git push`/range/refspec landing, strict ownership path filtering, progressive stall escalation)
- Dynamic routing: `routing status|refresh|set|clear-cache` (`src/routing.rs`, global `~/.config/agentworkflow/routing.json`, project `.agentworkflow.json` `routing`, `_models_cache.json` auto-synced from `orchestrator_capabilities`, default `mode="gemini"` native Gemini `swarm` + `@verifier` `gemini-4-neon-xhigh`, explicit opt-in OpenCode DeepSeek `delegate_task` workers via `"딥시크로"` or `mode=hybrid|deepseek`; reviews always use native Gemini `@verifier`; legacy `cross_review`/`review_*` keys safely ignored fail-open)
- GitHub issues, duplicates & templates: `issue status|link [--milestone VALUE]|sync|check-dup|audit [--strict]|ack-dup|clear|templates` (`IssueTracking` in `state.issues`, `src/dup.rs`, `_github_work_cache.json` with default `3600`s TTL / `work_cache_ttl_secs`, `[github-dup]` hints, hard-collision & optional `>=0.60` duplicate gates, `.github/` template discovery & directive injection)
- GitHub milestones: `milestone status|list|sync|create|update|close|assign [--apply]|audit [--strict] [--exclude-label LABEL]|clear` (`MilestoneCacheStore` `_milestones_cache.json` with default `21600`s TTL / `milestone_cache_ttl_secs`, pure-Rust `.git/config` repo detection, `{owner}/{repo}` placeholder resolution, passive `PostToolUse` caching + `gh issue view`/`gh pr view`/`link_pull_request` backfill, cold/stale cache directive hints, PR <-> `Closes #<n>` milestone parity & closed-milestone Stop checks, zero subprocesses in hooks; `gh` invoked only by `list --refresh|sync|create|update|close|assign --apply|audit`)
- PR/review gate: `pr status|set [--milestone VALUE]|review|clear` (`PrTracking` in `state.pr`, backward-compatible via `#[serde(default)]`, tracks `review_model` & milestone, `gh pr create` response URL extraction, explicit verdict check on `task_status`)
- Metrics & overrides: `stats [--json] [--reset]` (`_metrics.json`), `.agentworkflow.json` (`disabled`, `max_continuations`, `extra_verify_commands`, `ignore_dirty_paths`, `require_peer_review`, `require_pr_merged`, `require_issue_link`, `inject_github_templates`, `require_milestone` (`auto`/`true`/`false`), `inject_github_milestones`, `milestone_exclude_issues`, `milestone_exclude_labels` default `["improvement-loop-ledger", "improvement-loop-state"]`, `milestone_cache_ttl_secs` default `21600`, `check_github_duplicates` default `true`, `require_no_duplicates` (`null`/`true`/`false`), `work_cache_ttl_secs` default `3600`, `check_comment_slop`, `disable_quality_guard`, `require_swarm_verifier`, `routing`)
- Verification parser & hook hardening: `detect_tool_result_error` (structured exit codes & leading shell header), `is_ephemeral_or_external_edit_path` (brain/external filtering on write & read), `final_clause_verification_segments` (`|` allowed only under unconditional `set -o pipefail`, while `final_clause_safe_and_segments` stays strict for PR/issue/swarm detection), unconditional `set -e` multi-clause support (`errexit_safe_and_segments`), non-execution verification flag rejection (`--help`, `-h`, `--version`, `-V`, `--no-run`, `--collect-only`, `--dry-run`, `make -n`, while preserving `-v` verbose and `bash -n`), async/in-flight verification tracking (`pending_verifications`, `ShellOutcome::Running`, Codex `exec_command` `session_id` + `write_stdin` completion, Antigravity backgrounded `run_command` non-premature pass), post-build failed-verification Stop guard (`last_verification_ok == Some(false)` blocks Stop even with empty `dirty_files`, fail-open on read-only/zero-edit sessions), post-edit approval invalidation (`record_edit_with_input` clears `pr.review_status="approved"`, `pr.review_task_id`, `swarm.verifier_passed`, and `pending_verifications`), same-prompt new-turn continuation reset (`last_turn_id` comparison + clearing `pending_continuation=false` on all Stop allow-paths), `src/quality.rs` `LineLexState` lexical scanner (`code_part` vs `comment_part`), `src/github.rs` `extract_json_value_from_text` leading `Working...` spinner tolerance, and `detect_harness_notification` (PR merged/closed/update, session resume, delegated task update, inter-thread message)
- Hooks & install: `hook [--codex] <Event>`, `install (--dry-run|--apply|--uninstall) [--target antigravity|codex|all]` (verified `tar.zst` backup + `rules/AGENTS.md` bundle validation + non-destructive Codex merge + `InstallReport.notes` for Codex `.hook-trust` and new-session reload)

## Loop-Breaker & Fail-Open Invariants
- `Stop` hooks MUST allow stopping immediately when:
  - `terminationReason != "NO_TOOL_CALL"` (never trap `USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED`, `MAX_FORCED_INVOCATIONS`, `TERMINAL_*`, `INJECTED_RESPONSE`)
  - pure question / read-only turn with no dirty files and no active Boulder
  - `continuation_count >= max_continuations` (default `3`)
  - state is `paused` (`agentwf pause`)
- Always fail open on corrupt state, malformed stdin JSON, panics, or unexpected I/O errors so hooks never wedge an active session.

## Anti-Bloat Rule
- Never bundle custom MCP servers (LSP, Git-Bash, etc.), duplicate memory databases/silos, or 20 hardcoded personas/roles.
- Compose natively with Antigravity `swarm`, T3 Code `delegate_task`, and central `1MCP`.

## Verification & Safety
- Run `cargo test`, `cargo build --release`, and `./target/release/agentwf install --dry-run` on every change and ensure 100% pass with zero warnings.
- Never modify live `~/.gemini/config/hooks.json`, `~/.gemini/config/plugins`, or `~/.codex/hooks.json` during tests or development; use temporary directories and `install --dry-run`.
