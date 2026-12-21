//! Strict Antigravity protojson lifecycle hook handlers (compile-time schema safety).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use crate::classifier::{classify_prompt, Classification};
use crate::config::{load_project_config, ProjectConfig};
use crate::metrics::{MetricEvent, MetricsStore};
use crate::pr::{apply_pr_event, detect_pr_or_review_tool_call, evaluate_pr_gate, PrGateConfig};
use crate::state::{
    is_turn_debounced, record_turn_debounce, truncate_chars, BoulderStore, LoadStatus,
    DEFAULT_MAX_CONTINUATIONS,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SystemMessageBody {
    pub system_message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ErrorMessageBody {
    pub user_message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum InjectStep {
    SystemMessage(SystemMessageBody),
    UserMessage(String),
    ErrorMessage(ErrorMessageBody),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SessionStartOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_steps: Option<Vec<InjectStep>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PreInvocationOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_steps: Option<Vec<InjectStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination_behavior: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PostInvocationOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_steps: Option<Vec<InjectStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination_behavior: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PostToolUseOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overwrite_result: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StopOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub const STRICT_SCHEMA_EVENTS: &[&str] = &[
    "PostInvocation",
    "PostToolUse",
    "PreInvocation",
    "SessionStart",
    "Stop",
];

fn validate_metadata(steps: Option<&[InjectStep]>) -> Vec<String> {
    let mut errs = Vec::new();
    if let Some(list) = steps {
        for (idx, step) in list.iter().enumerate() {
            if let InjectStep::SystemMessage(body) = step {
                if let Some(meta) = &body.metadata {
                    if !meta.is_object() {
                        errs.push(format!(
                            "injectSteps[{}].systemMessage.metadata must be an object",
                            idx
                        ));
                    }
                }
            }
        }
    }
    errs
}

/// Strictly validate hook output JSON against Antigravity's protojson schemas.
pub fn validate_hook_output(event: &str, value: &Value) -> Vec<String> {
    if !value.is_object() {
        return vec!["output must be a JSON object".to_string()];
    }
    match event {
        "SessionStart" => match serde_json::from_value::<SessionStartOutput>(value.clone()) {
            Ok(out) => validate_metadata(out.inject_steps.as_deref()),
            Err(e) => vec![format!("SessionStart schema error: {}", e)],
        },
        "PreInvocation" => match serde_json::from_value::<PreInvocationOutput>(value.clone()) {
            Ok(out) => {
                let mut errs = validate_metadata(out.inject_steps.as_deref());
                if let Some(tb) = out.termination_behavior.as_deref() {
                    if tb != "" && tb != "terminate" {
                        errs.push(format!("invalid PreInvocation terminationBehavior: {:?}", tb));
                    }
                }
                errs
            }
            Err(e) => vec![format!("PreInvocation schema error: {}", e)],
        },
        "PostInvocation" => match serde_json::from_value::<PostInvocationOutput>(value.clone()) {
            Ok(out) => {
                let mut errs = validate_metadata(out.inject_steps.as_deref());
                if let Some(tb) = out.termination_behavior.as_deref() {
                    if tb != "" && tb != "force_continue" && tb != "terminate" {
                        errs.push(format!(
                            "invalid PostInvocation terminationBehavior: {:?}",
                            tb
                        ));
                    }
                }
                errs
            }
            Err(e) => vec![format!("PostInvocation schema error: {}", e)],
        },
        "PostToolUse" => match serde_json::from_value::<PostToolUseOutput>(value.clone()) {
            Ok(_) => Vec::new(),
            Err(e) => vec![format!("PostToolUse schema error: {}", e)],
        },
        "Stop" => match serde_json::from_value::<StopOutput>(value.clone()) {
            Ok(out) => {
                let is_empty = value.as_object().map(|m| m.is_empty()).unwrap_or(true);
                if !is_empty && out.decision.is_none() {
                    vec!["Stop non-empty output requires string decision".to_string()]
                } else {
                    Vec::new()
                }
            }
            Err(e) => vec![format!("Stop schema error: {}", e)],
        },
        _ => vec![format!("unknown event: {}", event)],
    }
}

fn normalize_tool_name(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(stripped) = lower.strip_prefix("cortex_step_type_") {
        stripped.to_string()
    } else {
        lower
    }
}

pub const EDIT_TOOL_NAMES: &[&str] = &[
    "edit_file",
    "write_file",
    "replace_file_content",
    "multi_replace_file_content",
    "write_to_file",
    "apply_patch",
    "apply_edits",
    "mcp_agy-fast_fast_apply_edits",
    "fast_apply_edits",
];

pub const VERIFY_TOOL_NAMES: &[&str] = &[
    "run_command",
    "bash",
    "shell",
    "exec_command",
    "mcp_agy-fast_fast_run_checks",
    "fast_run_checks",
];

pub fn is_edit_tool(tool_name: &str) -> bool {
    let norm = normalize_tool_name(tool_name);
    EDIT_TOOL_NAMES.contains(&norm.as_str())
}

pub fn extract_edited_paths(args: &Value) -> Vec<String> {
    let Some(map) = args.as_object() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for key in ["Path", "path", "TargetFile", "file_path", "filename"] {
        if let Some(val) = map.get(key).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                paths.push(trimmed.to_string());
            }
        }
    }
    if let Some(edits) = map.get("edits").and_then(|v| v.as_array()) {
        for entry in edits {
            if let Some(obj) = entry.as_object() {
                let candidate = obj
                    .get("path")
                    .or_else(|| obj.get("Path"))
                    .and_then(|v| v.as_str());
                if let Some(p) = candidate {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                        paths.push(trimmed.to_string());
                    }
                }
            }
        }
    }
    paths
}

fn split_top_level_clauses(cmd: &str) -> Vec<String> {
    let mut clauses = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut in_comment = false;
    let mut at_comment_start = true;

    for ch in cmd.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    clauses.push(trimmed.to_string());
                }
                buf.clear();
                at_comment_start = true;
            }
            continue;
        }
        if escaped {
            buf.push(ch);
            escaped = false;
            at_comment_start = false;
            continue;
        }
        if ch == '\\' && !in_single {
            buf.push(ch);
            escaped = true;
            at_comment_start = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            at_comment_start = false;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            at_comment_start = false;
            continue;
        }
        if !in_single && !in_double && ch == '#' && at_comment_start {
            in_comment = true;
            continue;
        }
        if !in_single && !in_double && (ch == ';' || ch == '\n') {
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                clauses.push(trimmed.to_string());
            }
            buf.clear();
            at_comment_start = true;
            continue;
        }
        buf.push(ch);
        at_comment_start = !in_single && !in_double && (ch.is_whitespace() || ch == '&' || ch == '|');
    }
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        clauses.push(trimmed.to_string());
    }
    clauses
}

/// Shared `#`-comment-aware POSIX shell parser returning `&&`-chained segments
/// from the final `;`/`\n` clause only. Returns `None` when exit status may be
/// masked or malformed (`||`, `|`, standalone background `&`, leading `!`, or
/// empty/dangling `&&` operands). Redirections like `2>&1` and `&>` are allowed.
pub fn final_clause_safe_and_segments(cmd: &str) -> Option<Vec<String>> {
    let clauses = split_top_level_clauses(cmd);
    let final_clause = clauses.last()?;

    let chars: Vec<char> = final_clause.chars().collect();
    let mut segments = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut saw_and_and = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            buf.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' && !in_single {
            buf.push(ch);
            escaped = true;
            i += 1;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '|' {
                // Reject both `||` (short-circuit fallback) and `|` (pipeline masking exit code).
                return None;
            }
            if ch == '&' {
                if i + 1 < chars.len() && chars[i + 1] == '&' {
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    segments.push(trimmed.to_string());
                    buf.clear();
                    saw_and_and = true;
                    i += 2;
                    continue;
                }
                let prev = if i > 0 { Some(chars[i - 1]) } else { None };
                let next = chars.get(i + 1).copied();
                let is_redir = matches!(prev, Some('>') | Some('<')) || next == Some('>');
                if is_redir {
                    buf.push(ch);
                    i += 1;
                    continue;
                }
                // Standalone background `&` does not wait for command exit status.
                return None;
            }
        }
        buf.push(ch);
        i += 1;
    }
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        if saw_and_and {
            return None;
        }
    } else {
        segments.push(trimmed.to_string());
    }
    if segments.is_empty() || segments.iter().any(|s| s.trim_start().starts_with('!')) {
        return None;
    }
    Some(segments)
}

/// Only accept commands whose final `;`/`\n` clause guarantees every `&&`-chained
/// verification segment actually ran and succeeded.
fn final_clause_guarantees_verification(cmd: &str) -> bool {
    final_clause_safe_and_segments(cmd)
        .map(|segments| segments.iter().any(|s| segment_is_verification(s)))
        .unwrap_or(false)
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()))
}

fn cmd_basename(tok: &str) -> String {
    let unquoted = tok.trim_matches(|c| c == '"' || c == '\'');
    unquoted
        .rsplit('/')
        .next()
        .unwrap_or(unquoted)
        .to_ascii_lowercase()
}

fn segment_is_verification(segment: &str) -> bool {
    let raw_tokens: Vec<&str> = segment.split_whitespace().collect();
    let mut idx = 0usize;
    while idx < raw_tokens.len() {
        let tok = raw_tokens[idx];
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let base = cmd_basename(tok);
        if base == "env" || base == "command" || base == "exec" {
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= raw_tokens.len() {
        return false;
    }
    let bin = cmd_basename(raw_tokens[idx]);
    let rest: Vec<String> = raw_tokens[idx + 1..]
        .iter()
        .map(|t| t.trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase())
        .collect();

    match bin.as_str() {
        "cargo" => rest
            .first()
            .map(|s| matches!(s.as_str(), "test" | "check" | "clippy" | "build"))
            .unwrap_or(false),
        "python" | "python3" | "python3.12" | "python3.11" | "python3.13" => {
            rest.windows(2).any(|w| {
                w[0] == "-m"
                    && matches!(
                        w[1].as_str(),
                        "unittest"
                            | "pytest"
                            | "mypy"
                            | "ruff"
                            | "flake8"
                            | "pyright"
                            | "py_compile"
                            | "compileall"
                    )
            })
        }
        "pytest" | "mypy" | "ruff" | "flake8" | "pyright" | "vitest" | "jest" | "eslint"
        | "tsc" => true,
        "npm" | "pnpm" | "yarn" => {
            let sub = if rest.first().map(|s| s.as_str()) == Some("run") {
                rest.get(1)
            } else {
                rest.first()
            };
            sub.map(|s| matches!(s.as_str(), "test" | "lint" | "typecheck" | "check" | "build"))
                .unwrap_or(false)
        }
        "biome" => rest.first().map(|s| s.as_str()) == Some("check"),
        "playwright" => rest.first().map(|s| s.as_str()) == Some("test"),
        "go" => rest
            .first()
            .map(|s| matches!(s.as_str(), "test" | "vet" | "build"))
            .unwrap_or(false),
        "make" => rest
            .first()
            .map(|s| matches!(s.as_str(), "test" | "check" | "lint" | "build"))
            .unwrap_or(false),
        "mvn" | "gradle" => rest.first().map(|s| s.as_str()) == Some("test"),
        _ => false,
    }
}

pub fn is_verification_tool_call(tool_name: &str, args: &Value) -> Option<String> {
    let norm = normalize_tool_name(tool_name);
    if norm == "mcp_agy-fast_fast_run_checks" || norm == "fast_run_checks" {
        let mut parts = Vec::new();
        if let Some(cmds) = args.get("commands").and_then(|v| v.as_array()) {
            for item in cmds {
                if let Some(obj) = item.as_object() {
                    if let Some(label) = obj
                        .get("name")
                        .or_else(|| obj.get("command"))
                        .and_then(|v| v.as_str())
                    {
                        let trimmed = label.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                } else if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
        }
        let summary = if parts.is_empty() {
            "fast_run_checks".to_string()
        } else {
            parts.join(" ; ")
        };
        return Some(truncate_chars(&summary, 240));
    }

    if VERIFY_TOOL_NAMES.contains(&norm.as_str())
        && norm != "mcp_agy-fast_fast_run_checks"
        && norm != "fast_run_checks"
    {
        let cmd = ["CommandLine", "command", "cmd"]
            .iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
            .map(|s| s.trim())
            .unwrap_or("");
        if !cmd.is_empty() && final_clause_guarantees_verification(cmd) {
            return Some(truncate_chars(cmd, 240));
        }
    }
    None
}

fn system_message_step(text: String) -> InjectStep {
    InjectStep::SystemMessage(SystemMessageBody {
        system_message: text,
        metadata: None,
    })
}

fn make_turn_key(payload: &Value, last_user_input: &str) -> String {
    let step_tag = match payload.get("initialNumSteps").and_then(|v| v.as_i64()) {
        Some(n) => n.to_string(),
        None => "na".to_string(),
    };
    let head = truncate_chars(last_user_input, 512);
    format!("{}:{}:{}", step_tag, last_user_input.chars().count(), head)
}

fn build_session_restore_message(state: &crate::state::BoulderState) -> String {
    let mut parts = vec!["[agentworkflow] Active Boulder state restored".to_string()];
    if !state.goal.trim().is_empty() {
        parts.push(format!("goal={}", truncate_chars(state.goal.trim(), 120)));
    }
    if !state.mode.trim().is_empty() && state.mode != "idle" {
        parts.push(format!("mode={}", state.mode));
    }
    let pending = state.checklist.iter().filter(|i| !i.done).count();
    if pending > 0 {
        parts.push(format!("pending_items={}", pending));
    }
    let dirty = state
        .dirty_files
        .iter()
        .filter(|p| !p.trim().is_empty())
        .count();
    if dirty > 0 {
        parts.push(format!("dirty_files={}", dirty));
    }
    if state.paused {
        parts.push("paused=true".to_string());
    }
    parts.join(" | ")
}

fn build_pre_invocation_directive(c: &Classification) -> String {
    match c.intent.as_str() {
        "ultrawork" => {
            let swarm_hint = if c.should_swarm {
                format!(" (auto-swarm recommended: ~{} slices).", c.estimated_slices)
            } else {
                ".".to_string()
            };
            format!(
                "[agentworkflow:ultrawork] Autonomous completion active{} Verify edits before stopping.",
                swarm_hint
            )
        }
        "auto_swarm" => format!(
            "[agentworkflow:auto-swarm] Multi-slice task detected (~{} slices). Use native swarm via auto-swarm skill when available; verify edits before stopping.",
            c.estimated_slices
        ),
        _ => "[agentworkflow:boulder] Structured multi-step task detected. Track milestones and verify edits before stopping.".to_string(),
    }
}

pub(crate) fn extract_shell_command_str<'a>(tool_name: &str, args: &'a Value) -> Option<&'a str> {
    let norm = normalize_tool_name(tool_name);
    if !matches!(norm.as_str(), "run_command" | "bash" | "shell" | "exec_command") {
        return None;
    }
    ["CommandLine", "command", "cmd"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_cwd(payload: &Value) -> Option<&str> {
    payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

fn load_hook_config(payload: &Value, fallback_ws: &[String]) -> ProjectConfig {
    let ws = extract_workspace_paths(payload);
    let effective_ws = if ws.is_empty() {
        fallback_ws
    } else {
        ws.as_slice()
    };
    load_project_config(effective_ws, extract_cwd(payload))
}

fn extract_workspace_paths(payload: &Value) -> Vec<String> {
    payload
        .get("workspacePaths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

pub fn handle_session_start(payload: &Value, state_dir: Option<&Path>) -> Value {
    let cid = match payload.get("conversationId").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => return json!({}),
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(cid);
    let cfg = load_hook_config(payload, &state.workspace_paths);
    if cfg.disabled {
        return json!({});
    }
    MetricsStore::new(state_dir).record(MetricEvent::SessionStart);
    if status != LoadStatus::Ok {
        return json!({});
    }
    let has_dirty = state
        .dirty_files
        .iter()
        .any(|p| !p.trim().is_empty() && !cfg.is_path_ignored(p));
    let has_pending = state.checklist.iter().any(|i| !i.done);
    if !(state.active || has_dirty || has_pending) {
        return json!({});
    }
    let out = SessionStartOutput {
        inject_steps: Some(vec![system_message_step(build_session_restore_message(&state))]),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

pub fn handle_pre_invocation(payload: &Value, state_dir: Option<&Path>) -> Value {
    // Critical-path debounce: run only at turn start (integer invocationNum == 0).
    let inv_num = match payload.get("invocationNum") {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    if inv_num != Some(0) {
        return json!({});
    }

    let cid = match payload.get("conversationId").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => return json!({}),
    };
    let last_user_input = match payload.get("lastUserInput").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => return json!({}),
    };

    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let has_payload_loc = !payload_ws.is_empty() || payload_cwd.is_some();
    if has_payload_loc && load_project_config(&payload_ws, payload_cwd).disabled {
        return json!({});
    }

    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let turn_key = make_turn_key(payload, last_user_input);

    let store = BoulderStore::new(state_dir);
    let (classification, paused) = {
        let Some(_lock) = store.lock_for(cid) else {
            return json!({});
        };
        let (mut state, status) = store.load(cid);
        if status == LoadStatus::Corrupt {
            return json!({});
        }
        if !has_payload_loc
            && !state.workspace_paths.is_empty()
            && load_project_config(&state.workspace_paths, None).disabled
        {
            return json!({});
        }

        // Stop-hook continuation re-entry: preserve continuation_count and do not re-inject.
        if state.pending_continuation && state.last_user_input == last_user_input {
            state.pending_continuation = false;
            let _ = store.save(&mut state);
            return json!({});
        }

        if is_turn_debounced(artifact_dir, cid, &turn_key, state_dir) {
            return json!({});
        }

        let classification = classify_prompt(last_user_input);
        state.continuation_count = 0;
        state.pending_continuation = false;
        state.last_user_input = last_user_input.to_string();
        state.turn_intent = classification.intent.clone();
        state.turn_read_only = classification.read_only;

        if !payload_ws.is_empty() {
            state.workspace_paths = payload_ws;
        }

        let mut should_save =
            status == LoadStatus::Ok || classification.should_boulder || classification.read_only;
        if classification.should_boulder {
            state.active = true;
            state.mode = classification.intent.clone();
            if state.goal.trim().is_empty() {
                state.goal = truncate_chars(last_user_input.trim(), 200);
            }
            should_save = true;
        }

        if should_save {
            let _ = store.save(&mut state);
        }
        (classification, state.paused)
    };

    record_turn_debounce(artifact_dir, cid, &turn_key, state_dir);

    let metrics = MetricsStore::new(state_dir);
    if classification.read_only || classification.intent == "single" || paused {
        metrics.record(MetricEvent::PreInvocation);
        return json!({});
    }

    metrics.record_many(&[MetricEvent::PreInvocation, MetricEvent::PreInvocationInjected]);
    let out = PreInvocationOutput {
        inject_steps: Some(vec![system_message_step(build_pre_invocation_directive(
            &classification,
        ))]),
        termination_behavior: Some(String::new()),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

pub fn handle_post_tool_use(payload: &Value, state_dir: Option<&Path>) -> Value {
    let cid = match payload.get("conversationId").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => return json!({}),
    };
    let tool_call = match payload.get("toolCall").and_then(|v| v.as_object()) {
        Some(m) => m,
        None => return json!({}),
    };
    let tool_name = tool_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let empty_args = Value::Object(serde_json::Map::new());
    let args = tool_call.get("args").unwrap_or(&empty_args);

    let (has_error, error_str) = match payload.get("error") {
        None | Some(Value::Null) => (false, String::new()),
        Some(Value::String(s)) => (!s.is_empty(), s.clone()),
        Some(Value::Bool(b)) => (*b, if *b { "true".to_string() } else { String::new() }),
        Some(other) => (true, other.to_string()),
    };

    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let store = BoulderStore::new(state_dir);
    let cfg = if !payload_ws.is_empty() || payload_cwd.is_some() {
        load_project_config(&payload_ws, payload_cwd)
    } else {
        let (st, st_status) = store.load(cid);
        if st_status == LoadStatus::Ok && !st.workspace_paths.is_empty() {
            load_project_config(&st.workspace_paths, None)
        } else {
            ProjectConfig::default()
        }
    };
    if cfg.disabled {
        return json!({});
    }

    let metrics = MetricsStore::new(state_dir);
    if is_edit_tool(tool_name) {
        if !has_error {
            let paths: Vec<String> = extract_edited_paths(args)
                .into_iter()
                .filter(|p| !cfg.is_path_ignored(p))
                .collect();
            if !paths.is_empty() {
                let ws_opt = if payload_ws.is_empty() {
                    None
                } else {
                    Some(payload_ws.as_slice())
                };
                let (_, edit_status) = store.record_edit(cid, &paths, ws_opt);
                if edit_status == LoadStatus::Ok {
                    metrics.record(MetricEvent::PostToolEdit);
                }
            }
        }
        return json!({});
    }

    let mut metric_events = Vec::new();
    let verify_cmd = is_verification_tool_call(tool_name, args).or_else(|| {
        extract_shell_command_str(tool_name, args)
            .filter(|cmd| cfg.matches_extra_verify_command(cmd))
            .map(|cmd| truncate_chars(cmd, 240))
    });
    if let Some(cmd_summary) = verify_cmd {
        let (_, ver_status) = store.record_verification(
            cid,
            &cmd_summary,
            !has_error,
            if has_error { &error_str } else { "" },
        );
        if ver_status == LoadStatus::Ok {
            metric_events.push(if has_error {
                MetricEvent::PostToolVerificationFail
            } else {
                MetricEvent::PostToolVerificationOk
            });
        }
    }

    let tool_response = payload
        .get("toolResult")
        .or_else(|| payload.get("tool_response"))
        .or_else(|| payload.get("result"))
        .or_else(|| payload.get("response"));
    if let Some(pr_event) = detect_pr_or_review_tool_call(tool_name, args, tool_response, has_error) {
        if let Some(_lock) = store.lock_for(cid) {
            let (mut state, status) = store.load(cid);
            if status != LoadStatus::Corrupt {
                apply_pr_event(&mut state.pr, &pr_event);
                if !payload_ws.is_empty() {
                    state.workspace_paths = payload_ws;
                }
                let _ = store.save(&mut state);
            }
        }
    }

    if !metric_events.is_empty() {
        metrics.record_many(&metric_events);
    }
    json!({})
}

pub fn handle_stop(payload: &Value, state_dir: Option<&Path>) -> Value {
    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let has_payload_loc = !payload_ws.is_empty() || payload_cwd.is_some();
    if has_payload_loc && load_project_config(&payload_ws, payload_cwd).disabled {
        return json!({});
    }

    let metrics = MetricsStore::new(state_dir);

    // Guard 1: never trap non-NO_TOOL_CALL terminations or errors.
    if payload.get("terminationReason").and_then(|v| v.as_str()) != Some("NO_TOOL_CALL") {
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
        return json!({});
    }
    match payload.get("error") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(_) => {
            metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
            return json!({});
        }
    }

    let cid = match payload.get("conversationId").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => {
            metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
            return json!({});
        }
    };

    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(cid) else {
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
        return json!({});
    };
    let (mut state, status) = store.load(cid);
    // Guard 2: fail-open on corrupt state.
    if status == LoadStatus::Corrupt {
        drop(_lock);
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
        return json!({});
    }

    let cfg = load_hook_config(payload, &state.workspace_paths);
    if cfg.disabled {
        return json!({});
    }

    // Guard 3: respect pause toggle.
    if state.paused {
        drop(_lock);
        metrics.record(MetricEvent::StopTotal);
        return json!({});
    }

    let dirty_files: Vec<&str> = state
        .dirty_files
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !cfg.is_path_ignored(s))
        .collect();
    // Guard 4: read-only turn with no dirty files and no active Boulder exits immediately,
    // even when fullyIdle=false.
    if state.turn_read_only && dirty_files.is_empty() && !state.active {
        drop(_lock);
        metrics.record(MetricEvent::StopTotal);
        return json!({});
    }

    // Guard 5: loop-breaker (project override + persisted + stateless executionNum fallback).
    let max_c = cfg.max_continuations.filter(|&n| n >= 1).unwrap_or_else(|| {
        if state.max_continuations >= 1 {
            state.max_continuations
        } else {
            DEFAULT_MAX_CONTINUATIONS
        }
    });
    let cont_active = payload.get("continuationActive").and_then(|v| v.as_bool()) == Some(true);
    let exec_num = payload
        .get("executionNum")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(0);
    let stateless_count = if cont_active { exec_num } else { 0 };
    let effective = state.continuation_count.max(stateless_count);
    if effective >= max_c {
        drop(_lock);
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopLoopBreakerHit]);
        return json!({});
    }

    // Guard 6: clean idle allowed to stop immediately.
    let background_running = payload.get("fullyIdle").and_then(|v| v.as_bool()) == Some(false);
    let pending_items: Vec<&crate::state::ChecklistItem> =
        state.checklist.iter().filter(|i| !i.done).collect();

    let mut reasons = Vec::new();
    if background_running {
        reasons.push("background task is still running (fullyIdle=false)".to_string());
    }
    if !dirty_files.is_empty() {
        let mut preview = dirty_files
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<&str>>()
            .join(", ");
        if dirty_files.len() > 3 {
            preview.push_str(&format!(" (+{} more)", dirty_files.len() - 3));
        }
        if state.last_verification_ok == Some(false) {
            reasons.push(format!(
                "last verification failed; dirty files unverified: {}",
                preview
            ));
        } else {
            reasons.push(format!("unverified edited files: {}", preview));
        }
    }
    if state.active && !pending_items.is_empty() {
        let next_title = if !pending_items[0].title.trim().is_empty() {
            pending_items[0].title.trim()
        } else if !pending_items[0].id.trim().is_empty() {
            pending_items[0].id.trim()
        } else {
            "item"
        };
        reasons.push(format!(
            "{} unchecked Boulder checklist item(s) remain (next: {})",
            pending_items.len(),
            truncate_chars(next_title, 80)
        ));
    }
    if cfg.require_peer_review || cfg.require_pr_merged {
        let pr_cfg = PrGateConfig {
            require_peer_review: cfg.require_peer_review,
            require_pr_merged: cfg.require_pr_merged,
        };
        reasons.extend(evaluate_pr_gate(&state.pr, &pr_cfg));
    }

    if reasons.is_empty() {
        drop(_lock);
        metrics.record(MetricEvent::StopTotal);
        return json!({});
    }

    let next_count = effective + 1;
    state.continuation_count = next_count;
    state.pending_continuation = true;
    // Fail-open if persistence fails so we never enter an unbounded continuation loop.
    if store.save(&mut state).is_err() {
        drop(_lock);
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
        return json!({});
    }
    drop(_lock);
    metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopContinued]);

    let out = StopOutput {
        decision: Some("continue".to_string()),
        reason: Some(format!(
            "[agentworkflow {}/{}] {}. Complete and verify before stopping.",
            next_count,
            max_c,
            reasons.join("; ")
        )),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

pub fn dispatch_hook(event: &str, payload: &Value, state_dir: Option<&Path>) -> Value {
    if !payload.is_object() {
        return json!({});
    }
    match event.trim().to_ascii_lowercase().as_str() {
        "sessionstart" => handle_session_start(payload, state_dir),
        "preinvocation" => handle_pre_invocation(payload, state_dir),
        "posttooluse" => handle_post_tool_use(payload, state_dir),
        "stop" => handle_stop(payload, state_dir),
        _ => json!({}),
    }
}

/// Fail-open hook entry point reading JSON from `reader` and writing strict JSON to `writer`.
pub fn run_hook_from_reader<R: Read, W: Write>(
    event: &str,
    mut reader: R,
    mut writer: W,
    state_dir: Option<&Path>,
) -> i32 {
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let mut raw = String::new();
        if reader.read_to_string(&mut raw).is_err() || raw.trim().is_empty() {
            return json!({});
        }
        let payload = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            _ => return json!({}),
        };
        dispatch_hook(event, &payload, state_dir)
    }))
    .unwrap_or_else(|_| json!({}));

    let line = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string());
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.write_all(b"\n");
    let _ = writer.flush();
    0
}

pub fn run_hook_from_stdio(event: &str, state_dir: Option<&Path>) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_hook_from_reader(event, stdin.lock(), stdout.lock(), state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = env::temp_dir().join(format!(
                "agentwf-hooks-{}-{}-{}-{}",
                label,
                std::process::id(),
                n,
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn strict_protojson_validator_catches_invalid_outputs() {
        assert!(!validate_hook_output("PreInvocation", &json!({"additionalContext": "oops"})).is_empty());
        assert!(!validate_hook_output("SessionStart", &json!({"injectSteps": [{"systemMessage": "plain"}]})).is_empty());
        assert!(!validate_hook_output("PreInvocation", &json!({"terminationBehavior": "bogus"})).is_empty());
        assert!(!validate_hook_output("Stop", &json!({"reason": "missing decision"})).is_empty());

        assert!(validate_hook_output(
            "PreInvocation",
            &json!({
                "injectSteps": [{"systemMessage": {"systemMessage": "ok"}}],
                "terminationBehavior": ""
            })
        )
        .is_empty());
        assert!(validate_hook_output("Stop", &json!({"decision": "continue", "reason": "r"})).is_empty());
        assert!(validate_hook_output("Stop", &json!({})).is_empty());
    }

    #[test]
    fn session_start_restore_empty_and_corrupt() {
        let td = TestDir::new("session");
        let store = BoulderStore::new(Some(&td.0));

        let empty = handle_session_start(&json!({"conversationId": "c-empty"}), Some(&td.0));
        assert_eq!(empty, json!({}));
        assert!(validate_hook_output("SessionStart", &empty).is_empty());

        store
            .init_boulder("c-act", "Finish MVP", &["a".to_string(), "b".to_string()], "boulder", 3, &[])
            .unwrap();
        let restored = handle_session_start(&json!({"conversationId": "c-act"}), Some(&td.0));
        assert!(validate_hook_output("SessionStart", &restored).is_empty());
        let msg = restored["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(msg.contains("Finish MVP"));
        assert!(msg.contains("pending_items=2"));

        fs::write(store.path_for("c-bad"), "{bad").unwrap();
        assert_eq!(
            handle_session_start(&json!({"conversationId": "c-bad"}), Some(&td.0)),
            json!({})
        );
    }

    #[test]
    fn pre_invocation_debounce_and_continuation_reentry() {
        let td = TestDir::new("pre");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("artifacts");
        let store = BoulderStore::new(Some(&state_dir));

        let base = json!({
            "conversationId": "c-pre",
            "artifactDirectoryPath": art_dir.to_str().unwrap(),
            "initialNumSteps": 4,
            "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
        });

        // invocationNum != 0 or bool ignored immediately.
        let mut p1 = base.clone();
        p1["invocationNum"] = json!(1);
        assert_eq!(handle_pre_invocation(&p1, Some(&state_dir)), json!({}));
        let mut pb = base.clone();
        pb["invocationNum"] = json!(true);
        assert_eq!(handle_pre_invocation(&pb, Some(&state_dir)), json!({}));

        // First invocationNum == 0 injects auto-swarm directive.
        let mut p0 = base.clone();
        p0["invocationNum"] = json!(0);
        let out = handle_pre_invocation(&p0, Some(&state_dir));
        assert!(validate_hook_output("PreInvocation", &out).is_empty());
        assert!(out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("auto-swarm"));
        assert!(art_dir.join("scratch").join(".hook_state.json").is_file());

        // Same turn key debounced.
        assert_eq!(handle_pre_invocation(&p0, Some(&state_dir)), json!({}));

        // Pure question silent.
        let q = handle_pre_invocation(
            &json!({
                "conversationId": "c-q",
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 1,
                "invocationNum": 0,
                "lastUserInput": "이거 왜 안됨?"
            }),
            Some(&state_dir),
        );
        assert_eq!(q, json!({}));

        // Stop continuation re-entry MUST preserve continuation_count.
        let (mut st, _) = store.load("c-pre");
        st.continuation_count = 2;
        st.pending_continuation = true;
        store.save(&mut st).unwrap();

        let mut reentry = p0.clone();
        reentry["initialNumSteps"] = json!(12);
        assert_eq!(handle_pre_invocation(&reentry, Some(&state_dir)), json!({}));
        let (st_after, _) = store.load("c-pre");
        assert_eq!(st_after.continuation_count, 2);
        assert!(!st_after.pending_continuation);

        // New user prompt resets continuation_count.
        handle_pre_invocation(
            &json!({
                "conversationId": "c-pre",
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 20,
                "invocationNum": 0,
                "lastUserInput": "Fix another bug in src/c.rs and src/d.rs"
            }),
            Some(&state_dir),
        );
        let (st_new, _) = store.load("c-pre");
        assert_eq!(st_new.continuation_count, 0);
    }

    #[test]
    fn edit_to_unverified_block_to_pass_allows_stop() {
        let td = TestDir::new("flow");
        let cid = "c-flow";

        let e1 = handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "/repo/src/a.rs"}}
            }),
            Some(&td.0),
        );
        assert_eq!(e1, json!({}));
        assert!(validate_hook_output("PostToolUse", &e1).is_empty());

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {
                    "name": "mcp_agy-fast_fast_apply_edits",
                    "args": {"edits": [{"path": "/repo/src/b.rs"}]}
                }
            }),
            Some(&td.0),
        );

        let stop1 = handle_stop(
            &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&td.0),
        );
        assert!(validate_hook_output("Stop", &stop1).is_empty());
        assert_eq!(stop1["decision"], "continue");
        assert!(stop1["reason"].as_str().unwrap().contains("1/3"));

        // Echoing "cargo test" must NOT clear dirty_files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "echo \"cargo test\""}}
            }),
            Some(&td.0),
        );
        assert!(BoulderStore::new(Some(&td.0)).load(cid).0.dirty_files.len() == 2);

        // Failed cargo test keeps dirty_files set.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "RUST_BACKTRACE=1 cargo test --release"}},
                "error": "exit status 1"
            }),
            Some(&td.0),
        );
        let stop2 = handle_stop(
            &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&td.0),
        );
        assert_eq!(stop2["decision"], "continue");
        assert!(stop2["reason"].as_str().unwrap().contains("failed"));
        assert!(stop2["reason"].as_str().unwrap().contains("2/3"));

        // Passing fast_run_checks clears dirty_files and allows Stop.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {
                    "name": "mcp_agy-fast_fast_run_checks",
                    "args": {"commands": [{"name": "unit", "command": "cargo test"}]}
                }
            }),
            Some(&td.0),
        );
        let stop3 = handle_stop(
            &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&td.0),
        );
        assert_eq!(stop3, json!({}));
    }

    #[test]
    fn read_only_turn_allows_stop_even_when_fully_idle_false() {
        let td = TestDir::new("ro-stop");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("artifacts");

        let pre = handle_pre_invocation(
            &json!({
                "conversationId": "c-ro",
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "이거 왜 안됨?"
            }),
            Some(&state_dir),
        );
        assert_eq!(pre, json!({}));

        // SessionStart must still stay silent for a non-active read-only state.
        assert_eq!(
            handle_session_start(&json!({"conversationId": "c-ro"}), Some(&state_dir)),
            json!({})
        );

        let stop = handle_stop(
            {
                &json!({
                    "conversationId": "c-ro",
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": false
                })
            },
            Some(&state_dir),
        );
        assert_eq!(stop, json!({}));
    }

    #[test]
    fn shell_verification_rejects_masked_or_unexecuted_commands() {
        let td = TestDir::new("shell-verify");
        let store = BoulderStore::new(Some(&td.0));
        let cid = "c-verify";
        store.record_edit(cid, &["src/lib.rs".to_string()], None);

        for bypass in [
            "true || cargo test",
            "cargo test || true",
            "cargo test; echo done",
            "cargo test | cat",
            "cargo test &",
            "! cargo test",
            "echo \"cargo test\"",
            "true # ; cargo test",
            "cargo test && # comment",
        ] {
            handle_post_tool_use(
                &json!({
                    "conversationId": cid,
                    "toolCall": {"name": "run_command", "args": {"CommandLine": bypass}}
                }),
                Some(&td.0),
            );
            assert_eq!(
                store.load(cid).0.dirty_files,
                vec!["src/lib.rs"],
                "command must not clear dirty_files: {}",
                bypass
            );
        }

        // Comment line followed by real verification command clears dirty_files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {
                    "name": "bash",
                    "args": {"command": "true # comment\ncargo test 2>&1"}
                }
            }),
            Some(&td.0),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());
        store.record_edit(cid, &["src/lib.rs".to_string()], None);

        // Valid chained command with redirection clears dirty_files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {
                    "name": "bash",
                    "args": {"command": "echo start; cd repo && cargo test 2>&1"}
                }
            }),
            Some(&td.0),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());
    }

    #[test]
    fn stop_fully_idle_false_loop_breakers_and_guards() {
        let td = TestDir::new("guards");
        let cid = "c-bg";

        for expected in [1, 2, 3] {
            let out = handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
                Some(&td.0),
            );
            assert_eq!(out["decision"], "continue");
            assert!(out["reason"].as_str().unwrap().contains(&format!("{}/3", expected)));
        }
        assert_eq!(
            handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
                Some(&td.0),
            ),
            json!({})
        );

        // Stateless executionNum fallback.
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": "c-stateless",
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": false,
                    "continuationActive": true,
                    "executionNum": 3
                }),
                Some(&td.0),
            ),
            json!({})
        );

        let store = BoulderStore::new(Some(&td.0));
        store.record_edit("c-guard", &["src/a.rs".to_string()], None);
        for reason in [
            "USER_CANCELED",
            "ERROR",
            "MAX_INVOCATIONS",
            "MAX_FORCED_INVOCATIONS",
            "MAX_TOKEN_BUDGET_EXCEEDED",
            "TERMINAL_STEP_TYPE",
            "TERMINAL_CUSTOM_HOOK",
            "INJECTED_RESPONSE",
            "",
        ] {
            assert_eq!(
                handle_stop(
                    &json!({"conversationId": "c-guard", "terminationReason": reason, "fullyIdle": false}),
                    Some(&td.0),
                ),
                json!({}),
                "reason: {}",
                reason
            );
        }

        assert_eq!(
            handle_stop(
                &json!({"conversationId": "c-guard", "terminationReason": "NO_TOOL_CALL", "error": "boom"}),
                Some(&td.0),
            ),
            json!({})
        );

        store.set_paused("c-guard", true);
        assert_eq!(
            handle_stop(
                &json!({"conversationId": "c-guard", "terminationReason": "NO_TOOL_CALL"}),
                Some(&td.0),
            ),
            json!({})
        );

        fs::write(store.path_for("c-corrupt"), "not json").unwrap();
        assert_eq!(
            handle_stop(
                &json!({"conversationId": "c-corrupt", "terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
                Some(&td.0),
            ),
            json!({})
        );
    }

    #[test]
    fn reader_malformed_json_fails_open() {
        let td = TestDir::new("reader");
        let mut out = Vec::new();
        let code = run_hook_from_reader("Stop", b"{bad".as_slice(), &mut out, Some(&td.0));
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), json!({}));
        assert_eq!(dispatch_hook("UnknownEvent", &json!({}), Some(&td.0)), json!({}));
        assert_eq!(dispatch_hook("Stop", &json!([1, 2]), Some(&td.0)), json!({}));
    }

    #[test]
    fn in_process_latency_under_15ms() {
        let td = TestDir::new("lat");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("artifacts");
        let store = BoulderStore::new(Some(&state_dir));
        store
            .init_boulder("c-lat", "Perf check", &["one".to_string()], "boulder", 3, &[])
            .unwrap();
        store.record_edit("c-lat", &["src/a.rs".to_string()], None);

        let cases = [
            ("SessionStart", json!({"conversationId": "c-lat"})),
            (
                "PreInvocation",
                json!({"conversationId": "c-lat", "invocationNum": 1, "lastUserInput": "fix"}),
            ),
            (
                "PreInvocation",
                json!({
                    "conversationId": "c-lat-new",
                    "artifactDirectoryPath": art_dir.to_str().unwrap(),
                    "invocationNum": 0,
                    "initialNumSteps": 1,
                    "lastUserInput": "1. src/a.rs\n2. src/b.rs\n구현해줘"
                }),
            ),
            (
                "PostToolUse",
                json!({"conversationId": "c-lat", "toolCall": {"name": "edit_file", "args": {"Path": "src/b.rs"}}}),
            ),
            (
                "Stop",
                json!({"conversationId": "c-lat", "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            ),
        ];

        for (event, payload) in cases {
            let mut times_ms = Vec::with_capacity(25);
            for i in 0..25 {
                let mut sample = payload.clone();
                if event == "PreInvocation" && sample.get("invocationNum") == Some(&json!(0)) {
                    sample["initialNumSteps"] = json!(i + 1);
                }
                let t0 = Instant::now();
                dispatch_hook(event, &sample, Some(&state_dir));
                times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean_ms: f64 = times_ms.iter().sum::<f64>() / (times_ms.len() as f64);
            let p95_ms = times_ms[23];
            assert!(mean_ms < 15.0, "{} mean {:.3}ms >= 15ms", event, mean_ms);
            assert!(p95_ms < 15.0, "{} p95 {:.3}ms >= 15ms", event, p95_ms);
        }
    }
}
