//! Strict Antigravity protojson lifecycle hook handlers (compile-time schema safety).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use crate::classifier::{
    classify_effective_prompt, extract_effective_user_prompt, Classification,
};
use crate::config::{load_project_config, ProjectConfig};
use crate::github::{
    apply_issue_event, detect_issue_tool_call, discover_github_templates, evaluate_issue_gate,
};
use crate::metrics::{MetricEvent, MetricsStore};
use crate::plan::load_plan_summary;
use crate::pr::{apply_pr_event, detect_pr_or_review_tool_call, evaluate_pr_gate, PrGateConfig};
use crate::quality::{scan_files_for_issues, QualityOptions};
use crate::state::{
    fingerprint_turn_input, is_turn_debounced, normalize_turn_input, record_turn_debounce,
    truncate_chars, BoulderState, BoulderStore, LoadStatus, DEFAULT_MAX_CONTINUATIONS,
};
use crate::swarm::{
    apply_swarm_event_with_workspaces, clear_stop_blocker_progress, detect_swarm_tool_call,
    evaluate_swarm_gate, record_stop_blocker_progress,
};
use std::fs;
use std::path::PathBuf;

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

fn ends_with_continuation_op(buf: &str) -> bool {
    let trimmed = buf.trim_end();
    trimmed.ends_with("&&") || trimmed.ends_with("||") || (trimmed.ends_with('|') && !trimmed.ends_with("||"))
}

fn split_top_level_clauses(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut clauses = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut at_comment_start = true;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                if paren_depth > 0 || brace_depth > 0 || ends_with_continuation_op(&buf) {
                    buf.push(' ');
                } else {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        clauses.push(trimmed.to_string());
                    }
                    buf.clear();
                }
                at_comment_start = true;
            }
            i += 1;
            continue;
        }
        if !in_single && ch == '\\' {
            // Shell line continuation (`\<LF>` or `\<CR><LF>`) outside single quotes.
            if chars.get(i + 1) == Some(&'\n') {
                i += 2;
                continue;
            }
            if chars.get(i + 1) == Some(&'\r') && chars.get(i + 2) == Some(&'\n') {
                i += 3;
                continue;
            }
            buf.push(ch);
            if let Some(next) = chars.get(i + 1) {
                buf.push(*next);
                i += 2;
            } else {
                i += 1;
            }
            at_comment_start = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            at_comment_start = false;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            at_comment_start = false;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && at_comment_start {
                in_comment = true;
                i += 1;
                continue;
            }
            if ch == '(' {
                paren_depth += 1;
                buf.push(ch);
                at_comment_start = true;
                i += 1;
                continue;
            }
            if ch == ')' {
                paren_depth = paren_depth.saturating_sub(1);
                buf.push(ch);
                at_comment_start = false;
                i += 1;
                continue;
            }
            if ch == '{'
                && at_comment_start
                && i.checked_sub(1).and_then(|idx| chars.get(idx)) != Some(&'$')
                && matches!(chars.get(i + 1), Some(c) if c.is_whitespace() || *c == ';' || *c == '\n')
            {
                brace_depth += 1;
                buf.push(ch);
                at_comment_start = true;
                i += 1;
                continue;
            }
            if ch == '}'
                && brace_depth > 0
                && at_comment_start
                && matches!(chars.get(i + 1), None | Some(';' | '\n' | ')' | '|' | '&' | ' ' | '\t'))
            {
                brace_depth -= 1;
                buf.push(ch);
                at_comment_start = false;
                i += 1;
                continue;
            }
            if ch == ';' || ch == '\n' {
                if paren_depth > 0 || brace_depth > 0 {
                    buf.push(ch);
                    at_comment_start = true;
                    i += 1;
                    continue;
                }
                if ch == '\n' && ends_with_continuation_op(&buf) {
                    buf.push(' ');
                    at_comment_start = true;
                    i += 1;
                    continue;
                }
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    clauses.push(trimmed.to_string());
                }
                buf.clear();
                at_comment_start = true;
                i += 1;
                continue;
            }
        }
        buf.push(ch);
        at_comment_start =
            !in_single && !in_double && (ch.is_whitespace() || ch == '&' || ch == '|' || ch == '(');
        i += 1;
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

fn has_compound_or_subst_syntax(segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if !in_single && ch == '\\' {
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && (ch == '`' || (ch == '$' && chars.get(i + 1) == Some(&'('))) {
            return true;
        }
        if !in_single && !in_double && matches!(ch, '(' | ')' | '{' | '}') {
            return true;
        }
        i += 1;
    }
    false
}

fn tokenize_unquote_shell(segment: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_token = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if !in_single && ch == '\\' {
            if let Some(next) = chars.get(i + 1) {
                if !in_double || matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                    buf.push(*next);
                } else {
                    buf.push('\\');
                    buf.push(*next);
                }
                in_token = true;
                i += 2;
                continue;
            }
            return None;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            in_token = true;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_token = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut buf));
                in_token = false;
            }
            i += 1;
            continue;
        }
        buf.push(ch);
        in_token = true;
        i += 1;
    }
    if in_single || in_double {
        return None;
    }
    if in_token {
        tokens.push(buf);
    }
    Some(tokens)
}

fn clause_mentions_pipefail_off(clause: &str) -> bool {
    clause.contains("+o") && clause.contains("pipefail")
}

/// Parse a standalone `set` builtin command for valid Bash `pipefail` toggles.
/// Returns `Some(true)` ONLY for `-o pipefail` or `-<letters>o pipefail` (separate token),
/// `Some(false)` for `+o pipefail` / `+<letters>o pipefail` (including quoted/escaped `"pipefail"`),
/// or `None` for invalid Bash bundles (`-opipefail`, `-eopipefail`), compound constructs, or unrelated commands.
fn parse_set_pipefail_toggle(segment: &str) -> Option<bool> {
    if has_compound_or_subst_syntax(segment) {
        return None;
    }
    let trimmed = segment.trim_start();
    if let Some(first_word) = trimmed.split_whitespace().next() {
        if matches!(
            first_word,
            "if" | "elif" | "else" | "then" | "while" | "until" | "for" | "case"
        ) {
            return None;
        }
    }
    let tokens = tokenize_unquote_shell(segment)?;
    if tokens.first().map(|s| s.as_str()) != Some("set") {
        return None;
    }
    let mut result: Option<bool> = None;
    let mut i = 1usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "--" {
            break;
        }
        if tok == "-o" || tok == "+o" {
            let enable = tok.starts_with('-');
            if let Some(opt) = tokens.get(i + 1) {
                if opt == "pipefail" {
                    result = Some(enable);
                }
                i += 2;
                continue;
            }
            break;
        }
        if (tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1)
            || (tok.starts_with('+') && !tok.starts_with("++") && tok.len() > 1)
        {
            let enable = tok.starts_with('-');
            let flags = &tok[1..];
            if flags.ends_with('o') && flags[..flags.len() - 1].bytes().all(|b| b.is_ascii_alphabetic()) {
                if let Some(opt) = tokens.get(i + 1) {
                    if opt == "pipefail" {
                        result = Some(enable);
                    }
                    i += 2;
                    continue;
                }
                break;
            }
            if flags.contains('o') {
                // Reject invalid Bash syntax like `-opipefail` / `-eopipefail`.
                return None;
            }
            i += 1;
            continue;
        }
        break;
    }
    result
}

/// Split a single clause on top-level `&&`, keeping single `|` inside elements
/// while rejecting `||`, standalone background `&` (except redirections), and empty/dangling `&&`.
fn split_and_elements_keeping_pipes(clause: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = clause.chars().collect();
    let mut elements = Vec::new();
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
            if ch == '|' && chars.get(i + 1).copied() == Some('|') {
                return None;
            }
            if ch == '&' {
                if chars.get(i + 1).copied() == Some('&') {
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    elements.push(trimmed.to_string());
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
        elements.push(trimmed.to_string());
    }
    if elements.is_empty() {
        return None;
    }
    Some(elements)
}

/// Split an element on top-level single `|` (quote/escape-aware).
fn split_top_level_pipe_stages(element: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = element.chars().collect();
    let mut stages = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut saw_pipe = false;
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
        if !in_single && !in_double && ch == '|' {
            if chars.get(i + 1).copied() == Some('|') {
                return None;
            }
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                return None;
            }
            stages.push(trimmed.to_string());
            buf.clear();
            saw_pipe = true;
            i += 1;
            continue;
        }
        buf.push(ch);
        i += 1;
    }

    let trimmed = buf.trim();
    if trimmed.is_empty() {
        if saw_pipe {
            return None;
        }
    } else {
        stages.push(trimmed.to_string());
    }
    if stages.is_empty() {
        return None;
    }
    Some(stages)
}

/// `#`-comment-aware POSIX shell parser for verification commands.
/// Behaves like `final_clause_safe_and_segments`, except it permits `|` pipelines
/// **only** while an unconditional `set -o pipefail` (or `-euo pipefail`, `-eo pipefail`,
/// `-e -o pipefail`, etc.) is active and not later disabled by `set +o pipefail`.
/// Rejects `||`, unguarded `|`, standalone `&` (still allows `2>&1`, `&>`, `<&`),
/// leading `!`, dangling `&&`, empty pipeline stages, and `#`-commented tails.
pub fn final_clause_verification_segments(cmd: &str) -> Option<Vec<String>> {
    let clauses = split_top_level_clauses(cmd);
    let (final_clause, prior_clauses) = clauses.split_last()?;

    let mut pipefail = false;
    for clause in prior_clauses {
        if has_compound_or_subst_syntax(clause) {
            if clause_mentions_pipefail_off(clause) {
                pipefail = false;
            }
            continue;
        }
        if let Some(elems) = split_and_elements_keeping_pipes(clause) {
            let mut still_leading_set = true;
            for elem in elems {
                let Some(stages) = split_top_level_pipe_stages(&elem) else {
                    still_leading_set = false;
                    if clause_mentions_pipefail_off(&elem) {
                        pipefail = false;
                    }
                    continue;
                };
                if stages.len() == 1 {
                    if let Some(toggle) = parse_set_pipefail_toggle(&stages[0]) {
                        if !toggle {
                            pipefail = false;
                        } else if still_leading_set {
                            pipefail = true;
                        }
                    } else {
                        if clause_mentions_pipefail_off(&stages[0]) {
                            pipefail = false;
                        }
                        still_leading_set = false;
                    }
                } else {
                    still_leading_set = false;
                    if stages.iter().any(|st| {
                        parse_set_pipefail_toggle(st) == Some(false)
                            || clause_mentions_pipefail_off(st)
                    }) {
                        pipefail = false;
                    }
                }
            }
        } else if clause_mentions_pipefail_off(clause) {
            pipefail = false;
        }
    }

    let elements = split_and_elements_keeping_pipes(final_clause)?;
    let mut segments = Vec::new();
    for elem in elements {
        let stages = split_top_level_pipe_stages(&elem)?;
        if stages.len() == 1 {
            let stage = &stages[0];
            if stage.trim_start().starts_with('!') {
                return None;
            }
            if let Some(toggle) = parse_set_pipefail_toggle(stage) {
                pipefail = toggle;
            } else if has_compound_or_subst_syntax(stage) && clause_mentions_pipefail_off(stage) {
                pipefail = false;
            }
            segments.push(stage.clone());
        } else {
            if !pipefail {
                return None;
            }
            for stage in stages {
                if stage.trim().is_empty() || stage.trim_start().starts_with('!') {
                    return None;
                }
                segments.push(stage);
            }
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments)
}

/// Only accept commands whose final `;`/`\n` clause guarantees every `&&`-chained
/// verification segment (or `pipefail`-guarded pipeline) actually ran and succeeded.
fn final_clause_guarantees_verification(cmd: &str) -> bool {
    final_clause_verification_segments(cmd)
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
    let Some(tokens) = tokenize_unquote_shell(segment) else {
        return false;
    };
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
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
    if idx >= tokens.len() {
        return false;
    }
    let bin = cmd_basename(&tokens[idx]);
    let rest: Vec<String> = tokens[idx + 1..]
        .iter()
        .map(|t| t.to_ascii_lowercase())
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
    format!("{}:{}", step_tag, fingerprint_turn_input(last_user_input))
}

pub(crate) fn resolve_workspace_path(
    raw: &str,
    workspace_paths: &[String],
    cwd: Option<&str>,
) -> PathBuf {
    let trimmed = raw.trim();
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let base = workspace_paths
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .or_else(|| cwd.map(str::trim).filter(|s| !s.is_empty()));
    match base {
        Some(b) => Path::new(b).join(p),
        None => p.to_path_buf(),
    }
}

pub(crate) fn effective_workspace_list(workspace_paths: &[String], cwd: Option<&str>) -> Vec<String> {
    let non_empty: Vec<String> = workspace_paths
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if !non_empty.is_empty() {
        return non_empty;
    }
    if let Some(c) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        return vec![c.to_string()];
    }
    Vec::new()
}

pub(crate) fn resolve_plan_path_within_workspaces(
    raw: &str,
    workspace_paths: &[String],
    cwd: Option<&str>,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let roots: Vec<PathBuf> = effective_workspace_list(workspace_paths, cwd)
        .into_iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();
    if roots.is_empty() {
        return None;
    }
    let candidate = resolve_workspace_path(trimmed, workspace_paths, cwd);
    let canon_target = fs::canonicalize(&candidate).ok()?;
    if roots.iter().any(|root| canon_target.starts_with(root)) {
        Some(canon_target)
    } else {
        None
    }
}

pub(crate) fn format_session_summary(
    state: &BoulderState,
    workspace_paths: &[String],
    cwd: Option<&str>,
) -> String {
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
    if !state.plan_file.trim().is_empty() {
        if let Some(plan_path) =
            resolve_plan_path_within_workspaces(&state.plan_file, workspace_paths, cwd)
        {
            if let Some(summary) = load_plan_summary(&plan_path) {
                parts.push(format!("plan={}/{}", summary.done, summary.total));
            }
        }
    }
    if !state.issues.linked.is_empty() {
        parts.push(format!("issues={}", state.issues.linked.len()));
    }
    if let Some(swarm_part) = state.swarm.format_summary_part() {
        parts.push(swarm_part);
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

pub(crate) fn collect_extra_stop_reasons(
    state: &BoulderState,
    cfg: &ProjectConfig,
    workspace_paths: &[String],
    cwd: Option<&str>,
    allow_async_wait: bool,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !state.plan_file.trim().is_empty() {
        if let Some(plan_path) =
            resolve_plan_path_within_workspaces(&state.plan_file, workspace_paths, cwd)
        {
            if let Some(summary) = load_plan_summary(&plan_path) {
                if summary.pending > 0 {
                    let first_text = summary
                        .pending_items
                        .first()
                        .map(|item| item.text.as_str())
                        .unwrap_or("checkbox");
                    reasons.push(format!(
                        "{} unchecked plan item(s) remain in {} (next: {})",
                        summary.pending,
                        truncate_chars(&state.plan_file, 60),
                        truncate_chars(first_text, 80)
                    ));
                }
            }
        }
    }
    if !cfg.disable_quality_guard && !state.edited_this_turn.is_empty() {
        let scan_paths: Vec<String> = state
            .edited_this_turn
            .iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| {
                resolve_workspace_path(p, workspace_paths, cwd)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let findings = scan_files_for_issues(
            &scan_paths,
            QualityOptions {
                check_comment_slop: cfg.check_comment_slop,
            },
        );
        if let Some(first) = findings.first() {
            reasons.push(format!(
                "{} quality issue(s) in edited files (first: {}:{} [{}] {})",
                findings.len(),
                truncate_chars(&first.path, 60),
                first.line,
                first.kind,
                truncate_chars(&first.snippet, 60)
            ));
        }
    }
    if let Some(issue_reason) = evaluate_issue_gate(&state.issues, cfg.require_issue_link) {
        reasons.push(issue_reason);
    }
    reasons.extend(evaluate_swarm_gate(
        &state.swarm,
        cfg.require_swarm_verifier,
        allow_async_wait,
    ));
    reasons
}

pub(crate) fn format_dirty_files_reason(dirty_files: &[&str], last_verification_ok: Option<bool>) -> String {
    let mut preview = dirty_files
        .iter()
        .take(3)
        .copied()
        .collect::<Vec<&str>>()
        .join(", ");
    if dirty_files.len() > 3 {
        preview.push_str(&format!(" (+{} more)", dirty_files.len() - 3));
    }
    if last_verification_ok == Some(false) {
        format!(
            "last verification failed; dirty files unverified: {} (run verification directly or with 'set -o pipefail')",
            preview
        )
    } else {
        format!(
            "unverified edited files: {} (run verification directly or with 'set -o pipefail')",
            preview
        )
    }
}

fn build_pre_invocation_directive(c: &Classification, plan: &crate::routing::ResolvedRouting) -> String {
    crate::routing::format_antigravity_directive(c, plan)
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
    let has_plan = !state.plan_file.trim().is_empty();
    let has_issues = !state.issues.linked.is_empty();
    let has_swarm = state.swarm.has_activity();
    if !(state.active || has_dirty || has_pending || has_plan || has_issues || has_swarm) {
        return json!({});
    }
    let payload_ws = extract_workspace_paths(payload);
    let effective_ws = if payload_ws.is_empty() {
        state.workspace_paths.as_slice()
    } else {
        payload_ws.as_slice()
    };
    let out = SessionStartOutput {
        inject_steps: Some(vec![system_message_step(format_session_summary(
            &state,
            effective_ws,
            extract_cwd(payload),
        ))]),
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
    let effective_input = extract_effective_user_prompt(last_user_input);
    if effective_input.is_empty() {
        return json!({});
    }

    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    if (!payload_ws.is_empty() || payload_cwd.is_some())
        && load_project_config(&payload_ws, payload_cwd).disabled
    {
        return json!({});
    }

    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let turn_key = make_turn_key(payload, &effective_input);

    let store = BoulderStore::new(state_dir);
    let (classification, paused, effective_ws, cfg) = {
        let Some(_lock) = store.lock_for(cid) else {
            return json!({});
        };
        let (mut state, status) = store.load(cid);
        if status == LoadStatus::Corrupt {
            return json!({});
        }
        let eff_ws = if !payload_ws.is_empty() {
            payload_ws.clone()
        } else {
            effective_workspace_list(&state.workspace_paths, payload_cwd)
        };
        let cfg = load_project_config(&eff_ws, payload_cwd);
        if cfg.disabled {
            return json!({});
        }

        // Stop-hook continuation re-entry: preserve continuation_count and do not re-inject.
        if state.pending_continuation && state.matches_turn_input(&effective_input) {
            state.pending_continuation = false;
            let _ = store.save(&mut state);
            return json!({});
        }

        if is_turn_debounced(artifact_dir, cid, &turn_key, state_dir) {
            return json!({});
        }

        let classification = classify_effective_prompt(&effective_input);
        state.continuation_count = 0;
        state.pending_continuation = false;
        state.edited_this_turn.clear();
        state.active_blockers.clear();
        clear_stop_blocker_progress(&mut state.swarm);
        state.last_user_input = normalize_turn_input(&effective_input);
        state.last_user_input_hash = fingerprint_turn_input(&effective_input);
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
                state.goal = truncate_chars(effective_input.trim(), 200);
            }
            should_save = true;
        }

        if should_save {
            let _ = store.save(&mut state);
        }
        (classification, state.paused, eff_ws, cfg)
    };

    record_turn_debounce(artifact_dir, cid, &turn_key, state_dir);

    let metrics = MetricsStore::new(state_dir);
    if classification.read_only || paused {
        metrics.record(MetricEvent::PreInvocation);
        return json!({});
    }
    let template_hint = if cfg.inject_github_templates && !effective_ws.is_empty() {
        discover_github_templates(&effective_ws).format_directive_hint()
    } else {
        None
    };
    let directive = if classification.intent == "single" {
        template_hint
    } else {
        let routing_plan = crate::routing::resolve_routing(
            &classification.category,
            &effective_input,
            &cfg.routing,
            state_dir,
        );
        let mut text = build_pre_invocation_directive(&classification, &routing_plan);
        if let Some(hint) = template_hint {
            text.push(' ');
            text.push_str(&hint);
        }
        Some(text)
    };
    let Some(message) = directive else {
        metrics.record(MetricEvent::PreInvocation);
        return json!({});
    };

    metrics.record_many(&[MetricEvent::PreInvocation, MetricEvent::PreInvocationInjected]);
    let out = PreInvocationOutput {
        inject_steps: Some(vec![system_message_step(message)]),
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
                let last_input = payload
                    .get("lastUserInput")
                    .and_then(|v| v.as_str())
                    .map(extract_effective_user_prompt);
                let (_, edit_status) =
                    store.record_edit_with_input(cid, &paths, ws_opt, last_input.as_deref());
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
    let raw_args = tool_call.get("args");
    let _ = crate::routing::maybe_update_catalog_from_tool_call(
        tool_name,
        raw_args,
        tool_response,
        has_error,
        state_dir,
    );
    let pr_event = detect_pr_or_review_tool_call(tool_name, args, tool_response, has_error);
    let issue_event = detect_issue_tool_call(tool_name, raw_args, tool_response, has_error);
    let swarm_event = detect_swarm_tool_call(tool_name, raw_args, tool_response, has_error);
    if pr_event.is_some() || issue_event.is_some() || swarm_event.is_some() {
        if let Some(_lock) = store.lock_for(cid) {
            let (mut state, status) = store.load(cid);
            if status != LoadStatus::Corrupt {
                if let Some(ev) = pr_event {
                    apply_pr_event(&mut state.pr, &ev);
                }
                if let Some(ev) = issue_event {
                    apply_issue_event(&mut state.issues, ev);
                }
                if let Some(ev) = swarm_event {
                    let eff_ws = if payload_ws.is_empty() {
                        state.workspace_paths.as_slice()
                    } else {
                        payload_ws.as_slice()
                    };
                    apply_swarm_event_with_workspaces(&mut state.swarm, ev, eff_ws, payload_cwd);
                }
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
    if (!payload_ws.is_empty() || payload_cwd.is_some())
        && load_project_config(&payload_ws, payload_cwd).disabled
    {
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
    if !dirty_files.is_empty() {
        reasons.push(format_dirty_files_reason(
            &dirty_files,
            state.last_verification_ok,
        ));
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
    let effective_ws = if payload_ws.is_empty() {
        state.workspace_paths.as_slice()
    } else {
        payload_ws.as_slice()
    };
    reasons.extend(collect_extra_stop_reasons(
        &state,
        &cfg,
        effective_ws,
        payload_cwd,
        background_running,
    ));
    if cfg.require_peer_review || cfg.require_pr_merged {
        let pr_cfg = PrGateConfig {
            require_peer_review: cfg.require_peer_review,
            require_pr_merged: cfg.require_pr_merged,
        };
        reasons.extend(evaluate_pr_gate(&state.pr, &pr_cfg));
    }
    // Async-wait awareness: allow Turn 1 to park on swarm_wait / async delegates
    // when no local edits, pending items, or gate blockers remain.
    if background_running && !(state.swarm.has_in_flight_async() && reasons.is_empty()) {
        reasons.insert(0, "background task is still running (fullyIdle=false)".to_string());
    }

    if reasons.is_empty() {
        let had_blockers = !state.active_blockers.is_empty()
            || !state.swarm.last_blocker_fingerprint.is_empty()
            || state.swarm.blocker_repeat_count > 0;
        if had_blockers {
            state.active_blockers.clear();
            clear_stop_blocker_progress(&mut state.swarm);
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record(MetricEvent::StopTotal);
        return json!({});
    }

    if !state.swarm.overlap_warnings.is_empty() {
        reasons.push(format!(
            "ownership overlap warning: {}",
            truncate_chars(&state.swarm.overlap_warnings.join(", "), 160)
        ));
    }
    let escalation_hint = record_stop_blocker_progress(&mut state.swarm, &reasons);
    let next_count = effective + 1;
    state.continuation_count = next_count;
    state.pending_continuation = true;
    state.active_blockers = reasons.clone();
    if let Some(esc) = escalation_hint {
        reasons.push(esc);
    }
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
    fn verification_pipefail_parser_edge_cases() {
        for ok in [
            "set -o pipefail; cargo test 2>&1 | tail -5",
            "set -euo pipefail && pytest | head -n 5",
            "set -eo pipefail; cd repo && cargo test | tail -n 20",
            "set -e -o pipefail; python3 -m unittest 2>&1 | cat",
            "set -o errexit -o pipefail; cargo clippy | tail -5",
            "set -o pipefail; echo \"a || b\" && cargo test | tail -5",
            "set -o \\pipefail; cargo test | tail -5",
        ] {
            assert!(
                final_clause_verification_segments(ok).is_some(),
                "expected accepted: {}",
                ok
            );
            assert!(
                final_clause_guarantees_verification(ok),
                "expected verification match: {}",
                ok
            );
        }

        for rejected in [
            "cargo test | tail -5",
            "set -eopipefail; cargo test | tail -5",
            "set -opipefail; cargo test | tail -5",
            "( true; set -o pipefail; true ); cargo test | cat",
            "{ true; set -o pipefail; }; cargo test | cat",
            "set -o pipefail; set +o \"pipefail\"; cargo test | cat",
            "set -o pipefail; set +o 'pipefail'; cargo test | cat",
            "set -o pipefail; set +o pipefail; cargo test | tail -5",
            "set -o pipefail && set +o pipefail && cargo test | tail -5",
            "set -o pipefail && cargo test || true",
            "set -o pipefail; cargo test |",
            "set -o pipefail; ! cargo test | tail -5",
            "set -o pipefail; cargo test | ! tail -5",
            "set -o pipefail; cargo test &",
            "true || set -o pipefail; cargo test | tail -5",
            "true ||\ncargo test",
            "true || # note\ncargo test",
            "set -- -o pipefail; cargo test | tail -5",
            "echo set -o pipefail; cargo test | tail -5",
            "set -o pipefail +o pipefail; cargo test | tail -5",
            "set -o pipefail; cargo test | tail -5; echo done",
        ] {
            assert!(
                !final_clause_guarantees_verification(rejected),
                "expected rejected verification: {}",
                rejected
            );
        }
        assert!(parse_set_pipefail_toggle("set -eopipefail").is_none());
        assert!(parse_set_pipefail_toggle("set -opipefail").is_none());
        assert!(parse_set_pipefail_toggle("set +o \"pipefail\"").is_some());
        assert_eq!(parse_set_pipefail_toggle("set +o \"pipefail\""), Some(false));
        assert!(final_clause_safe_and_segments("true ||\ncargo test").is_none());
        assert!(final_clause_safe_and_segments("true || # note\ncargo test").is_none());
        assert!(final_clause_safe_and_segments("true ||\ngh issue edit 1").is_none());
        assert!(final_clause_safe_and_segments("false &&\\\ncargo test").is_some());
        // Strict helper used by PR/GitHub MUST keep rejecting pipelines even with pipefail.
        assert!(final_clause_safe_and_segments("set -o pipefail; cargo test | tail -5").is_none());
        // `# ;` commented tail remains rejected even with pipefail active.
        assert!(!final_clause_guarantees_verification(
            "set -o pipefail; true # ; cargo test"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn plan_path_symlink_outside_workspace_is_skipped() {
        let td = TestDir::new("plan-sym");
        let ws = td.0.join("ws");
        let outside = td.0.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("PLAN.md");
        fs::write(&secret, "- [ ] secret\n").unwrap();
        std::os::unix::fs::symlink(&secret, ws.join("PLAN.md")).unwrap();

        let ws_vec = vec![ws.to_string_lossy().into_owned()];
        assert!(resolve_plan_path_within_workspaces("PLAN.md", &ws_vec, None).is_none());
        assert!(resolve_plan_path_within_workspaces("../outside/PLAN.md", &ws_vec, None).is_none());
    }

    #[test]
    fn long_prompt_fingerprint_reentry_and_prefix_collision() {
        let td = TestDir::new("fp");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("art");
        let store = BoulderStore::new(Some(&state_dir));
        let prefix = "a".repeat(600);
        let prompt_a = format!("{} first ending", prefix);
        let prompt_b = format!("{} second ending", prefix);

        store.record_edit_with_input(
            "c-fp",
            &["src/lib.rs".to_string()],
            None,
            Some(&prompt_a),
        );
        let (mut st, _) = store.load("c-fp");
        st.continuation_count = 2;
        st.pending_continuation = true;
        store.save(&mut st).unwrap();

        // Exact >600-char continuation re-entry preserves continuation_count.
        assert_eq!(
            handle_pre_invocation(
                &json!({
                    "conversationId": "c-fp",
                    "artifactDirectoryPath": art_dir.to_str().unwrap(),
                    "invocationNum": 0,
                    "initialNumSteps": 10,
                    "lastUserInput": prompt_a
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        assert_eq!(store.load("c-fp").0.continuation_count, 2);

        // Different >600-char prompt sharing the first 600 chars resets turn!
        let (mut st2, _) = store.load("c-fp");
        st2.pending_continuation = true;
        store.save(&mut st2).unwrap();
        handle_pre_invocation(
            &json!({
                "conversationId": "c-fp",
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "invocationNum": 0,
                "initialNumSteps": 12,
                "lastUserInput": prompt_b
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load("c-fp").0.continuation_count, 0);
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

    #[test]
    fn quoted_env_assignments_recognized_as_verification() {
        assert!(final_clause_guarantees_verification(
            r#"RUSTFLAGS="-D warnings" cargo test --quiet"#
        ));
        assert!(final_clause_guarantees_verification(
            r#"CFLAGS="-O2 -g" make test"#
        ));
        assert!(final_clause_guarantees_verification(
            r#"FOO="a b" python3 -m unittest"#
        ));
        assert!(!final_clause_guarantees_verification(
            r#"RUSTFLAGS="-D warnings cargo test"#
        ));
    }

    #[test]
    fn dynamic_routing_modes_catalog_and_overrides() {
        let td = TestDir::new("dyn-routing");
        let state_dir = td.0.join("state");

        // 1. Default config preserves Gemini-only lineup with zero web2api/DeepSeek/delegate_task.
        let default_ov = crate::routing::RoutingOverride::default();
        for cat in ["quick", "research", "ops", "visual", "deep"] {
            let plan = crate::routing::resolve_routing_with_options(
                cat,
                "구현해줘",
                &default_ov,
                Some(&state_dir),
                None,
                false,
            );
            assert_eq!(plan.mode, crate::routing::EffectiveMode::Gemini);
            for intent in ["auto_swarm", "ultrawork", "boulder"] {
                let c = Classification {
                    intent: intent.to_string(),
                    category: cat.to_string(),
                    read_only: false,
                    should_swarm: intent != "boulder",
                    should_boulder: true,
                    ultrawork: intent == "ultrawork",
                    estimated_slices: if intent == "boulder" { 1 } else { 3 },
                    signals: vec![],
                    confidence: 0.9,
                };
                let msg = build_pre_invocation_directive(&c, &plan);
                assert!(msg.contains("Gemini-only"), "{}/{}: {}", cat, intent, msg);
                assert!(msg.contains(&plan.gemini.verifier), "{}/{}: {}", cat, intent, msg);
                for forbidden in [
                    "gemini-4-carbon-high",
                    "Codex",
                    "codex",
                    "Claude",
                    "claude",
                    "delegate_task",
                    "deepseek",
                    "web2api",
                    "opencode",
                    "agy-fast",
                ] {
                    assert!(
                        !msg.to_ascii_lowercase().contains(&forbidden.to_ascii_lowercase()),
                        "{}/{} leaked '{}': {}",
                        cat,
                        intent,
                        forbidden,
                        msg
                    );
                }
            }
        }

        // 2. Explicit hybrid mode with cold cache emits dynamic discovery hint (zero hardcoded version / web2api).
        let mut hybrid_ov = crate::routing::RoutingOverride::default();
        hybrid_ov.mode = Some("hybrid".to_string());
        let cold_plan = crate::routing::resolve_routing_with_options(
            "deep",
            "1. src/a.rs\n2. src/b.rs\n구현해줘",
            &hybrid_ov,
            Some(&state_dir),
            None,
            false,
        );
        assert_eq!(cold_plan.mode, crate::routing::EffectiveMode::Hybrid);
        assert_eq!(cold_plan.deepseek.source, "discover");
        let deep_cls = Classification {
            intent: "auto_swarm".to_string(),
            category: "deep".to_string(),
            read_only: false,
            should_swarm: true,
            should_boulder: true,
            ultrawork: false,
            estimated_slices: 2,
            signals: vec![],
            confidence: 0.9,
        };
        let cold_msg = build_pre_invocation_directive(&deep_cls, &cold_plan);
        assert!(cold_msg.contains("route=swarm+delegate_task"), "{}", cold_msg);
        assert!(cold_msg.contains("orchestrator_capabilities(search:'deepseek')"), "{}", cold_msg);
        assert!(!cold_msg.contains("deepseek-v4"), "must not hardcode stale version: {}", cold_msg);
        assert!(!cold_msg.to_ascii_lowercase().contains("web2api"), "{}", cold_msg);
        assert!(!cold_msg.contains("Codex") && !cold_msg.contains("Claude"), "{}", cold_msg);

        // 3. Cached catalog dynamically resolves newest DeepSeek versions in hybrid mode without web2api.
        let store = crate::routing::CatalogStore::new(Some(&state_dir));
        let mut cat = crate::routing::ModelCatalog::default();
        crate::routing::merge_catalog_providers(
            &mut cat,
            vec![crate::routing::DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec![
                    "web2api/gemini-4-neon-thinking".to_string(),
                    "opencode-go/deepseek-v4-pro".to_string(),
                    "opencode-go/deepseek-v5-pro".to_string(),
                    "opencode-go/deepseek-v5.1-flash".to_string(),
                ],
                updated_at: crate::state::now_secs(),
            }],
            false,
        );
        store.save(&cat).unwrap();

        let warm_plan = crate::routing::resolve_routing_with_options(
            "deep",
            "1. src/a.rs\n2. src/b.rs\n구현해줘",
            &hybrid_ov,
            Some(&state_dir),
            None,
            false,
        );
        assert_eq!(warm_plan.deepseek.source, "catalog");
        assert_eq!(
            warm_plan.deepseek.deep_model.as_deref(),
            Some("opencode-go/deepseek-v5-pro")
        );
        assert_eq!(warm_plan.review.provider, "gemini");
        let warm_msg = build_pre_invocation_directive(&deep_cls, &warm_plan);
        assert!(warm_msg.contains("opencode-go/deepseek-v5-pro"), "{}", warm_msg);
        assert!(!warm_msg.to_ascii_lowercase().contains("web2api"), "{}", warm_msg);
        assert!(!warm_msg.contains("Codex") && !warm_msg.contains("Claude"), "{}", warm_msg);

        // 4. Default config with prompt overrides (DeepSeek-first & Gemini-only) and disable switch.
        let ds_plan = crate::routing::resolve_routing_with_options(
            "deep",
            "딥시크로 구현해줘",
            &default_ov,
            Some(&state_dir),
            None,
            false,
        );
        assert_eq!(ds_plan.mode, crate::routing::EffectiveMode::DeepSeek);
        assert_eq!(ds_plan.review.provider, "gemini");
        let ds_msg = build_pre_invocation_directive(&deep_cls, &ds_plan);
        assert!(ds_msg.contains("DeepSeek-first"), "{}", ds_msg);
        assert!(ds_msg.contains("route=delegate_task"), "{}", ds_msg);
        assert!(!ds_msg.to_ascii_lowercase().contains("web2api"), "{}", ds_msg);

        let gem_override = crate::routing::resolve_routing_with_options(
            "deep",
            "제미나이만 써서 수정해줘",
            &default_ov,
            Some(&state_dir),
            None,
            false,
        );
        assert_eq!(gem_override.mode, crate::routing::EffectiveMode::Gemini);

        let mut ds_off = crate::routing::RoutingOverride::default();
        ds_off.deepseek_enabled = Some(false);
        let off_plan = crate::routing::resolve_routing_with_options(
            "deep",
            "딥시크로 구현해줘",
            &ds_off,
            Some(&state_dir),
            None,
            false,
        );
        assert_eq!(off_plan.mode, crate::routing::EffectiveMode::Gemini);
    }
}
