# `agentworkflow` — Project Instructions

## Runtime & Stack
- Rust (edition 2021, MSRV 1.75+) single native binary (`agentwf`) with minimal compile-time dependencies (`serde`, `serde_json` only; zero external runtime dependencies).
- Synchronous `PreInvocation` / `PostToolUse` / `Stop` hooks target **<5ms** cold-start latency and MUST stay under **15ms** on the critical path.
- Always truncate Unicode/Korean strings on UTF-8 char boundaries, never byte indices.

## Strict Antigravity Protojson Compliance
- `hooks.json` handler stdout MUST strictly match Antigravity's documented camelCase schemas (`SessionStart` / `PreInvocationHookResult` / `PostToolUse` / `Stop` `{"decision": "continue", "reason": "..."}`).
- All output structs MUST use `#[serde(deny_unknown_fields, rename_all = "camelCase")]`; never emit unknown top-level keys (e.g., `additionalContext`), because Antigravity deserializes strictly and drops the entire output on unknown keys.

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
