//! Codex CLI lifecycle hook adapter (strict snake_case input & camelCase/flat output).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use crate::classifier::{
    classify_effective_prompt, detect_harness_notification, extract_effective_user_prompt,
    Classification, HarnessNotification,
};
use crate::config::{load_project_config, ProjectConfig};
use crate::dup::maybe_update_work_cache_from_tool_call_with_repo;
use crate::github::{
    apply_issue_event, detect_issue_tool_events_with_repo, detect_repo_from_git_config,
    discover_github_templates, maybe_update_milestone_cache_from_tool_call_with_repo,
    IssueToolEvent,
};
use crate::hooks::{
    build_duplicate_directive_hint, build_milestone_directive_hint, classify_shell_response,
    collect_extra_stop_reasons, detect_tool_result_error, effective_workspace_list,
    extract_edited_paths, extract_shell_command_str, extract_update_steps,
    format_dirty_files_reason, format_failed_verification_reason, format_session_summary,
    is_edit_tool, is_ephemeral_or_external_edit_path, is_verification_tool_call,
    maybe_mirror_milestone_to_pr, ShellOutcome,
};
use crate::metrics::{MetricEvent, MetricsStore};
use crate::pr::{
    apply_pr_event, detect_pr_or_review_tool_events, evaluate_pr_gate, PrGateConfig, PrToolEvent,
};
use crate::state::{
    fingerprint_turn_input, is_turn_debounced, normalize_turn_input, record_turn_debounce,
    truncate_chars, BoulderStore, LoadStatus, DEFAULT_MAX_CONTINUATIONS,
};
use crate::swarm::{
    apply_swarm_event_with_workspaces, clear_stop_blocker_progress, detect_swarm_tool_call,
    record_stop_blocker_progress, SwarmToolEvent,
};

pub const CODEX_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PostToolUse",
    "Stop",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CodexHookSpecificOutput {
    pub hook_event_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CodexContextOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<CodexHookSpecificOutput>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CodexPostToolUseOutput {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CodexStopOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn canonical_codex_event(event: &str) -> Option<&'static str> {
    match event.trim().to_ascii_lowercase().as_str() {
        "sessionstart" => Some("SessionStart"),
        "userpromptsubmit" => Some("UserPromptSubmit"),
        "posttooluse" => Some("PostToolUse"),
        "stop" => Some("Stop"),
        _ => None,
    }
}

/// Return true if `event` is a supported Codex CLI lifecycle hook event.
pub fn is_valid_codex_event(event: &str) -> bool {
    canonical_codex_event(event).is_some()
}

/// Strictly validate hook output JSON against Codex CLI hook output schemas.
pub fn validate_codex_hook_output(event: &str, value: &Value) -> Vec<String> {
    if !value.is_object() {
        return vec!["output must be a JSON object".to_string()];
    }
    let Some(canonical) = canonical_codex_event(event) else {
        return vec![format!("unknown codex event: {}", event)];
    };
    let is_empty = value.as_object().map(|m| m.is_empty()).unwrap_or(true);
    match canonical {
        "SessionStart" | "UserPromptSubmit" => {
            match serde_json::from_value::<CodexContextOutput>(value.clone()) {
                Ok(out) => {
                    if is_empty {
                        return Vec::new();
                    }
                    let mut errs = Vec::new();
                    match out.hook_specific_output {
                        None => errs.push(format!(
                            "{} non-empty output requires hookSpecificOutput",
                            canonical
                        )),
                        Some(specific) => {
                            if specific.hook_event_name != canonical {
                                errs.push(format!(
                                    "{} hookEventName mismatch: expected {:?}, got {:?}",
                                    canonical, canonical, specific.hook_event_name
                                ));
                            }
                            if specific
                                .additional_context
                                .as_deref()
                                .map(|s| s.trim().is_empty())
                                .unwrap_or(true)
                            {
                                errs.push(format!(
                                    "{} hookSpecificOutput requires non-empty additionalContext",
                                    canonical
                                ));
                            }
                        }
                    }
                    errs
                }
                Err(e) => vec![format!("Codex {} schema error: {}", canonical, e)],
            }
        }
        "PostToolUse" => match serde_json::from_value::<CodexPostToolUseOutput>(value.clone()) {
            Ok(_) => Vec::new(),
            Err(e) => vec![format!("Codex PostToolUse schema error: {}", e)],
        },
        "Stop" => match serde_json::from_value::<CodexStopOutput>(value.clone()) {
            Ok(out) => {
                if is_empty {
                    return Vec::new();
                }
                let mut errs = Vec::new();
                if out.decision.as_deref() != Some("block") {
                    errs.push(format!(
                        "Codex Stop non-empty output requires decision=\"block\", got {:?}",
                        out.decision
                    ));
                }
                if out
                    .reason
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    errs.push("Codex Stop blocking output requires non-empty reason".to_string());
                }
                errs
            }
            Err(e) => vec![format!("Codex Stop schema error: {}", e)],
        },
        _ => vec![format!("unknown codex event: {}", event)],
    }
}

fn non_empty_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

fn extract_session_id(payload: &Value) -> Option<&str> {
    non_empty_str(payload, "session_id")
}

fn extract_cwd(payload: &Value) -> Option<&str> {
    non_empty_str(payload, "cwd")
}

fn extract_codex_tool_response(payload: &Value) -> Option<&Value> {
    payload
        .get("toolResult")
        .or_else(|| payload.get("tool_response"))
        .or_else(|| payload.get("result"))
        .or_else(|| payload.get("response"))
}

fn detect_codex_tool_error(payload: &Value, is_shell: bool) -> (bool, String) {
    detect_tool_result_error(payload, extract_codex_tool_response(payload), is_shell)
}

fn is_codex_edit_tool(tool_name: &str) -> bool {
    if is_edit_tool(tool_name) {
        return true;
    }
    let norm = tool_name.trim().to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "edit" | "write" | "multiedit" | "file_change" | "patch_file"
    )
}

fn extract_apply_patch_paths(text: &str) -> Vec<String> {
    const PREFIXES: &[&str] = &[
        "*** Update File:",
        "*** Add File:",
        "*** Delete File:",
        "*** Move to:",
    ];
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        for prefix in PREFIXES {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let candidate = rest.trim();
                if !candidate.is_empty() && seen.insert(candidate.to_string()) {
                    paths.push(candidate.to_string());
                }
                break;
            }
        }
    }
    paths
}

fn extract_codex_edited_paths(tool_name: &str, tool_input: Option<&Value>) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |p: String| {
        let t = p.trim();
        if !t.is_empty() && seen.insert(t.to_string()) {
            paths.push(t.to_string());
        }
    };

    let Some(input) = tool_input else {
        return paths;
    };
    let norm_tool = tool_name.trim().to_ascii_lowercase();
    let is_patch_tool = norm_tool == "apply_patch" || norm_tool == "patch_file";

    match input {
        Value::Object(map) => {
            for p in extract_edited_paths(input) {
                push_unique(p);
            }
            if let Some(fp) = map.get("filePath").and_then(|v| v.as_str()) {
                push_unique(fp.to_string());
            }
            if is_patch_tool {
                for key in ["patch", "input", "content", "raw", "command"] {
                    if let Some(text) = map.get(key).and_then(|v| v.as_str()) {
                        for p in extract_apply_patch_paths(text) {
                            push_unique(p);
                        }
                    }
                }
            }
        }
        Value::String(raw) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                if parsed.is_object() {
                    for p in extract_codex_edited_paths(tool_name, Some(&parsed)) {
                        push_unique(p);
                    }
                }
            }
            if is_patch_tool || raw.contains("*** Begin Patch") {
                for p in extract_apply_patch_paths(raw) {
                    push_unique(p);
                }
            }
        }
        _ => {}
    }
    paths
}

fn shell_quote_if_needed(tok: &str) -> String {
    if !tok.is_empty()
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'=' | b'@'))
    {
        tok.to_string()
    } else {
        format!("'{}'", tok.replace('\'', "'\\''"))
    }
}

fn command_from_array(arr: &[Value]) -> Option<String> {
    let strs: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
    if strs.is_empty() || strs.len() != arr.len() {
        return None;
    }
    if strs.len() >= 3 {
        let bin = strs[0].rsplit('/').next().unwrap_or(strs[0]).to_ascii_lowercase();
        if matches!(bin.as_str(), "sh" | "bash" | "zsh") && matches!(strs[1], "-c" | "-lc") {
            return Some(strs[2].to_string());
        }
    }
    Some(
        strs.iter()
            .map(|s| shell_quote_if_needed(s))
            .collect::<Vec<String>>()
            .join(" "),
    )
}

fn extract_shell_command_args(tool_input: Option<&Value>) -> Option<Value> {
    let input = tool_input?;
    match input {
        Value::String(s) => {
            if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                return extract_shell_command_args(Some(&parsed));
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(json!({ "command": trimmed }))
            }
        }
        Value::Object(map) => {
            for key in ["command", "cmd", "CommandLine"] {
                match map.get(key) {
                    Some(Value::String(s)) if !s.trim().is_empty() => {
                        return Some(json!({ "command": s.trim() }));
                    }
                    Some(Value::Array(arr)) => {
                        if let Some(cmd) = command_from_array(arr) {
                            return Some(json!({ "command": cmd }));
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn detect_codex_verification(tool_name: &str, tool_input: Option<&Value>) -> Option<String> {
    let empty = Value::Object(serde_json::Map::new());
    let input = tool_input.unwrap_or(&empty);
    if let Some(summary) = is_verification_tool_call(tool_name, input) {
        return Some(summary);
    }
    let norm = tool_name.trim().to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "bash" | "shell" | "shell_command" | "exec_command" | "local_shell_call" | "run_command"
    ) {
        if let Some(normalized_args) = extract_shell_command_args(tool_input) {
            return is_verification_tool_call("shell", &normalized_args);
        }
    }
    None
}

fn build_prompt_directive(c: &Classification, plan: &crate::routing::ResolvedRouting) -> String {
    crate::routing::format_codex_directive(c, plan)
}

fn make_codex_turn_key(payload: &Value, prompt: &str) -> String {
    let turn_tag = non_empty_str(payload, "turn_id").unwrap_or("na");
    format!("codex:{}:{}", turn_tag, fingerprint_turn_input(prompt))
}

fn context_output(event: &'static str, context: String) -> Value {
    let out = CodexContextOutput {
        hook_specific_output: Some(CodexHookSpecificOutput {
            hook_event_name: event.to_string(),
            additional_context: Some(context),
        }),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

fn load_codex_config(payload: &Value, fallback_ws: &[String]) -> ProjectConfig {
    if let Some(cwd) = extract_cwd(payload) {
        load_project_config(&[], Some(cwd))
    } else if !fallback_ws.is_empty() {
        load_project_config(fallback_ws, None)
    } else {
        load_project_config(&[], None)
    }
}

fn extract_exec_session_id(tool_input: Option<&Value>) -> Option<String> {
    let input = tool_input?;
    match input {
        Value::Object(map) => {
            for key in ["session_id", "process_id"] {
                if let Some(val) = map.get(key) {
                    match val {
                        Value::Number(n) => {
                            if let Some(u) = n.as_u64() {
                                return Some(u.to_string());
                            }
                            if let Some(i) = n.as_i64() {
                                return Some(i.to_string());
                            }
                        }
                        Value::String(s) => {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
            None
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                    return extract_exec_session_id(Some(&parsed));
                }
            }
            None
        }
        _ => None,
    }
}

fn is_codex_shell_tool(tool_name: &str) -> bool {
    let norm = tool_name.trim().to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "bash" | "shell" | "shell_command" | "exec_command" | "local_shell_call" | "run_command"
    )
}

fn detect_codex_extra_verification(
    tool_name: &str,
    tool_input: Option<&Value>,
    cfg: &ProjectConfig,
) -> Option<String> {
    if cfg.extra_verify_commands.is_empty() || !is_codex_shell_tool(tool_name) {
        return None;
    }
    let normalized = extract_shell_command_args(tool_input)?;
    let cmd = extract_shell_command_str("shell", &normalized)?;
    if cfg.matches_extra_verify_command(cmd) {
        Some(truncate_chars(cmd, 240))
    } else {
        None
    }
}

fn detect_codex_pr_events(
    tool_name: &str,
    tool_input: Option<&Value>,
    tool_response: Option<&Value>,
    has_error: bool,
) -> Vec<PrToolEvent> {
    if has_error {
        return Vec::new();
    }
    if is_codex_shell_tool(tool_name) {
        let Some(normalized) = extract_shell_command_args(tool_input) else {
            return Vec::new();
        };
        return detect_pr_or_review_tool_events("shell", &normalized, tool_response, false);
    }
    let empty = Value::Object(serde_json::Map::new());
    match tool_input {
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
            Ok(parsed) => detect_pr_or_review_tool_events(tool_name, &parsed, tool_response, false),
            Err(_) => Vec::new(),
        },
        Some(val) => detect_pr_or_review_tool_events(tool_name, val, tool_response, false),
        None => detect_pr_or_review_tool_events(tool_name, &empty, tool_response, false),
    }
}

fn detect_codex_issue_events(
    tool_name: &str,
    tool_input: Option<&Value>,
    tool_response: Option<&Value>,
    has_error: bool,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    if has_error {
        return Vec::new();
    }
    if is_codex_shell_tool(tool_name) {
        let Some(normalized) = extract_shell_command_args(tool_input) else {
            return Vec::new();
        };
        return detect_issue_tool_events_with_repo(
            "shell",
            Some(&normalized),
            tool_response,
            false,
            default_repo,
        );
    }
    match tool_input {
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
            Ok(parsed) => detect_issue_tool_events_with_repo(
                tool_name,
                Some(&parsed),
                tool_response,
                false,
                default_repo,
            ),
            Err(_) => Vec::new(),
        },
        other => {
            detect_issue_tool_events_with_repo(tool_name, other, tool_response, false, default_repo)
        }
    }
}

fn maybe_update_codex_milestone_cache(
    tool_name: &str,
    tool_input: Option<&Value>,
    tool_response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
    default_repo: Option<&str>,
) -> bool {
    if has_error {
        return false;
    }
    if is_codex_shell_tool(tool_name) {
        let Some(normalized) = extract_shell_command_args(tool_input) else {
            return false;
        };
        return maybe_update_milestone_cache_from_tool_call_with_repo(
            "shell",
            Some(&normalized),
            tool_response,
            false,
            state_dir,
            default_repo,
        );
    }
    maybe_update_milestone_cache_from_tool_call_with_repo(
        tool_name,
        tool_input,
        tool_response,
        false,
        state_dir,
        default_repo,
    )
}

fn maybe_update_codex_work_cache(
    tool_name: &str,
    tool_input: Option<&Value>,
    tool_response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
    default_repo: Option<&str>,
) -> bool {
    if has_error {
        return false;
    }
    if is_codex_shell_tool(tool_name) {
        let Some(normalized) = extract_shell_command_args(tool_input) else {
            return false;
        };
        return maybe_update_work_cache_from_tool_call_with_repo(
            "shell",
            Some(&normalized),
            tool_response,
            false,
            state_dir,
            default_repo,
        );
    }
    maybe_update_work_cache_from_tool_call_with_repo(
        tool_name,
        tool_input,
        tool_response,
        false,
        state_dir,
        default_repo,
    )
}

fn detect_codex_swarm_event(
    tool_name: &str,
    tool_input: Option<&Value>,
    tool_response: Option<&Value>,
    has_error: bool,
) -> Option<crate::swarm::SwarmToolEvent> {
    if has_error {
        return None;
    }
    if is_codex_shell_tool(tool_name) {
        let normalized = extract_shell_command_args(tool_input)?;
        return detect_swarm_tool_call("shell", Some(&normalized), tool_response, false);
    }
    match tool_input {
        Some(Value::String(raw)) => {
            let parsed = serde_json::from_str::<Value>(raw).ok()?;
            detect_swarm_tool_call(tool_name, Some(&parsed), tool_response, false)
        }
        other => detect_swarm_tool_call(tool_name, other, tool_response, false),
    }
}

fn read_only_codex_harness_classification(signal: &str) -> Classification {
    Classification {
        intent: "read_only".to_string(),
        category: "research".to_string(),
        read_only: true,
        should_swarm: false,
        should_boulder: false,
        ultrawork: false,
        estimated_slices: 0,
        signals: vec![signal.to_string()],
        confidence: 1.0,
    }
}

pub fn handle_codex_session_start(payload: &Value, state_dir: Option<&Path>) -> Value {
    let Some(sid) = extract_session_id(payload) else {
        return json!({});
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(sid);
    let cfg = load_codex_config(payload, &state.workspace_paths);
    if cfg.disabled {
        return json!({});
    }
    MetricsStore::new(state_dir).record_many(&[MetricEvent::CodexEvent, MetricEvent::SessionStart]);
    if status != LoadStatus::Ok {
        return json!({});
    }
    let cwd = extract_cwd(payload);
    let has_dirty = state.dirty_files.iter().any(|p| {
        let t = p.trim();
        !t.is_empty()
            && !cfg.is_path_ignored(t)
            && !is_ephemeral_or_external_edit_path(t, None, &state.workspace_paths, cwd)
    });
    let has_pending =
        state.checklist.iter().any(|i| !i.done) || state.plan_steps.iter().any(|i| !i.done);
    let has_plan = !state.plan_file.trim().is_empty();
    let has_issues = !state.issues.linked.is_empty();
    let has_swarm = state.swarm.has_activity();
    if !(state.active || has_dirty || has_pending || has_plan || has_issues || has_swarm) {
        return json!({});
    }
    context_output(
        "SessionStart",
        format_session_summary(&state, None, &state.workspace_paths, cwd),
    )
}

pub fn handle_codex_user_prompt_submit(payload: &Value, state_dir: Option<&Path>) -> Value {
    let Some(sid) = extract_session_id(payload) else {
        return json!({});
    };
    let Some(prompt) = non_empty_str(payload, "prompt") else {
        return json!({});
    };
    let effective_prompt = extract_effective_user_prompt(prompt);
    if effective_prompt.is_empty() {
        return json!({});
    }

    let cwd = extract_cwd(payload);
    if let Some(dir) = cwd {
        if load_project_config(&[], Some(dir)).disabled {
            return json!({});
        }
    }

    let incoming_turn_id =
        non_empty_str(payload, "turn_id").map(|s| truncate_chars(s.trim(), 128));
    let turn_key = make_codex_turn_key(payload, &effective_prompt);
    let store = BoulderStore::new(state_dir);

    let (classification, state_snapshot, effective_ws, cfg, state_repo, routing_input) = {
        let Some(_lock) = store.lock_for(sid) else {
            return json!({});
        };
        let (mut state, status) = store.load(sid);
        if status == LoadStatus::Corrupt {
            return json!({});
        }
        let eff_ws = effective_workspace_list(&state.workspace_paths, cwd);
        let cfg = load_project_config(&eff_ws, cwd);
        if cfg.disabled {
            return json!({});
        }

        let turn_id_differs = match (&incoming_turn_id, state.last_turn_id.trim()) {
            (Some(inc), prev) if !prev.is_empty() => inc.as_str() != prev,
            _ => false,
        };

        if state.pending_continuation
            && !turn_id_differs
            && state.matches_turn_input(&effective_prompt)
        {
            state.pending_continuation = false;
            let _ = store.save(&mut state);
            return json!({});
        }

        if is_turn_debounced(None, sid, &turn_key, state_dir) {
            return json!({});
        }

        state.continuation_count = 0;
        state.pending_continuation = false;
        state.edited_this_turn.clear();
        state.active_blockers.clear();
        state.dynamic_promoted = false;
        state.promotion_hint_pending = false;
        state.context_rot_warned_step = 0;
        state.quality_warned_fingerprint.clear();
        clear_stop_blocker_progress(&mut state.swarm);
        state.last_user_input = normalize_turn_input(&effective_prompt);
        state.last_user_input_hash = fingerprint_turn_input(&effective_prompt);
        state.last_turn_id = incoming_turn_id.unwrap_or_default();
        if let Some(dir) = cwd {
            state.workspace_paths = vec![dir.to_string()];
        }

        let notification = detect_harness_notification(&effective_prompt);
        let (classification, should_save, routing_input) = match notification {
            Some(HarnessNotification::PrMerged { number, url, repo }) => {
                apply_pr_event(&mut state.pr, &PrToolEvent::PrMerged { number, url, repo });
                state.reconcile_on_pr_settled(true);
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_codex_harness_classification("harness_pr_merged"),
                    true,
                    effective_prompt.clone(),
                )
            }
            Some(HarnessNotification::PrClosed { number, url, repo }) => {
                apply_pr_event(&mut state.pr, &PrToolEvent::PrClosed { number, url, repo });
                state.reconcile_on_pr_settled(false);
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_codex_harness_classification("harness_pr_closed"),
                    true,
                    effective_prompt.clone(),
                )
            }
            Some(HarnessNotification::PrUpdate { has_failure, .. }) => {
                if !has_failure {
                    state.turn_read_only = true;
                    state.turn_intent = "read_only".to_string();
                    state.turn_is_harness_notification = true;
                    (
                        read_only_codex_harness_classification("harness_pr_update"),
                        true,
                        effective_prompt.clone(),
                    )
                } else {
                    let c = Classification {
                        intent: "single".to_string(),
                        category: "ops".to_string(),
                        read_only: false,
                        should_swarm: false,
                        should_boulder: false,
                        ultrawork: false,
                        estimated_slices: 1,
                        signals: vec!["harness_pr_update_failure".to_string()],
                        confidence: 0.9,
                    };
                    state.turn_intent = c.intent.clone();
                    state.turn_read_only = false;
                    state.turn_is_harness_notification = false;
                    (c, status == LoadStatus::Ok, effective_prompt.clone())
                }
            }
            Some(HarnessNotification::SessionResume) => {
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_codex_harness_classification("harness_session_resume"),
                    true,
                    effective_prompt.clone(),
                )
            }
            Some(HarnessNotification::DelegatedTaskUpdate { task_id, status: st }) => {
                apply_swarm_event_with_workspaces(
                    &mut state.swarm,
                    SwarmToolEvent::DelegateUpdated {
                        task_id,
                        status: st,
                    },
                    &eff_ws,
                    cwd,
                );
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_codex_harness_classification("harness_delegate_update"),
                    true,
                    effective_prompt.clone(),
                )
            }
            Some(HarnessNotification::InterThreadMessage { body })
            | Some(HarnessNotification::ScheduledTask { body }) => {
                let c = classify_effective_prompt(&body);
                state.turn_intent = c.intent.clone();
                state.turn_read_only = c.read_only;
                state.turn_is_harness_notification = false;
                let mut save = status == LoadStatus::Ok || c.should_boulder || c.read_only;
                if c.should_boulder {
                    state.active = true;
                    state.mode = c.intent.clone();
                    if state.goal.trim().is_empty() {
                        state.goal = truncate_chars(body.trim(), 200);
                    }
                    save = true;
                }
                (c, save, body)
            }
            Some(HarnessNotification::HarnessNoise { .. }) => {
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_codex_harness_classification("harness_noise"),
                    status == LoadStatus::Ok,
                    effective_prompt.clone(),
                )
            }
            None => {
                let c = classify_effective_prompt(&effective_prompt);
                state.turn_intent = c.intent.clone();
                state.turn_read_only = c.read_only;
                state.turn_is_harness_notification = false;
                let mut save = status == LoadStatus::Ok || c.should_boulder || c.read_only;
                if c.should_boulder {
                    state.active = true;
                    state.mode = c.intent.clone();
                    if state.goal.trim().is_empty() {
                        state.goal = truncate_chars(effective_prompt.trim(), 200);
                    }
                    save = true;
                }
                (c, save, effective_prompt.clone())
            }
        };

        state.phase = state.compute_phase().to_string();
        if should_save || !state.last_turn_id.is_empty() {
            let _ = store.save(&mut state);
        }
        let state_repo = if !state.pr.repo.trim().is_empty() {
            Some(state.pr.repo.trim().to_string())
        } else {
            state
                .issues
                .linked
                .iter()
                .find(|i| !i.repo.trim().is_empty())
                .map(|i| i.repo.trim().to_string())
        };
        (
            classification,
            state,
            eff_ws,
            cfg,
            state_repo,
            routing_input,
        )
    };

    record_turn_debounce(None, sid, &turn_key, state_dir);

    let metrics = MetricsStore::new(state_dir);
    if classification.read_only || state_snapshot.paused {
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::PreInvocation]);
        return json!({});
    }
    let context_hint = if cfg.inject_workspace_context {
        let last_failed_cmd = if state_snapshot.last_verification_ok == Some(false) {
            state_snapshot
                .verifications
                .iter()
                .rev()
                .find(|v| !v.ok && !v.command.trim().is_empty())
                .map(|v| v.command.as_str())
        } else {
            None
        };
        crate::context::format_workspace_context_hint(
            &effective_ws,
            cwd,
            state_snapshot.compute_phase(),
            last_failed_cmd,
        )
    } else {
        None
    };
    let template_hint = if cfg.inject_github_templates && !effective_ws.is_empty() {
        discover_github_templates(&effective_ws).format_directive_hint()
    } else {
        None
    };
    let milestone_hint = build_milestone_directive_hint(
        &cfg,
        state_repo.as_deref(),
        &effective_ws,
        cwd,
        state_dir,
    );
    let duplicate_hint = build_duplicate_directive_hint(
        &cfg,
        &routing_input,
        state_repo.as_deref(),
        &state_snapshot,
        &effective_ws,
        cwd,
        state_dir,
    );
    let directive = if classification.intent == "single" {
        let mut parts = Vec::new();
        if let Some(ctx) = context_hint {
            parts.push(ctx);
        }
        if let Some(hint) = template_hint {
            parts.push(hint);
        }
        if let Some(ms) = milestone_hint {
            parts.push(ms);
        }
        if let Some(dup) = duplicate_hint {
            parts.push(dup);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" "))
        }
    } else {
        let routing_plan = crate::routing::resolve_routing(
            &classification.category,
            &routing_input,
            &cfg.routing,
            state_dir,
        );
        let mut text = build_prompt_directive(&classification, &routing_plan);
        if let Some(ctx) = context_hint {
            text.push(' ');
            text.push_str(&ctx);
        }
        if let Some(hint) = template_hint {
            text.push(' ');
            text.push_str(&hint);
        }
        if let Some(ms) = milestone_hint {
            text.push(' ');
            text.push_str(&ms);
        }
        if let Some(dup) = duplicate_hint {
            text.push(' ');
            text.push_str(&dup);
        }
        Some(text)
    };
    let Some(message) = directive else {
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::PreInvocation]);
        return json!({});
    };
    metrics.record_many(&[
        MetricEvent::CodexEvent,
        MetricEvent::PreInvocation,
        MetricEvent::PreInvocationInjected,
    ]);
    context_output("UserPromptSubmit", message)
}

pub fn handle_codex_post_tool_use(payload: &Value, state_dir: Option<&Path>) -> Value {
    let Some(sid) = extract_session_id(payload) else {
        return json!({});
    };
    let tool_name = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if tool_name.trim().is_empty() {
        return json!({});
    }
    let tool_input = payload.get("tool_input");
    let tool_response = extract_codex_tool_response(payload);
    let is_shell = is_codex_shell_tool(tool_name);
    let is_write_stdin = tool_name.trim().eq_ignore_ascii_case("write_stdin");
    let is_shell_like = is_shell || is_write_stdin;
    let (has_error, error_str) = detect_codex_tool_error(payload, is_shell_like);
    let cwd = extract_cwd(payload);
    let store = BoulderStore::new(state_dir);
    let (cfg, effective_ws) = if let Some(dir) = cwd {
        (load_project_config(&[], Some(dir)), vec![dir.to_string()])
    } else {
        let (st, st_status) = store.load(sid);
        if st_status == LoadStatus::Ok && !st.workspace_paths.is_empty() {
            let c = load_project_config(&st.workspace_paths, None);
            (c, st.workspace_paths)
        } else {
            (load_project_config(&[], None), Vec::new())
        }
    };
    if cfg.disabled {
        return json!({});
    }

    let metrics = MetricsStore::new(state_dir);
    let mut metric_events = vec![MetricEvent::CodexEvent];
    if is_codex_edit_tool(tool_name) {
        if !has_error {
            let paths: Vec<String> = extract_codex_edited_paths(tool_name, tool_input)
                .into_iter()
                .filter(|p| {
                    !cfg.is_path_ignored(p)
                        && !is_ephemeral_or_external_edit_path(p, None, &effective_ws, cwd)
                })
                .collect();
            if !paths.is_empty() {
                let ws_vec = cwd.map(|d| vec![d.to_string()]);
                let ws_opt = ws_vec.as_deref();
                let prompt = payload.get("prompt").and_then(|v| v.as_str());
                let (_, edit_status) = store.record_edit_with_options(
                    sid,
                    &paths,
                    ws_opt,
                    prompt,
                    cfg.auto_promote_on_edit,
                );
                if edit_status == LoadStatus::Ok {
                    metric_events.push(MetricEvent::PostToolEdit);
                }
            }
        }
        metrics.record_many(&metric_events);
        return json!({});
    }

    let norm_tool = tool_name.trim().to_ascii_lowercase();
    let is_fast_run_checks =
        norm_tool == "mcp_agy-fast_fast_run_checks" || norm_tool == "fast_run_checks";
    let (verify_cmd, matched_extra) =
        if let Some(cmd) = detect_codex_verification(tool_name, tool_input) {
            (Some(cmd), false)
        } else if let Some(cmd) = detect_codex_extra_verification(tool_name, tool_input, &cfg) {
            (Some(cmd), true)
        } else {
            (None, false)
        };
    if let Some(cmd_summary) = verify_cmd {
        let shell_outcome = if is_shell {
            classify_shell_response(tool_response, has_error)
        } else {
            ShellOutcome::Terminal
        };
        match shell_outcome {
            ShellOutcome::Running { session_id } => {
                if let Some(ref psid) = session_id {
                    let _ = store.record_pending_verification(sid, psid, &cmd_summary);
                }
            }
            ShellOutcome::Terminal => {
                let scope = if is_fast_run_checks || matched_extra {
                    crate::context::VerifyScope::Universal
                } else {
                    let raw_shell_cmd = extract_shell_command_args(tool_input)
                        .and_then(|v| {
                            v.get("command")
                                .and_then(|c| c.as_str())
                                .map(str::to_string)
                        });
                    crate::context::infer_verify_command_scope(
                        raw_shell_cmd.as_deref().unwrap_or(&cmd_summary),
                    )
                };
                let (_, ver_status) = store.record_verification_scoped(
                    sid,
                    &cmd_summary,
                    !has_error,
                    if has_error { &error_str } else { "" },
                    &scope,
                );
                if ver_status == LoadStatus::Ok {
                    metric_events.push(if has_error {
                        MetricEvent::PostToolVerificationFail
                    } else {
                        MetricEvent::PostToolVerificationOk
                    });
                }
            }
        }
    } else if is_write_stdin {
        if let Some(exec_sid) = extract_exec_session_id(tool_input) {
            if classify_shell_response(tool_response, has_error) == ShellOutcome::Terminal {
                if let Some((_, LoadStatus::Ok)) = store.complete_pending_verification(
                    sid,
                    &exec_sid,
                    !has_error,
                    if has_error { &error_str } else { "" },
                ) {
                    metric_events.push(if has_error {
                        MetricEvent::PostToolVerificationFail
                    } else {
                        MetricEvent::PostToolVerificationOk
                    });
                }
            }
        }
    }

    if let Some(steps) = extract_update_steps(tool_name, tool_input, has_error) {
        let _ = store.record_plan_steps(sid, steps);
    }

    let default_repo = detect_repo_from_git_config(&effective_ws, cwd);
    let _ = crate::routing::maybe_update_catalog_from_tool_call(
        tool_name,
        tool_input,
        tool_response,
        has_error,
        state_dir,
    );
    let _ = maybe_update_codex_milestone_cache(
        tool_name,
        tool_input,
        tool_response,
        has_error,
        state_dir,
        default_repo.as_deref(),
    );
    let _ = maybe_update_codex_work_cache(
        tool_name,
        tool_input,
        tool_response,
        has_error,
        state_dir,
        default_repo.as_deref(),
    );
    let pr_events = detect_codex_pr_events(tool_name, tool_input, tool_response, has_error);
    let issue_events = detect_codex_issue_events(
        tool_name,
        tool_input,
        tool_response,
        has_error,
        default_repo.as_deref(),
    );
    let swarm_event = detect_codex_swarm_event(tool_name, tool_input, tool_response, has_error);
    if !pr_events.is_empty() || !issue_events.is_empty() || swarm_event.is_some() {
        if let Some(_lock) = store.lock_for(sid) {
            let (mut state, status) = store.load(sid);
            if status != LoadStatus::Corrupt {
                for ev in &pr_events {
                    apply_pr_event(&mut state.pr, ev);
                }
                for ev in issue_events {
                    maybe_mirror_milestone_to_pr(&mut state.pr, &ev);
                    apply_issue_event(&mut state.issues, ev);
                }
                if let Some(ev) = swarm_event {
                    let (prev_pass, prev_fail) =
                        (state.swarm.verifier_passed, state.swarm.verifier_failed);
                    let eff_ws = effective_workspace_list(&state.workspace_paths, cwd);
                    apply_swarm_event_with_workspaces(&mut state.swarm, ev, &eff_ws, cwd);
                    let newly_passed = !prev_pass && state.swarm.verifier_passed;
                    let newly_failed = !prev_fail && state.swarm.verifier_failed;
                    if newly_passed || newly_failed {
                        let routing_cfg =
                            crate::routing::load_effective_routing_config(&cfg.routing);
                        crate::pr::apply_swarm_verdict_to_pr(
                            &mut state.pr,
                            state.swarm.verifier_passed,
                            &routing_cfg.gemini_verifier,
                        );
                    }
                }
                if let Some(dir) = cwd {
                    state.workspace_paths = vec![dir.to_string()];
                }
                state.phase = state.compute_phase().to_string();
                let _ = store.save(&mut state);
            }
        }
    }

    metrics.record_many(&metric_events);
    json!({})
}

pub fn handle_codex_stop(payload: &Value, state_dir: Option<&Path>) -> Value {
    let cwd = extract_cwd(payload);
    if let Some(dir) = cwd {
        if load_project_config(&[], Some(dir)).disabled {
            return json!({});
        }
    }

    let metrics = MetricsStore::new(state_dir);
    let (has_err, _) = detect_codex_tool_error(payload, false);
    if has_err {
        if let Some(sid) = extract_session_id(payload) {
            let store = BoulderStore::new(state_dir);
            if let Some(_lock) = store.lock_for(sid) {
                let (mut state, status) = store.load(sid);
                if status == LoadStatus::Ok
                    && state.pending_continuation
                    && !load_codex_config(payload, &state.workspace_paths).disabled
                {
                    state.pending_continuation = false;
                    let _ = store.save(&mut state);
                }
            }
        }
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopFailOpen,
        ]);
        return json!({});
    }

    let Some(sid) = extract_session_id(payload) else {
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopFailOpen,
        ]);
        return json!({});
    };

    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(sid) else {
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopFailOpen,
        ]);
        return json!({});
    };
    let (mut state, status) = store.load(sid);
    if status == LoadStatus::Corrupt {
        drop(_lock);
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopFailOpen,
        ]);
        return json!({});
    }

    let cfg = load_codex_config(payload, &state.workspace_paths);
    if cfg.disabled {
        return json!({});
    }

    if state.paused {
        drop(_lock);
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::StopTotal]);
        return json!({});
    }

    if state.turn_is_harness_notification && state.edited_this_turn.is_empty() {
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::StopTotal]);
        return json!({});
    }

    let dirty_files: Vec<&str> = state
        .dirty_files
        .iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.is_empty()
                && !cfg.is_path_ignored(s)
                && !is_ephemeral_or_external_edit_path(s, None, &state.workspace_paths, cwd)
        })
        .collect();
    let pending_items: Vec<&crate::state::ChecklistItem> =
        state.checklist.iter().filter(|i| !i.done).collect();
    let extra_reasons = collect_extra_stop_reasons(
        &state,
        &cfg,
        None,
        &state.workspace_paths,
        cwd,
        state_dir,
        false,
    );
    let pr_reasons = if cfg.require_peer_review || cfg.require_pr_merged {
        let pr_cfg = PrGateConfig {
            require_peer_review: cfg.require_peer_review,
            require_pr_merged: cfg.require_pr_merged,
        };
        evaluate_pr_gate(&state.pr, &pr_cfg)
    } else {
        Vec::new()
    };

    if state.turn_read_only
        && dirty_files.is_empty()
        && pending_items.is_empty()
        && extra_reasons.is_empty()
        && pr_reasons.is_empty()
    {
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::StopTotal]);
        return json!({});
    }

    let max_c = cfg.max_continuations.filter(|&n| n >= 1).unwrap_or_else(|| {
        if state.max_continuations >= 1 {
            state.max_continuations
        } else {
            DEFAULT_MAX_CONTINUATIONS
        }
    });
    let stop_hook_active =
        payload.get("stop_hook_active").and_then(|v| v.as_bool()) == Some(true);
    // If Codex signals stop_hook_active without persisted continuation state,
    // fail open immediately to prevent an unbounded continuation loop.
    if stop_hook_active && state.continuation_count == 0 {
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopLoopBreakerHit,
        ]);
        return json!({});
    }
    if state.continuation_count >= max_c {
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopLoopBreakerHit,
        ]);
        return json!({});
    }

    let mut reasons = Vec::new();
    if !dirty_files.is_empty() {
        reasons.push(format_dirty_files_reason(
            &dirty_files,
            state.last_verification_ok,
        ));
    } else if !state.turn_read_only
        && state.last_verification_ok == Some(false)
        && (state.last_edit_at.is_some() || !state.edited_this_turn.is_empty() || state.active)
    {
        reasons.push(format_failed_verification_reason(&state));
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
    reasons.extend(extra_reasons);
    reasons.extend(pr_reasons);

    if reasons.is_empty() {
        let had_blockers = !state.active_blockers.is_empty()
            || !state.swarm.last_blocker_fingerprint.is_empty()
            || state.swarm.blocker_repeat_count > 0
            || state.pending_continuation;
        if had_blockers {
            state.pending_continuation = false;
            state.active_blockers.clear();
            clear_stop_blocker_progress(&mut state.swarm);
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[MetricEvent::CodexEvent, MetricEvent::StopTotal]);
        return json!({});
    }

    if !state.swarm.overlap_warnings.is_empty() {
        reasons.push(format!(
            "ownership overlap warning: {}",
            truncate_chars(&state.swarm.overlap_warnings.join(", "), 160)
        ));
    }
    let escalation_hint = record_stop_blocker_progress(&mut state.swarm, &reasons);
    if escalation_hint.is_some() {
        if let Some(primary) = reasons.first() {
            state.record_compound_note(primary);
        }
    }
    let next_count = state.continuation_count + 1;
    state.continuation_count = next_count;
    state.pending_continuation = true;
    state.active_blockers = reasons.clone();
    state.phase = state.compute_phase().to_string();
    if let Some(esc) = escalation_hint {
        reasons.push(esc);
    }
    if store.save(&mut state).is_err() {
        drop(_lock);
        metrics.record_many(&[
            MetricEvent::CodexEvent,
            MetricEvent::StopTotal,
            MetricEvent::StopFailOpen,
        ]);
        return json!({});
    }
    drop(_lock);
    metrics.record_many(&[
        MetricEvent::CodexEvent,
        MetricEvent::StopTotal,
        MetricEvent::StopContinued,
    ]);

    let out = CodexStopOutput {
        decision: Some("block".to_string()),
        reason: Some(format!(
            "[agentworkflow {}/{}] {}. Complete and verify before stopping.",
            next_count,
            max_c,
            reasons.join("; ")
        )),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

/// Dispatch a Codex CLI hook payload for `event` (fail-open `{}` on unknown events or non-objects).
pub fn dispatch_codex_hook(event: &str, payload: &Value, state_dir: Option<&Path>) -> Value {
    if !payload.is_object() {
        return json!({});
    }
    match canonical_codex_event(event) {
        Some("SessionStart") => handle_codex_session_start(payload, state_dir),
        Some("UserPromptSubmit") => handle_codex_user_prompt_submit(payload, state_dir),
        Some("PostToolUse") => handle_codex_post_tool_use(payload, state_dir),
        Some("Stop") => handle_codex_stop(payload, state_dir),
        _ => json!({}),
    }
}

/// Fail-open Codex hook entry point reading JSON from `reader` and writing strict JSON to `writer`.
pub fn run_codex_hook_from_reader<R: Read, W: Write>(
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
        dispatch_codex_hook(event, &payload, state_dir)
    }))
    .unwrap_or_else(|_| json!({}));

    let line = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string());
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.write_all(b"\n");
    let _ = writer.flush();
    0
}

pub fn run_codex_hook_from_stdio(event: &str, state_dir: Option<&Path>) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_codex_hook_from_reader(event, stdin.lock(), stdout.lock(), state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = env::temp_dir().join(format!(
                "agentwf-codex-{}-{}-{}-{}",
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
    fn strict_codex_schema_validation() {
        assert!(is_valid_codex_event("SessionStart"));
        assert!(is_valid_codex_event("userpromptsubmit"));
        assert!(is_valid_codex_event("PostToolUse"));
        assert!(is_valid_codex_event("Stop"));
        assert!(!is_valid_codex_event("PreInvocation"));

        assert!(validate_codex_hook_output("SessionStart", &json!({})).is_empty());
        assert!(validate_codex_hook_output(
            "SessionStart",
            &json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "ok"}})
        )
        .is_empty());
        assert!(!validate_codex_hook_output(
            "SessionStart",
            &json!({"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "ok"}})
        )
        .is_empty());
        assert!(!validate_codex_hook_output(
            "UserPromptSubmit",
            &json!({"additionalContext": "flat-wrong"})
        )
        .is_empty());
        assert!(!validate_codex_hook_output(
            "UserPromptSubmit",
            &json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit"}})
        )
        .is_empty());

        assert!(validate_codex_hook_output("PostToolUse", &json!({})).is_empty());
        assert!(!validate_codex_hook_output("PostToolUse", &json!({"extra": true})).is_empty());

        assert!(validate_codex_hook_output("Stop", &json!({})).is_empty());
        assert!(validate_codex_hook_output(
            "Stop",
            &json!({"decision": "block", "reason": "unverified"})
        )
        .is_empty());
        assert!(!validate_codex_hook_output(
            "Stop",
            &json!({"decision": "continue", "reason": "wrong-word"})
        )
        .is_empty());
        assert!(!validate_codex_hook_output("Stop", &json!({"decision": "block"})).is_empty());
        assert!(!validate_codex_hook_output("Stop", &json!({"reason": "no-decision"})).is_empty());
        assert!(!validate_codex_hook_output("Unknown", &json!({})).is_empty());
    }

    #[test]
    fn session_start_restores_active_and_truncates_korean_safely() {
        let td = TestDir::new("session");
        let store = BoulderStore::new(Some(&td.0));

        let empty = dispatch_codex_hook(
            "SessionStart",
            &json!({"session_id": "s-empty", "hook_event_name": "SessionStart", "cwd": "/repo", "model": "gpt-5"}),
            Some(&td.0),
        );
        assert_eq!(empty, json!({}));
        assert!(validate_codex_hook_output("SessionStart", &empty).is_empty());

        let long_ko_goal = "한글목표테스트".repeat(30);
        store
            .init_boulder(
                "s-ko",
                &long_ko_goal,
                &["1단계 구현".to_string(), "2단계 검증".to_string()],
                "ultrawork",
                3,
                &["/repo".to_string()],
            )
            .unwrap();
        let restored = dispatch_codex_hook(
            "SessionStart",
            &json!({"session_id": "s-ko", "hook_event_name": "SessionStart"}),
            Some(&td.0),
        );
        assert!(validate_codex_hook_output("SessionStart", &restored).is_empty());
        let ctx = restored["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("mode=ultrawork"));
        assert!(ctx.contains("pending_items=2"));
        assert!(ctx.contains("한글목표"));

        fs::write(store.path_for("s-corrupt"), "{not-json").unwrap();
        assert_eq!(
            dispatch_codex_hook(
                "SessionStart",
                &json!({"session_id": "s-corrupt"}),
                Some(&td.0)
            ),
            json!({})
        );
    }

    #[test]
    fn user_prompt_submit_debounce_read_only_and_reentry() {
        let td = TestDir::new("prompt");
        let store = BoulderStore::new(Some(&td.0));

        let p = json!({
            "session_id": "s-up",
            "hook_event_name": "UserPromptSubmit",
            "cwd": "/workspace",
            "model": "gpt-5-codex",
            "prompt": "다음을 병렬로 구현해줘:\n1. src/codex.rs\n2. src/install.rs"
        });
        let first = dispatch_codex_hook("UserPromptSubmit", &p, Some(&td.0));
        assert!(validate_codex_hook_output("UserPromptSubmit", &first).is_empty());
        let ctx = first["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("auto-swarm"));

        // Identical prompt debounced.
        let second = dispatch_codex_hook("UserPromptSubmit", &p, Some(&td.0));
        assert_eq!(second, json!({}));

        // Pure Korean question stays silent and sets turn_read_only.
        let ro = dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": "s-ro",
                "cwd": "/workspace",
                "prompt": "이 모듈 구조 설명해줘?"
            }),
            Some(&td.0),
        );
        assert_eq!(ro, json!({}));
        assert!(store.load("s-ro").0.turn_read_only);
        assert_eq!(
            dispatch_codex_hook("Stop", &json!({"session_id": "s-ro"}), Some(&td.0)),
            json!({})
        );

        // Continuation re-entry preserves continuation_count.
        let (mut st, _) = store.load("s-up");
        st.continuation_count = 2;
        st.pending_continuation = true;
        store.save(&mut st).unwrap();
        let reentry = dispatch_codex_hook("UserPromptSubmit", &p, Some(&td.0));
        assert_eq!(reentry, json!({}));
        let (after, _) = store.load("s-up");
        assert_eq!(after.continuation_count, 2);
        assert!(!after.pending_continuation);
    }

    #[test]
    fn post_tool_use_aliases_and_verification_flow() {
        let td = TestDir::new("tool");
        let store = BoulderStore::new(Some(&td.0));
        let sid = "s-tool";

        // apply_patch raw patch string marks multiple files dirty.
        let e1 = dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": "/repo",
                "tool_name": "apply_patch",
                "tool_input": "*** Begin Patch\n*** Update File: src/codex.rs\n*** Add File: src/install.rs\n*** End Patch",
                "tool_response": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert_eq!(e1, json!({}));
        assert!(validate_codex_hook_output("PostToolUse", &e1).is_empty());
        assert_eq!(
            store.load(sid).0.dirty_files,
            vec!["src/codex.rs", "src/install.rs"]
        );

        // Failed Bash edit does not record dirty path.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_file",
                "tool_input": {"file_path": "src/ignored.rs"},
                "tool_error": "permission denied"
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(sid).0.dirty_files.len(), 2);

        // Codex shell_command failing exit_code keeps dirty_files set.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "shell_command",
                "tool_input": {"command": ["bash", "-lc", "cargo test --lib codex"]},
                "tool_response": {"metadata": {"exit_code": 101}}
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(sid).0.last_verification_ok, Some(false));
        assert_eq!(store.load(sid).0.dirty_files.len(), 2);

        // Masked command via Bash must NOT clear dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test || true"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(sid).0.dirty_files.len(), 2);

        // Array echo must NOT clear dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "shell_command",
                "tool_input": {"command": ["echo", "cargo test"]},
                "tool_response": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(sid).0.dirty_files.len(), 2);

        // Passing Bash verification clears dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --lib codex && cargo test --lib install"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert!(store.load(sid).0.dirty_files.is_empty());
        assert_eq!(store.load(sid).0.last_verification_ok, Some(true));
    }

    #[test]
    fn stop_block_loop_breaker_stop_hook_active_pause_and_corrupt() {
        let td = TestDir::new("stop");
        let store = BoulderStore::new(Some(&td.0));
        let sid = "s-stop";

        store.record_edit(sid, &["src/a.rs".to_string()], None);
        let s1 = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "stop_hook_active": false}),
            Some(&td.0),
        );
        assert!(validate_codex_hook_output("Stop", &s1).is_empty());
        assert_eq!(s1["decision"], "block");
        assert!(s1["reason"].as_str().unwrap().contains("1/3"));

        let s2 = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "stop_hook_active": true}),
            Some(&td.0),
        );
        assert_eq!(s2["decision"], "block");
        assert!(s2["reason"].as_str().unwrap().contains("2/3"));

        let s3 = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "stop_hook_active": true}),
            Some(&td.0),
        );
        assert_eq!(s3["decision"], "block");
        assert!(s3["reason"].as_str().unwrap().contains("3/3"));

        // Reached max_continuations -> allow stop.
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "stop_hook_active": true}),
                Some(&td.0),
            ),
            json!({})
        );

        // Fresh dirty session with stop_hook_active=true fails open immediately.
        store.record_edit("s-active-fresh", &["src/x.rs".to_string()], None);
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": "s-active-fresh", "stop_hook_active": true}),
                Some(&td.0),
            ),
            json!({})
        );

        // Paused session allows stop.
        store.set_paused("s-active-fresh", true);
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": "s-active-fresh", "stop_hook_active": false}),
                Some(&td.0),
            ),
            json!({})
        );

        // Error payload allows stop.
        store.record_edit("s-err", &["src/e.rs".to_string()], None);
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": "s-err", "error": "interrupted"}),
                Some(&td.0),
            ),
            json!({})
        );

        // Corrupt state fails open.
        fs::write(store.path_for("s-bad"), "broken-json").unwrap();
        assert_eq!(
            dispatch_codex_hook("Stop", &json!({"session_id": "s-bad"}), Some(&td.0)),
            json!({})
        );
    }

    #[test]
    fn malformed_stdin_and_unknown_events_fail_open() {
        let td = TestDir::new("reader");
        let mut out = Vec::new();
        let code = run_codex_hook_from_reader("Stop", b"{malformed".as_slice(), &mut out, Some(&td.0));
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), json!({}));

        let mut empty_out = Vec::new();
        assert_eq!(
            run_codex_hook_from_reader("UserPromptSubmit", b"".as_slice(), &mut empty_out, Some(&td.0)),
            0
        );
        assert_eq!(serde_json::from_slice::<Value>(&empty_out).unwrap(), json!({}));

        assert_eq!(dispatch_codex_hook("Unknown", &json!({}), Some(&td.0)), json!({}));
        assert_eq!(dispatch_codex_hook("Stop", &json!([1, 2, 3]), Some(&td.0)), json!({}));
    }

    #[test]
    fn codex_in_process_latency_under_15ms() {
        let td = TestDir::new("lat");
        let store = BoulderStore::new(Some(&td.0));
        store
            .init_boulder("s-lat", "Latency test", &["step 1".to_string()], "boulder", 3, &[])
            .unwrap();
        store.record_edit("s-lat", &["src/a.rs".to_string()], None);

        let payload = json!({
            "session_id": "s-lat",
            "tool_name": "Bash",
            "tool_input": {"command": "echo hi"},
            "tool_response": {"exit_code": 0}
        });
        let mut samples = Vec::with_capacity(20);
        for _ in 0..20 {
            let t0 = Instant::now();
            dispatch_codex_hook("PostToolUse", &payload, Some(&td.0));
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!(samples[18] < 15.0, "PostToolUse p95 {:.3}ms >= 15ms", samples[18]);
    }

    #[test]
    fn codex_user_prompt_submit_includes_dynamic_deepseek_hint() {
        let td = TestDir::new("codex-ds");
        let store = crate::routing::CatalogStore::new(Some(&td.0));
        let mut cat = crate::routing::ModelCatalog::default();
        crate::routing::merge_catalog_providers(
            &mut cat,
            vec![crate::routing::DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec!["opencode-go/deepseek-v4-pro".to_string()],
                updated_at: crate::state::now_secs(),
            }],
            false,
        );
        store.save(&cat).unwrap();

        let prompt = "다음을 병렬로 구현해줘:\n1. src/a.rs\n2. src/b.rs";
        let cls = classify_effective_prompt(prompt);
        let mut hybrid_ov = crate::routing::RoutingOverride::default();
        hybrid_ov.mode = Some("hybrid".to_string());
        let plan = crate::routing::resolve_routing_with_options(
            &cls.category,
            prompt,
            &hybrid_ov,
            Some(&td.0),
            None,
            false,
        );
        let ctx = build_prompt_directive(&cls, &plan);
        assert!(ctx.contains("opencode-go/deepseek-v4-pro"), "ctx: {}", ctx);
        assert!(
            !ctx.contains("DeepSeek delegate_task(role:'review'"),
            "DeepSeek must never be recommended for review: {}",
            ctx
        );
        assert!(
            ctx.contains("Run Antigravity delegate_task(role:'review')"),
            "ctx: {}",
            ctx
        );
    }

    #[test]
    fn codex_user_prompt_submit_defaults_native_review() {
        let td = TestDir::new("codex-native-def");
        let store = crate::routing::CatalogStore::new(Some(&td.0));
        let mut cat = crate::routing::ModelCatalog::default();
        crate::routing::merge_catalog_providers(
            &mut cat,
            vec![crate::routing::DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec![
                    "opencode/other-gemini-model".to_string(),
                    "opencode-go/deepseek-v4-pro".to_string(),
                ],
                updated_at: crate::state::now_secs(),
            }],
            false,
        );
        store.save(&cat).unwrap();

        let prompt = "다음을 병렬로 구현해줘:\n1. src/a.rs\n2. src/b.rs";
        let cls = classify_effective_prompt(prompt);
        let plan = crate::routing::resolve_routing_with_options(
            &cls.category,
            prompt,
            &crate::routing::RoutingOverride::default(),
            Some(&td.0),
            None,
            false,
        );
        let ctx = build_prompt_directive(&cls, &plan);
        assert!(
            ctx.contains("Run Antigravity delegate_task(role:'review')"),
            "ctx: {}",
            ctx
        );
        assert!(!ctx.to_ascii_lowercase().contains("opencode"), "ctx: {}", ctx);
        assert!(!ctx.to_ascii_lowercase().contains("deepseek"), "ctx: {}", ctx);
    }

    #[test]
    fn codex_defect1_and_defect2_error_and_ephemeral_filtering() {
        let td = TestDir::new("codex-d1-d2");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();
        let sid = "s-d12";

        // Failed edit via tool_response.is_error=true not recorded.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "write_file",
                "tool_input": {"file_path": format!("{}/src/a.rs", ws)},
                "tool_response": {"is_error": true}
            }),
            Some(&state_dir),
        );
        assert!(BoulderStore::new(Some(&state_dir)).load(sid).0.dirty_files.is_empty());

        // External /tmp/pr-body.md and brain path filtered out; in-workspace edit recorded.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "write_file",
                "tool_input": {"file_path": "/tmp/pr-body.md"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "write_file",
                "tool_input": {"file_path": "/var/data/antigravity-acp/brain/s1/plan.md"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert!(BoulderStore::new(Some(&state_dir)).load(sid).0.dirty_files.is_empty());

        let inside = format!("{}/src/lib.rs", ws);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "write_file",
                "tool_input": {"file_path": inside},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(BoulderStore::new(Some(&state_dir)).load(sid).0.dirty_files.len(), 1);

        // Plain-text shell header error keeps dirty_files set.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_response": "Command exited with code 1.\n\nCommand output:\nfail"
            }),
            Some(&state_dir),
        );
        let st_fail = BoulderStore::new(Some(&state_dir)).load(sid).0;
        assert_eq!(st_fail.last_verification_ok, Some(false));
        assert_eq!(st_fail.dirty_files.len(), 1);

        // Code 0 with body containing "Command exited with code 1" clears dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_response": "Command exited with code 0.\n\nCommand output:\nCommand exited with code 1"
            }),
            Some(&state_dir),
        );
        assert!(BoulderStore::new(Some(&state_dir)).load(sid).0.dirty_files.is_empty());

        // Pre-existing external dirty files auto-heal in Stop and SessionStart.
        let store = BoulderStore::new(Some(&state_dir));
        store.record_edit("s-heal", &["/tmp/pr-body.md".to_string()], Some(&[ws.clone()]));
        assert_eq!(
            dispatch_codex_hook("SessionStart", &json!({"session_id": "s-heal", "cwd": ws}), Some(&state_dir)),
            json!({})
        );
        assert_eq!(
            dispatch_codex_hook("Stop", &json!({"session_id": "s-heal", "cwd": ws}), Some(&state_dir)),
            json!({})
        );
    }

    #[test]
    fn codex_defect5_notifications_guard4_and_milestones() {
        let td = TestDir::new("codex-d5-ms");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:owner/repo.git\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"require_milestone": true, "inject_github_milestones": true}"#,
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));

        // 1. PrMerged clears active boulder, updates state.pr, preserves goal.
        let sid_m = "s-merged";
        store
            .init_boulder(sid_m, "Codex Goal", &[], "ultrawork", 3, &[ws.clone()])
            .unwrap();
        assert_eq!(
            dispatch_codex_hook(
                "UserPromptSubmit",
                &json!({
                    "session_id": sid_m,
                    "cwd": ws,
                    "prompt": "Pull request #8 (https://github.com/owner/repo/pull/8) was merged."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        let st_m = store.load(sid_m).0;
        assert_eq!(st_m.pr.state, "MERGED");
        assert_eq!(st_m.goal, "Codex Goal");
        assert!(!st_m.active);
        assert!(st_m.turn_read_only);

        // 2. Active read-only Guard 4 exits cleanly when no blockers exist.
        let sid_ro = "s-ro-active";
        store
            .init_boulder(sid_ro, "Active Goal", &[], "boulder", 3, &[ws.clone()])
            .unwrap();
        assert_eq!(
            dispatch_codex_hook(
                "UserPromptSubmit",
                &json!({
                    "session_id": sid_ro,
                    "cwd": ws,
                    "prompt": "Continue where you left off. Your last turn was cut short."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        assert_eq!(
            dispatch_codex_hook("Stop", &json!({"session_id": sid_ro, "cwd": ws}), Some(&state_dir)),
            json!({})
        );

        // 3. Milestone cache update (array shell_command) + single prompt hint + PR mirror + Stop gate + SessionStart summary.
        let sid_ms = "s-ms";
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid_ms,
                "cwd": ws,
                "tool_name": "shell_command",
                "tool_input": {"command": ["bash", "-lc", "gh api repos/owner/repo/milestones"]},
                "tool_response": {
                    "exit_code": 0,
                    "output": "[{\"number\": 5, \"title\": \"Release 5\", \"state\": \"open\", \"open_issues\": 1, \"closed_issues\": 0}]"
                }
            }),
            Some(&state_dir),
        );
        let up = dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid_ms,
                "cwd": ws,
                "prompt": "src/codex.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("UserPromptSubmit", &up).is_empty());
        let ctx = up["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("[milestone]"), "ctx: {}", ctx);
        assert!(ctx.contains("#5"), "ctx: {}", ctx);

        // Open PR #30 without milestone blocks Codex Stop.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid_ms,
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "gh pr create --title fix --body ok"},
                "tool_response": {"exit_code": 0, "output": "https://github.com/owner/repo/pull/30"}
            }),
            Some(&state_dir),
        );
        let stop_blk = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid_ms, "cwd": ws}),
            Some(&state_dir),
        );
        assert_eq!(stop_blk["decision"], "block");
        assert!(stop_blk["reason"].as_str().unwrap().contains("milestone required"));

        // Assign milestone via gh api -> mirrors into state.pr -> SessionStart shows milestone=#5 & Stop passes.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid_ms,
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "gh api -X PATCH repos/owner/repo/issues/30 -F milestone=5"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid_ms).0.pr.milestone_number, Some(5));

        let (mut st_act, _) = store.load(sid_ms);
        st_act.active = true;
        store.save(&mut st_act).unwrap();
        let ss = dispatch_codex_hook(
            "SessionStart",
            &json!({"session_id": sid_ms, "cwd": ws}),
            Some(&state_dir),
        );
        assert!(ss["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("milestone=#5"));

        assert_eq!(
            dispatch_codex_hook("Stop", &json!({"session_id": sid_ms, "cwd": ws}), Some(&state_dir)),
            json!({})
        );
    }

    #[test]
    fn codex_auto_enforce_unnumbered_non_mirror_and_header_prefixed_cache() {
        let td = TestDir::new("codex-ms-auto");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:owner/repo.git\n",
        )
        .unwrap();
        // Intentionally NO `.agentworkflow.json` to verify auto-enforce!
        let ws = repo_dir.to_string_lossy().into_owned();
        let sid = "s-auto";

        // 1. Header-prefixed `Output:\n[...]` passive cache update with `{owner}/{repo}` placeholder.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": {"command": "gh api repos/{owner}/{repo}/milestones?state=open"},
                "tool_response": "Command exited with code 0.\nOutput:\n[{\"number\": 9, \"title\": \"M9\", \"state\": \"open\", \"open_issues\": 1, \"closed_issues\": 0}]"
            }),
            Some(&state_dir),
        );
        let cache = crate::github::MilestoneCacheStore::new(Some(&state_dir))
            .load()
            .unwrap();
        assert!(cache.find_repo("owner/repo").unwrap().has_open_milestones());

        // 2. Open PR without milestone + unnumbered issue with milestone -> unnumbered issue MUST NOT mirror onto PR!
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "pull_request_create",
                "tool_input": {"title": "feat: codex"},
                "tool_response": {"ok": true}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "create_issue",
                "tool_input": {"title": "unnumbered issue", "milestone": 9},
                "tool_response": {"ok": true}
            }),
            Some(&state_dir),
        );
        assert_eq!(
            BoulderStore::new(Some(&state_dir)).load(sid).0.pr.milestone_number,
            None
        );

        // 3. Auto-enforce blocks Codex Stop without `.agentworkflow.json`!
        let stop_blk = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "cwd": ws}),
            Some(&state_dir),
        );
        assert_eq!(stop_blk["decision"], "block");
        assert!(stop_blk["reason"].as_str().unwrap().contains("milestone required"));
    }

    #[test]
    fn codex_duplicate_directive_work_cache_and_stop_gate_ack_flow() {
        let td = TestDir::new("codex-dup");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:owner/repo.git\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"inject_github_milestones": false, "require_milestone": false}"#,
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();
        let sid = "s-codex-dup";

        // 1. Cold cache + issue creation intent emits `[github-dup]` cold hint.
        let cold = dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": "s-codex-cold",
                "cwd": ws,
                "prompt": "새 이슈 생성해줘: 중복 감지"
            }),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("UserPromptSubmit", &cold).is_empty());
        let cold_ctx = cold["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            cold_ctx.contains("[github-dup] work cache missing for owner/repo"),
            "cold_ctx: {}",
            cold_ctx
        );

        // 2. Passive PostToolUse work-cache update via Codex array `shell_command`.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "shell_command",
                "tool_input": {"command": ["bash", "-lc", "gh issue list --json number,title,state"]},
                "tool_response": {
                    "exit_code": 0,
                    "output": "[{\"number\": 14, \"title\": \"Codex duplicate work detection integration\", \"state\": \"OPEN\"}]"
                }
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "tool_name": "shell_command",
                "tool_input": {"command": ["bash", "-lc", "gh pr list --json number,title,state,body,files"]},
                "tool_response": "Command exited with code 0.\n\nCommand output:\n[{\"number\": 88, \"title\": \"feat(codex): handle #14\", \"state\": \"OPEN\", \"body\": \"Closes #14\", \"files\": [{\"path\": \"src/codex.rs\"}, {\"path\": \"src/hooks.rs\"}]}]"
            }),
            Some(&state_dir),
        );
        let work_cache = crate::dup::GithubWorkCacheStore::new(Some(&state_dir))
            .load()
            .unwrap();
        let snap = work_cache.find_repo("owner/repo").unwrap();
        assert_eq!(snap.issues.len(), 1);
        assert_eq!(snap.prs.len(), 1);
        assert_eq!(snap.prs[0].number, 88);

        // 3. Codex UserPromptSubmit injects `[github-dup]` hint when prompt overlaps cached work.
        let up = dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "cwd": ws,
                "prompt": "#14 Codex duplicate work detection integration 구현해줘"
            }),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("UserPromptSubmit", &up).is_empty());
        let ctx = up["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("[github-dup]"), "ctx: {}", ctx);
        assert!(ctx.contains("PR#88(work-collision)"), "ctx: {}", ctx);
        assert!(ctx.contains("#14(dup-issue)"), "ctx: {}", ctx);

        // 4. Codex Stop blocks when linked issue #14 collides with open PR #88.
        let store = BoulderStore::new(Some(&state_dir));
        let (mut st, _) = store.load(sid);
        st.issues.linked.push(crate::github::LinkedIssue {
            number: 14,
            repo: "owner/repo".to_string(),
            url: "https://github.com/owner/repo/issues/14".to_string(),
            title: "Codex duplicate work detection integration".to_string(),
            status: "OPEN".to_string(),
            board_added: false,
            milestone: String::new(),
            milestone_number: None,
            labels: Vec::new(),
            updated_at: 0.0,
        });
        store.save(&mut st).unwrap();

        let blk = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("Stop", &blk).is_empty());
        assert_eq!(blk["decision"], "block");
        let reason = blk["reason"].as_str().unwrap();
        assert!(reason.contains("open PR #88"), "reason: {}", reason);

        // 5. Acknowledging PR #88 unblocks Codex Stop cleanly.
        let (mut st_ack, _) = store.load(sid);
        st_ack.issues.acked_duplicate_numbers.push(88);
        st_ack.continuation_count = 0;
        store.save(&mut st_ack).unwrap();

        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "cwd": ws, "stop_hook_active": false}),
                Some(&state_dir),
            ),
            json!({})
        );
    }

    #[test]
    fn bug1_codex_async_exec_command_and_write_stdin_completion() {
        let td = TestDir::new("codex-bug1");
        let state_dir = td.0.join("state");
        let store = BoulderStore::new(Some(&state_dir));
        let metrics = MetricsStore::new(Some(&state_dir));
        let sid = "s-async";

        store.record_edit(sid, &["src/codex.rs".to_string()], None);

        // 1. exec_command returns running session_id -> dirty_files NOT cleared, pending recorded.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "exec_command",
                "tool_input": {"cmd": "cargo test --lib codex::"},
                "tool_response": {"session_id": 4242, "output": "compiling..."}
            }),
            Some(&state_dir),
        );
        let st1 = store.load(sid).0;
        assert_eq!(st1.dirty_files, vec!["src/codex.rs"]);
        assert_eq!(st1.last_verification_ok, None);
        assert_eq!(st1.pending_verifications.len(), 1);
        assert_eq!(st1.pending_verifications[0].session_id, "4242");

        // 2. Intermediate write_stdin still running -> dirty_files remains, pending remains.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_stdin",
                "tool_input": {"session_id": 4242, "chars": ""},
                "tool_response": "Chunk ID: c1\nWall time: 1.0s\nProcess running with session ID 4242\nOutput:\nrunning 5 tests"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.dirty_files, vec!["src/codex.rs"]);
        assert_eq!(store.load(sid).0.pending_verifications.len(), 1);

        // 3. Terminal failing write_stdin (JSON-encoded string tool_input) -> records fail & keeps dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_stdin",
                "tool_input": "{\"session_id\": 4242, \"chars\": \"\"}",
                "tool_response": "Chunk ID: c2\nWall time: 2.0s\nProcess exited with code 101\nOutput:\nFAILED"
            }),
            Some(&state_dir),
        );
        let st_fail = store.load(sid).0;
        assert_eq!(st_fail.dirty_files, vec!["src/codex.rs"]);
        assert_eq!(st_fail.last_verification_ok, Some(false));
        assert!(st_fail.pending_verifications.is_empty());
        assert_eq!(metrics.load().post_tool_verifications_fail, 1);

        // 4. New async exec_command with string process_id -> terminal passing write_stdin clears dirty_files.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "exec_command",
                "tool_input": {"cmd": "cargo test --lib codex::"},
                "tool_response": {"process_id": "proc-99", "status": "running"}
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.dirty_files, vec!["src/codex.rs"]);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_stdin",
                "tool_input": {"process_id": "proc-99", "chars": ""},
                "tool_response": {"exit_code": 0, "output": "test result: ok"}
            }),
            Some(&state_dir),
        );
        let st_ok = store.load(sid).0;
        assert!(st_ok.dirty_files.is_empty());
        assert_eq!(st_ok.last_verification_ok, Some(true));
        assert_eq!(metrics.load().post_tool_verifications_ok, 1);

        // 5. Unknown session_id on write_stdin and post-edit stale completion must NOT clear new dirty_files.
        store.record_edit(sid, &["src/hooks.rs".to_string()], None);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_stdin",
                "tool_input": {"session_id": 99999},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.dirty_files, vec!["src/hooks.rs"]);

        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "exec_command",
                "tool_input": {"cmd": "cargo test"},
                "tool_response": {"session_id": 5555}
            }),
            Some(&state_dir),
        );
        store.record_edit(sid, &["src/hooks.rs".to_string()], None);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "write_stdin",
                "tool_input": {"session_id": 5555},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.dirty_files, vec!["src/hooks.rs"]);
    }

    #[test]
    fn bug2_codex_stop_blocks_on_failed_verification_after_dirty_files_cleared() {
        let td = TestDir::new("codex-bug2");
        let state_dir = td.0.join("state");
        let store = BoulderStore::new(Some(&state_dir));
        let sid = "s-bug2";

        // Edit -> cargo build clears dirty_files -> cargo test fails.
        store.record_edit(sid, &["src/codex.rs".to_string()], None);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo build"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert!(store.load(sid).0.dirty_files.is_empty());

        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --lib codex::"},
                "tool_response": {"exit_code": 101}
            }),
            Some(&state_dir),
        );
        assert!(store.load(sid).0.dirty_files.is_empty());
        assert_eq!(store.load(sid).0.last_verification_ok, Some(false));

        // Codex Stop blocks with failing command details.
        let blk = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "stop_hook_active": false}),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("Stop", &blk).is_empty());
        assert_eq!(blk["decision"], "block");
        let reason = blk["reason"].as_str().unwrap();
        assert!(reason.contains("last verification failed"), "reason: {}", reason);
        assert!(reason.contains("cargo test --lib codex::"), "reason: {}", reason);

        // Passing cargo test unblocks Codex Stop.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --lib codex::"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "stop_hook_active": false}),
                Some(&state_dir),
            ),
            json!({})
        );
    }

    #[test]
    fn bug4_codex_continuation_reset_on_allow_stop_and_turn_id() {
        let td = TestDir::new("codex-bug4");
        let state_dir = td.0.join("state");
        let store = BoulderStore::new(Some(&state_dir));
        let sid = "s-bug4";

        // 1. Turn 1 records last_turn_id, hits loop-breaker -> pending_continuation cleared.
        dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "turn_id": "t-1",
                "prompt": "계속해"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.last_turn_id, "t-1");

        store.record_edit(sid, &["src/codex.rs".to_string()], None);
        for _ in 0..3 {
            let blk = dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "stop_hook_active": false}),
                Some(&state_dir),
            );
            assert_eq!(blk["decision"], "block");
            assert!(store.load(sid).0.pending_continuation);
        }
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "stop_hook_active": true}),
                Some(&state_dir),
            ),
            json!({})
        );
        assert!(!store.load(sid).0.pending_continuation);
        assert_eq!(store.load(sid).0.continuation_count, 3);

        // Turn 2 with SAME prompt ("계속해") and new turn_id resets continuation_count = 0!
        dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "turn_id": "t-2",
                "prompt": "계속해"
            }),
            Some(&state_dir),
        );
        let st_t2 = store.load(sid).0;
        assert_eq!(st_t2.continuation_count, 0);
        assert_eq!(st_t2.last_turn_id, "t-2");

        // 2. Stale pending_continuation: same turn_id preserves count, different turn_id resets count.
        let (mut st, _) = store.load(sid);
        st.continuation_count = 2;
        st.pending_continuation = true;
        store.save(&mut st).unwrap();

        dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "turn_id": "t-2",
                "prompt": "계속해"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.continuation_count, 2);
        assert!(!store.load(sid).0.pending_continuation);

        let (mut st2, _) = store.load(sid);
        st2.pending_continuation = true;
        store.save(&mut st2).unwrap();
        dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "turn_id": "t-3",
                "prompt": "계속해"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.continuation_count, 0);
        assert_eq!(store.load(sid).0.last_turn_id, "t-3");

        // 3. Error stop, read-only stop, and clean stop all clear pending_continuation.
        for (label, payload, setup_ro, clean_dirty) in [
            (
                "error-stop",
                json!({"session_id": sid, "error": "interrupted"}),
                false,
                false,
            ),
            (
                "guard4-ro",
                json!({"session_id": sid, "stop_hook_active": false}),
                true,
                true,
            ),
            (
                "guard6-clean",
                json!({"session_id": sid, "stop_hook_active": false}),
                false,
                true,
            ),
        ] {
            let (mut s, _) = store.load(sid);
            s.pending_continuation = true;
            s.turn_read_only = setup_ro;
            if clean_dirty {
                s.dirty_files.clear();
            } else {
                s.dirty_files = vec!["src/codex.rs".to_string()];
            }
            store.save(&mut s).unwrap();
            assert_eq!(
                dispatch_codex_hook("Stop", &payload, Some(&state_dir)),
                json!({}),
                "{}",
                label
            );
            assert!(
                !store.load(sid).0.pending_continuation,
                "{} must clear pending_continuation",
                label
            );
        }
    }

    #[test]
    fn codex_wave2_context_scoped_verify_steps_bridge_and_guard4() {
        let td = TestDir::new("wave2");
        let state_dir = td.0.join("state");
        let repo = td.0.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/feat/codex-w2\n").unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(
            repo.join(".agentworkflow.json"),
            r#"{"require_peer_review": true}"#,
        )
        .unwrap();
        let ws = repo.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));
        let sid = "s-wave2";

        // 1. UserPromptSubmit injects [context] for single prompt.
        let up = dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "prompt": "Fix typo in src/lib.rs"
            }),
            Some(&state_dir),
        );
        assert!(validate_codex_hook_output("UserPromptSubmit", &up).is_empty());
        let ctx = up["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("[context]"), "ctx: {}", ctx);
        assert!(ctx.contains("branch=feat/codex-w2"), "ctx: {}", ctx);
        assert!(ctx.contains("verify=cargo test"), "ctx: {}", ctx);

        // 2. Scoped verification clears .rs while keeping .py dirty.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "edit",
                "tool_input": {"path": "src/lib.rs"}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "edit",
                "tool_input": {"path": "scripts/check.py"}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.dirty_files, vec!["scripts/check.py"]);
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "Bash",
                "tool_input": {"command": "pytest"},
                "tool_response": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert!(store.load(sid).0.dirty_files.is_empty());

        // 3. update_steps + swarm @verifier bridge into state.pr.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "update_steps",
                "tool_input": {
                    "steps": [
                        {"title": "Code", "status": "done"},
                        {"title": "Verify", "status": "in_progress"}
                    ]
                }
            }),
            Some(&state_dir),
        );
        let ss = dispatch_codex_hook(
            "SessionStart",
            &json!({"session_id": sid, "cwd": ws.clone()}),
            Some(&state_dir),
        );
        let ss_ctx = ss["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ss_ctx.contains("steps=1/2"), "ss_ctx: {}", ss_ctx);

        // Repeated Stop blocker records compound_notes.
        let s1 = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "cwd": ws.clone()}),
            Some(&state_dir),
        );
        assert_eq!(s1["decision"], "block");
        assert!(s1["reason"]
            .as_str()
            .unwrap()
            .contains("1 unfinished step(s) in update_steps"));
        let s2 = dispatch_codex_hook(
            "Stop",
            &json!({"session_id": sid, "cwd": ws.clone()}),
            Some(&state_dir),
        );
        assert_eq!(s2["decision"], "block");
        assert_eq!(store.load(sid).0.compound_notes.len(), 1);

        // Complete steps + @verifier PASS bridges into state.pr -> Stop passes.
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "update_steps",
                "tool_input": {"steps": [{"title": "Code", "status": "done"}, {"title": "Verify", "status": "done"}]}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "swarm",
                "tool_input": {"action": "add", "name": "verifier", "brief": "audit"}
            }),
            Some(&state_dir),
        );
        dispatch_codex_hook(
            "PostToolUse",
            &json!({
                "session_id": sid,
                "cwd": ws.clone(),
                "tool_name": "read_board",
                "tool_input": {},
                "tool_response": {
                    "messages": [{"seq": 1, "from": "verifier", "text": "@coordinator [done] VERDICT: PASS"}]
                }
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(sid).0.pr.review_status, "approved");
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "cwd": ws.clone()}),
                Some(&state_dir),
            ),
            json!({})
        );

        // 4. Guard 4 harness notification immunity on stale dirty files.
        let (mut st_h, _) = store.load(sid);
        st_h.dirty_files = vec!["src/stale.rs".to_string()];
        store.save(&mut st_h).unwrap();
        dispatch_codex_hook(
            "UserPromptSubmit",
            &json!({
                "session_id": sid,
                "turn_id": "t-harness",
                "cwd": ws.clone(),
                "prompt": "Update on pull request #40 (https://github.com/acme/demo/pull/40):\nNew comment."
            }),
            Some(&state_dir),
        );
        assert!(store.load(sid).0.turn_is_harness_notification);
        assert_eq!(
            dispatch_codex_hook(
                "Stop",
                &json!({"session_id": sid, "cwd": ws}),
                Some(&state_dir),
            ),
            json!({})
        );
    }
}
