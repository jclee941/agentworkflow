# `agentworkflow` — Project Instructions

## Runtime & Stack
- Python 3.12+ **stdlib-only core** (`json`, `pathlib`, `re`, `subprocess`, `argparse`, `unittest`). Do not add third-party runtime dependencies to the hook path; synchronous `PreInvocation` / `PostToolUse` / `Stop` hooks MUST stay under **15ms** on the critical path.

## Strict Antigravity Protojson Compliance
- `hooks.json` handler stdout MUST strictly match Antigravity's documented camelCase schemas (`SessionStart` / `PreInvocationHookResult` / `PostToolUse` / `Stop` `{"decision": "continue", "reason": "..."}`).
- Never emit unknown top-level keys (e.g., `additionalContext`); Antigravity deserializes strictly and drops the entire output on unknown keys.

## Loop-Breaker & Fail-Open Invariants
- `Stop` hooks MUST allow stopping immediately when:
  - `terminationReason != "NO_TOOL_CALL"` (never trap `USER_CANCELED`, `ERROR`, `MAX_TOKEN_BUDGET_EXCEEDED`, `MAX_FORCED_INVOCATIONS`, `TERMINAL_*`, `INJECTED_RESPONSE`)
  - pure question / read-only turn with no dirty files and no active Boulder
  - `continuation_count >= max_continuations` (default `3`)
  - state is `paused` (`agentwf pause`)
- Always fail open on corrupt state, malformed stdin JSON, or unexpected I/O errors so hooks never wedge an active session.

## Anti-Bloat Rule
- Never bundle custom MCP servers (LSP, Git-Bash, etc.), duplicate memory databases/silos, or 20 hardcoded personas/roles.
- Compose natively with Antigravity `swarm`, T3 Code `delegate_task`, and central `1MCP`.

## Verification & Safety
- Run `python3 -m unittest discover -s tests -v` on every change and ensure 100% pass.
- Never modify live `~/.gemini/config/hooks.json` or `~/.codex/hooks.json` during tests or development; use temporary directories and `install --dry-run`.
