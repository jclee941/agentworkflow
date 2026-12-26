//! Strict Antigravity protojson lifecycle hook handlers (compile-time schema safety).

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
use crate::dup::{
    check_duplicates_against_snapshot, evaluate_duplicate_gate, extract_hash_issue_refs,
    format_duplicate_cold_hint, format_duplicate_directive_hint,
    maybe_update_work_cache_from_tool_call_with_repo, prompt_mentions_issue_or_pr_creation,
    DuplicateGateContext, DuplicateQuery, GithubWorkCacheStore,
};
use crate::github::{
    apply_issue_event, detect_issue_tool_events_with_repo, detect_repo_from_git_config,
    discover_github_templates, evaluate_issue_gate, evaluate_milestone_gate_full,
    format_milestone_cold_hint, format_milestone_directive_hint_with_freshness,
    maybe_update_milestone_cache_from_tool_call_with_repo, today_utc_ymd, IssueToolEvent,
    MilestoneCacheStore, MilestoneGateContext,
};
use crate::metrics::{MetricEvent, MetricsStore};
use crate::plan::load_plan_summary;
use crate::pr::{
    apply_pr_event, detect_pr_or_review_tool_events, evaluate_pr_gate, parse_pr_number,
    PrGateConfig, PrToolEvent, PrTracking,
};
use crate::quality::{scan_files_for_issues, QualityOptions};
use crate::state::{
    fingerprint_turn_input, is_turn_debounced, normalize_turn_input, now_secs,
    record_turn_debounce, truncate_chars, BoulderState, BoulderStore, LoadStatus,
    DEFAULT_MAX_CONTINUATIONS,
};
use crate::swarm::{
    apply_swarm_event_with_workspaces, clear_stop_blocker_progress, detect_swarm_tool_call,
    evaluate_swarm_gate, record_stop_blocker_progress, SwarmToolEvent,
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
pub struct PreToolUseOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_overrides: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overwrite: Option<Value>,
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
    "PreToolUse",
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
        "PreToolUse" => match serde_json::from_value::<PreToolUseOutput>(value.clone()) {
            Ok(out) => {
                if let Some(d) = out.decision.as_deref() {
                    if !matches!(d, "allow" | "deny" | "ask" | "force_ask") {
                        return vec![format!("invalid PreToolUse decision: {:?}", d)];
                    }
                }
                Vec::new()
            }
            Err(e) => vec![format!("PreToolUse schema error: {}", e)],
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

pub const PLAN_TOOL_NAMES: &[&str] = &["update_steps"];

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

pub(crate) fn split_top_level_clauses(cmd: &str) -> Vec<String> {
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

fn clause_mentions_errexit_off(clause: &str) -> bool {
    if clause.contains("+o") && clause.contains("errexit") {
        return true;
    }
    for tok in clause.split_whitespace() {
        let trimmed =
            tok.trim_matches(|c| c == '"' || c == '\'' || c == ';' || c == ')' || c == '}');
        if trimmed.starts_with('+')
            && !trimmed.starts_with("++")
            && trimmed.len() > 1
            && trimmed[1..].bytes().all(|b| b.is_ascii_alphabetic())
            && trimmed[1..].contains('e')
        {
            return true;
        }
    }
    false
}

/// Split a single clause into top-level sub-commands across unquoted `&&`, `||`, `|`,
/// and standalone `&` (preserving quotes, escapes, and `#` comments at word start).
pub(crate) fn split_clause_subcommands(clause: &str) -> Vec<String> {
    let chars: Vec<char> = clause.chars().collect();
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut at_word_start = true;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            buf.push(ch);
            escaped = false;
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '\\' && !in_single {
            buf.push(ch);
            escaped = true;
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            at_word_start = false;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            at_word_start = false;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && at_word_start {
                break;
            }
            if ch == '|' {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
                buf.clear();
                i += if chars.get(i + 1) == Some(&'|') { 2 } else { 1 };
                at_word_start = true;
                continue;
            }
            if ch == '&' {
                if chars.get(i + 1) == Some(&'&') {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                    buf.clear();
                    i += 2;
                    at_word_start = true;
                    continue;
                }
                let prev = if i > 0 { Some(chars[i - 1]) } else { None };
                let next = chars.get(i + 1).copied();
                let is_redir = matches!(prev, Some('>') | Some('<')) || next == Some('>');
                if !is_redir {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                    buf.clear();
                    i += 1;
                    at_word_start = true;
                    continue;
                }
            }
        }
        buf.push(ch);
        at_word_start = !in_single && !in_double && ch.is_whitespace();
        i += 1;
    }

    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

/// Parse a standalone `set` builtin command for valid POSIX/Bash `errexit` toggles.
/// Returns `Some(true)` for `-e`, `-euo`, `-eo`, `-o errexit`, etc.,
/// `Some(false)` for `+e`, `+o errexit`, etc., or `None` for invalid bundles,
/// compound constructs, or unrelated commands.
fn parse_set_errexit_toggle(segment: &str) -> Option<bool> {
    if has_compound_or_subst_syntax(segment) {
        return None;
    }
    let trimmed = segment.trim_start();
    if let Some(first_word) = trimmed.split_whitespace().next() {
        if matches!(
            first_word,
            "if" | "elif"
                | "else"
                | "then"
                | "fi"
                | "while"
                | "until"
                | "for"
                | "do"
                | "done"
                | "case"
                | "esac"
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
                if opt == "errexit" {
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
            if flags.ends_with('o')
                && flags[..flags.len() - 1]
                    .bytes()
                    .all(|b| b.is_ascii_alphabetic())
            {
                if flags[..flags.len() - 1].contains('e') {
                    result = Some(enable);
                }
                if let Some(opt) = tokens.get(i + 1) {
                    if opt == "errexit" {
                        result = Some(enable);
                    }
                    i += 2;
                    continue;
                }
                break;
            }
            if flags.contains('o') {
                return None;
            }
            if flags.bytes().all(|b| b.is_ascii_alphabetic()) {
                if flags.contains('e') {
                    result = Some(enable);
                }
                i += 1;
                continue;
            }
            return None;
        }
        break;
    }
    result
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
/// `-e -o pipefail`, etc.) is active and not later disabled by `set +o pipefail`,
/// and retains prior-clause segments **only** while an unconditional `set -e` / `set -o errexit`
/// is active and the clause has no `||`, `&`, leading `!`, or unguarded `|`.
/// Rejects `||`, unguarded `|`, standalone `&` (still allows `2>&1`, `&>`, `<&`),
/// leading `!`, dangling `&&`, empty pipeline stages, and `#`-commented tails.
pub fn final_clause_verification_segments(cmd: &str) -> Option<Vec<String>> {
    let clauses = split_top_level_clauses(cmd);
    let (final_clause, prior_clauses) = clauses.split_last()?;

    let mut pipefail = false;
    let mut errexit = false;
    let mut cf_depth: usize = 0;
    let mut collected: Vec<String> = Vec::new();

    for clause in prior_clauses {
        let mut saw_cf_keyword = false;
        for sub in split_clause_subcommands(clause) {
            for word in sub.split_whitespace() {
                match word {
                    "if" | "for" | "while" | "until" | "case" => {
                        cf_depth = cf_depth.saturating_add(1);
                        saw_cf_keyword = true;
                    }
                    "fi" | "done" | "esac" => {
                        cf_depth = cf_depth.saturating_sub(1);
                        saw_cf_keyword = true;
                    }
                    "then" | "elif" | "else" | "do" => {
                        saw_cf_keyword = true;
                    }
                    _ => break,
                }
            }
        }
        if saw_cf_keyword {
            if clause_mentions_pipefail_off(clause) {
                pipefail = false;
            }
            if clause_mentions_errexit_off(clause) {
                errexit = false;
            }
            continue;
        }

        if cf_depth > 0 || has_compound_or_subst_syntax(clause) {
            if clause_mentions_pipefail_off(clause) {
                pipefail = false;
            }
            if clause_mentions_errexit_off(clause) {
                errexit = false;
            }
            continue;
        }

        if let Some(elems) = split_and_elements_keeping_pipes(clause) {
            let mut still_leading_set = true;
            let mut clause_valid_for_collect = true;
            let mut clause_segments: Vec<String> = Vec::new();

            for elem in elems {
                let Some(stages) = split_top_level_pipe_stages(&elem) else {
                    still_leading_set = false;
                    clause_valid_for_collect = false;
                    if clause_mentions_pipefail_off(&elem) {
                        pipefail = false;
                    }
                    if clause_mentions_errexit_off(&elem) {
                        errexit = false;
                    }
                    continue;
                };
                if stages.len() == 1 {
                    let stage = &stages[0];
                    if stage.trim_start().starts_with('!') {
                        still_leading_set = false;
                        clause_valid_for_collect = false;
                        if clause_mentions_pipefail_off(stage) {
                            pipefail = false;
                        }
                        if clause_mentions_errexit_off(stage) {
                            errexit = false;
                        }
                        continue;
                    }
                    let pf_toggle = parse_set_pipefail_toggle(stage);
                    let er_toggle = parse_set_errexit_toggle(stage);
                    if pf_toggle.is_some() || er_toggle.is_some() {
                        if let Some(pf) = pf_toggle {
                            if !pf {
                                pipefail = false;
                            } else if still_leading_set {
                                pipefail = true;
                            }
                        }
                        if let Some(er) = er_toggle {
                            if !er {
                                errexit = false;
                            } else if still_leading_set {
                                errexit = true;
                            }
                        }
                        if pf_toggle == Some(false) || er_toggle == Some(false) {
                            still_leading_set = false;
                        }
                    } else {
                        if clause_mentions_pipefail_off(stage) {
                            pipefail = false;
                        }
                        if clause_mentions_errexit_off(stage) {
                            errexit = false;
                        }
                        still_leading_set = false;
                        if errexit && clause_valid_for_collect {
                            clause_segments.push(stage.clone());
                        }
                    }
                } else {
                    still_leading_set = false;
                    if stages.iter().any(|st| {
                        parse_set_pipefail_toggle(st) == Some(false)
                            || clause_mentions_pipefail_off(st)
                    }) {
                        pipefail = false;
                    }
                    if stages.iter().any(|st| {
                        parse_set_errexit_toggle(st) == Some(false)
                            || clause_mentions_errexit_off(st)
                    }) {
                        errexit = false;
                    }
                    if !pipefail
                        || stages
                            .iter()
                            .any(|st| st.trim().is_empty() || st.trim_start().starts_with('!'))
                    {
                        clause_valid_for_collect = false;
                    } else if errexit && clause_valid_for_collect {
                        clause_segments.extend(stages);
                    }
                }
            }
            if clause_valid_for_collect {
                collected.extend(clause_segments);
            }
        } else {
            if clause_mentions_pipefail_off(clause) {
                pipefail = false;
            }
            if clause_mentions_errexit_off(clause) {
                errexit = false;
            }
        }
    }

    let elements = split_and_elements_keeping_pipes(final_clause)?;
    let mut final_segments = Vec::new();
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
            final_segments.push(stage.clone());
        } else {
            if !pipefail {
                return None;
            }
            for stage in stages {
                if stage.trim().is_empty() || stage.trim_start().starts_with('!') {
                    return None;
                }
                final_segments.push(stage);
            }
        }
    }
    if final_segments.is_empty() {
        return None;
    }
    collected.extend(final_segments);
    Some(collected)
}

/// Only accept commands whose final `;`/`\n` clause (or earlier `set -e`-guarded clauses)
/// guarantees every `&&`-chained verification segment (or `pipefail`-guarded pipeline)
/// actually ran and succeeded.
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

fn matches_verification_name(raw: &str, allow_colon: bool) -> bool {
    const ROOTS: &[&str] = &[
        "test",
        "lint",
        "typecheck",
        "type-check",
        "ci-typecheck",
        "check",
        "build",
        "validate",
        "verify",
    ];
    let lower = raw.to_ascii_lowercase();
    ROOTS.iter().any(|root| {
        if lower == *root {
            return true;
        }
        if let Some(rest) = lower.strip_prefix(root) {
            let sep = rest.as_bytes().first().copied();
            if allow_colon {
                matches!(sep, Some(b':' | b'-' | b'_'))
            } else {
                matches!(sep, Some(b'-' | b'_'))
            }
        } else {
            false
        }
    })
}

fn is_python_binary(bin: &str) -> bool {
    if bin == "python" || bin == "python3" {
        return true;
    }
    if let Some(rest) = bin.strip_prefix("python3.") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn segment_has_non_exec_flag(bin: &str, raw_rest: &[String]) -> bool {
    let effective_tool = if is_python_binary(bin) {
        let before_dd = match raw_rest.iter().position(|t| t == "--") {
            Some(pos) => &raw_rest[..pos],
            None => raw_rest,
        };
        before_dd
            .windows(2)
            .find(|w| w[0] == "-m")
            .map(|w| w[1].to_ascii_lowercase())
            .unwrap_or_else(|| bin.to_string())
    } else {
        bin.to_string()
    };

    let mut after_dd = false;
    for raw in raw_rest {
        let tok = raw.as_str();
        if !after_dd && tok == "--" {
            after_dd = true;
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if !after_dd {
            if matches!(lower.as_str(), "--help" | "--version") || tok == "-V" {
                return true;
            }
            if !matches!(bin, "bash" | "sh") && tok == "-h" {
                return true;
            }
            match effective_tool.as_str() {
                "cargo" => {
                    if matches!(lower.as_str(), "--no-run" | "--list") {
                        return true;
                    }
                }
                "pytest" => {
                    if matches!(
                        lower.as_str(),
                        "--collect-only" | "--co" | "--fixtures" | "--markers"
                    ) {
                        return true;
                    }
                }
                "make" => {
                    if tok == "-n"
                        || matches!(
                            lower.as_str(),
                            "--just-print" | "--dry-run" | "--recon" | "--list"
                        )
                    {
                        return true;
                    }
                }
                "just" => {
                    if matches!(tok, "-n" | "-l")
                        || matches!(
                            lower.as_str(),
                            "--just-print"
                                | "--dry-run"
                                | "--recon"
                                | "--list"
                                | "--summary"
                                | "--dump"
                        )
                    {
                        return true;
                    }
                }
                "npm" | "pnpm" | "yarn" | "bun" => {
                    if lower == "--dry-run" {
                        return true;
                    }
                }
                "go" => {
                    if lower == "-list"
                        || lower.starts_with("-list=")
                        || lower == "--list"
                        || lower.starts_with("--list=")
                    {
                        return true;
                    }
                }
                "tsc" | "pyright" | "mypy" | "eslint" | "ruff" | "ty" | "vitest" | "jest"
                | "playwright" | "biome" | "deno" | "shellcheck" | "golangci-lint" => {
                    if matches!(
                        lower.as_str(),
                        "--list"
                            | "--list-tests"
                            | "--listtests"
                            | "--show-config"
                            | "--showconfig"
                            | "--print-config"
                            | "--init"
                            | "--dry-run"
                    ) {
                        return true;
                    }
                }
                _ => {}
            }
        } else if matches!(
            bin,
            "cargo"
                | "npm"
                | "pnpm"
                | "yarn"
                | "bun"
                | "just"
                | "make"
                | "pytest"
                | "vitest"
                | "jest"
                | "playwright"
                | "deno"
                | "go"
        ) {
            if matches!(
                lower.as_str(),
                "--no-run"
                    | "--list"
                    | "--list-tests"
                    | "--listtests"
                    | "--collect-only"
                    | "--co"
                    | "--help"
                    | "--version"
                    | "--dry-run"
                    | "--show-config"
                    | "--showconfig"
                    | "--print-config"
            ) || matches!(tok, "-h" | "-V")
            {
                return true;
            }
        }
    }
    false
}

fn ruff_args_are_verification(rest: &[String]) -> bool {
    let mut i = 0usize;
    while i < rest.len() {
        let t = rest[i].as_str();
        if matches!(t, "--config" | "-c" | "--cache-dir") {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        return match t {
            "check" => true,
            "format" => rest[i + 1..]
                .iter()
                .any(|arg| matches!(arg.as_str(), "--check" | "--diff")),
            _ => false,
        };
    }
    false
}

pub(crate) fn extract_verification_binary(segment: &str) -> Option<String> {
    let tokens = tokenize_unquote_shell(segment)?;
    let mut idx = 0usize;
    while idx < tokens.len() {
        let start_idx = idx;
        let tok = tokens[idx].as_str();
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let base = cmd_basename(tok);
        match base.as_str() {
            "env" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
                        idx = (idx + 2).min(tokens.len());
                        continue;
                    }
                    if t.starts_with('-') && t.len() > 1 {
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "command" | "exec" => {
                idx += 1;
                if tokens.get(idx).map(|s| s.as_str()) == Some("--") {
                    idx += 1;
                }
            }
            "npx" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-y" | "--yes" | "-q" | "--quiet" | "--no" | "--no-install") {
                        idx += 1;
                        continue;
                    }
                    if matches!(t, "-p" | "--package") {
                        idx = (idx + 2).min(tokens.len());
                        continue;
                    }
                    break;
                }
            }
            "bunx" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-y" | "--yes" | "--bun") {
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "uv" if tokens.get(idx + 1).map(|s| s.as_str()) == Some("run") => {
                idx += 2;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "--directory"
                            | "-C"
                            | "--python"
                            | "-p"
                            | "--group"
                            | "--extra"
                            | "--with"
                            | "--with-editable"
                            | "--with-requirements"
                            | "--project"
                            | "--package"
                            | "--env-file"
                            | "--index"
                            | "--default-index"
                            | "--find-links"
                            | "-f"
                            | "--python-preference"
                            | "--resolution"
                            | "--prerelease"
                    ) {
                        idx = (idx + 2).min(tokens.len());
                        continue;
                    }
                    if t.starts_with('-') && t.len() > 1 {
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "poetry" if tokens.get(idx + 1).map(|s| s.as_str()) == Some("run") => {
                idx += 2;
                if tokens.get(idx).map(|s| s.as_str()) == Some("--") {
                    idx += 1;
                }
            }
            "pnpm" | "yarn" | "npm"
                if tokens.get(idx + 1).map(|s| s.as_str()) == Some("exec") =>
            {
                idx += 2;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "-y" | "--yes" | "--no" | "-q" | "--quiet" | "-s" | "--silent"
                    ) {
                        idx += 1;
                        continue;
                    }
                    break;
                }
            }
            "mise" if tokens.get(idx + 1).map(|s| s.as_str()) == Some("exec") => {
                idx += 2;
                if let Some(rel) = tokens[idx..].iter().position(|t| t == "--") {
                    idx = idx + rel + 1;
                }
            }
            "timeout" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-k" | "--kill-after" | "-s" | "--signal") {
                        idx = (idx + 2).min(tokens.len());
                        continue;
                    }
                    if t.starts_with('-') && t.len() > 1 {
                        idx += 1;
                        continue;
                    }
                    break;
                }
                // Consume duration argument (e.g. `30`, `30s`, `5m`, `1.5m`).
                if idx < tokens.len()
                    && tokens[idx]
                        .as_bytes()
                        .first()
                        .map(|b| b.is_ascii_digit())
                        .unwrap_or(false)
                {
                    idx += 1;
                }
            }
            _ => {}
        }
        if idx == start_idx {
            break;
        }
    }
    if idx >= tokens.len() {
        return None;
    }
    let bin = cmd_basename(&tokens[idx]);
    let raw_rest = &tokens[idx + 1..];
    if segment_has_non_exec_flag(&bin, raw_rest) {
        return None;
    }
    let rest: Vec<String> = raw_rest
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();

    if is_python_binary(&bin) {
        for (i, w) in rest.windows(2).enumerate() {
            if w[0] == "-m" {
                let ok = match w[1].as_str() {
                    "unittest"
                    | "pytest"
                    | "mypy"
                    | "flake8"
                    | "pyright"
                    | "py_compile"
                    | "compileall" => true,
                    "ruff" => ruff_args_are_verification(&rest[i + 2..]),
                    _ => false,
                };
                return ok.then_some(bin);
            }
        }
        return None;
    }

    let ok = match bin.as_str() {
        "cargo" => {
            let sub_idx = if rest.first().map(|s| s.starts_with('+')).unwrap_or(false) {
                1usize
            } else {
                0usize
            };
            match rest.get(sub_idx).map(|s| s.as_str()) {
                Some("test" | "check" | "clippy" | "build") => true,
                Some("nextest") => {
                    // Only `cargo nextest run` executes tests; reject `list`, `show-config`, etc.
                    let mut i = sub_idx + 1;
                    let mut is_run = false;
                    while i < rest.len() {
                        let t = rest[i].as_str();
                        if t == "--" {
                            break;
                        }
                        if t.starts_with('-') {
                            i += 1;
                            continue;
                        }
                        is_run = t == "run";
                        break;
                    }
                    is_run
                }
                _ => false,
            }
        }
        "ruff" => ruff_args_are_verification(&rest),
        "pytest" | "mypy" | "flake8" | "pyright" | "ty" | "vitest" | "jest"
        | "eslint" | "tsc" | "shellcheck" | "golangci-lint" => true,
        "bun" => {
            let mut i = 0usize;
            while i < rest.len() {
                let t = rest[i].as_str();
                if matches!(t, "--cwd" | "--filter") {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') {
                    i += 1;
                    continue;
                }
                break;
            }
            if rest.get(i).map(|s| s.as_str()) == Some("run") {
                i += 1;
            }
            rest.get(i)
                .map(|s| matches_verification_name(s, true))
                .unwrap_or(false)
        }
        "npm" | "pnpm" | "yarn" => {
            let mut i = 0usize;
            while i < rest.len() {
                let t = rest[i].as_str();
                if matches!(t, "--filter" | "--prefix" | "--dir" | "--cwd" | "-c") {
                    i += 2;
                    continue;
                }
                if matches!(
                    t,
                    "-r" | "--recursive" | "-s" | "--silent" | "--if-present"
                ) || t.starts_with("--filter=")
                    || t.starts_with("--prefix=")
                    || t.starts_with("--dir=")
                    || t.starts_with("--cwd=")
                {
                    i += 1;
                    continue;
                }
                break;
            }
            if rest.get(i).map(|s| s.as_str()) == Some("run") {
                i += 1;
                while i < rest.len()
                    && matches!(rest[i].as_str(), "-s" | "--silent" | "--if-present")
                {
                    i += 1;
                }
            }
            rest.get(i)
                .map(|s| matches_verification_name(s, true))
                .unwrap_or(false)
        }
        "make" | "just" => {
            let mut i = 0usize;
            let mut after_dd = false;
            let mut matched = false;
            while i < raw_rest.len() {
                let t = raw_rest[i].as_str();
                if !after_dd {
                    if t == "--" {
                        after_dd = true;
                        i += 1;
                        continue;
                    }
                    if matches!(
                        t,
                        "-C" | "--directory"
                            | "-f"
                            | "--file"
                            | "--makefile"
                            | "--justfile"
                            | "-d"
                            | "--working-directory"
                            | "-I"
                            | "--include-dir"
                            | "-o"
                            | "-W"
                            | "--jobs"
                    ) {
                        i += 2;
                        continue;
                    }
                    if t == "-j" {
                        if raw_rest
                            .get(i + 1)
                            .map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                            .unwrap_or(false)
                        {
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if t.starts_with('-') || is_env_assignment(t) {
                        i += 1;
                        continue;
                    }
                }
                if matches_verification_name(t, false) {
                    matched = true;
                    break;
                }
                i += 1;
            }
            matched
        }
        "deno" => rest
            .first()
            .map(|s| matches!(s.as_str(), "test" | "check" | "lint"))
            .unwrap_or(false),
        "node" => {
            let mut i = 0usize;
            let mut matched = false;
            while i < raw_rest.len() {
                let t = raw_rest[i].as_str();
                if t == "--"
                    || t == "-e"
                    || t == "--eval"
                    || t == "-p"
                    || t == "--print"
                    || t.starts_with("--eval=")
                    || t.starts_with("--print=")
                {
                    break;
                }
                if t == "--test" || t == "--check" || t == "-c" {
                    matched = true;
                    break;
                }
                if matches!(
                    t,
                    "-r" | "--require"
                        | "--import"
                        | "--loader"
                        | "--experimental-loader"
                        | "-C"
                        | "--conditions"
                        | "--env-file"
                        | "--env-file-if-exists"
                        | "--input-type"
                        | "--title"
                        | "--max-old-space-size"
                        | "--inspect"
                        | "--inspect-brk"
                        | "--watch-path"
                        | "--test-name-pattern"
                        | "--test-reporter"
                        | "--test-reporter-destination"
                        | "--test-shard"
                        | "--test-concurrency"
                ) {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') && t.len() > 1 {
                    i += 1;
                    continue;
                }
                break;
            }
            matched
        }
        "helm" => rest
            .first()
            .map(|s| matches!(s.as_str(), "lint" | "template"))
            .unwrap_or(false),
        "terraform" | "tofu" => {
            let mut i = 0usize;
            while i < rest.len() && rest[i].starts_with("-chdir=") {
                i += 1;
            }
            rest.get(i)
                .map(|s| matches!(s.as_str(), "validate" | "test"))
                .unwrap_or(false)
        }
        "bash" | "sh" => {
            let mut matched = false;
            for t in &rest {
                if t == "-c" || t == "--" || !t.starts_with('-') {
                    break;
                }
                if t == "-n" {
                    matched = true;
                    break;
                }
            }
            matched
        }
        "biome" => rest
            .first()
            .map(|s| matches!(s.as_str(), "check" | "lint" | "ci"))
            .unwrap_or(false),
        "playwright" => rest.first().map(|s| s.as_str()) == Some("test"),
        "go" => rest
            .first()
            .map(|s| matches!(s.as_str(), "test" | "vet" | "build"))
            .unwrap_or(false),
        "mvn" | "mvnw" | "gradle" | "gradlew" => rest
            .iter()
            .filter(|s| !s.starts_with('-'))
            .any(|s| matches!(s.as_str(), "test" | "check")),
        _ => false,
    };
    ok.then_some(bin)
}

pub(crate) fn segment_is_verification(segment: &str) -> bool {
    extract_verification_binary(segment).is_some()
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

fn parse_error_field(val: Option<&Value>) -> (bool, String) {
    match val {
        None | Some(Value::Null) => (false, String::new()),
        Some(Value::String(s)) => (!s.trim().is_empty(), s.trim().to_string()),
        Some(Value::Bool(b)) => (*b, if *b { "true".to_string() } else { String::new() }),
        Some(other) => (true, other.to_string()),
    }
}

const SHELL_EXIT_KEYS: &[&str] = &["exit_code", "returncode", "exitCode", "return_code"];
const SHELL_HEADER_MAX_NON_EMPTY_LINES: usize = 3;

fn is_shell_header_terminator(trimmed: &str, lower: &str) -> bool {
    lower.starts_with("command output:")
        || lower == "output:"
        || lower.starts_with("output:")
        || lower.starts_with("log output:")
        || trimmed.starts_with("---")
}

fn detect_shell_header_exit_error(text: &str) -> Option<String> {
    const PHRASES: &[&str] = &[
        "command exited with code",
        "process exited with code",
        "exited with code",
        "exit status",
        "exit code",
    ];
    let mut non_empty_seen = 0usize;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_shell_header_terminator(trimmed, &lower) {
            break;
        }
        non_empty_seen += 1;
        if non_empty_seen > SHELL_HEADER_MAX_NON_EMPTY_LINES {
            break;
        }
        let bytes = lower.as_bytes();
        for phrase in PHRASES {
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find(phrase) {
                let pos = search_from + rel;
                let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
                let mut after = pos + phrase.len();
                if before_ok {
                    while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                        after += 1;
                    }
                    if after < bytes.len() && (bytes[after] == b':' || bytes[after] == b'=') {
                        after += 1;
                        while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                            after += 1;
                        }
                    }
                    if after > pos + phrase.len() && after < bytes.len() {
                        let num_start = after;
                        if bytes[after] == b'-' {
                            after += 1;
                        }
                        let digits_start = after;
                        while after < bytes.len() && bytes[after].is_ascii_digit() {
                            after += 1;
                        }
                        let boundary_ok =
                            after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
                        if after > digits_start && boundary_ok {
                            if let Ok(code) = lower[num_start..after].parse::<i64>() {
                                if code != 0 {
                                    return Some(format!("exit code {}", code));
                                }
                            }
                        }
                    }
                }
                search_from = pos + phrase.len();
            }
        }
    }
    None
}

fn detect_error_in_response_value(val: &Value, is_shell: bool, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match val {
        Value::Object(obj) => {
            let mut saw_zero_exit = false;
            for key in SHELL_EXIT_KEYS {
                if let Some(code) = obj.get(*key).and_then(|v| v.as_i64()) {
                    if code != 0 {
                        return Some(format!("exit code {}", code));
                    }
                    saw_zero_exit = true;
                }
            }
            if let Some(meta) = obj.get("metadata").and_then(|v| v.as_object()) {
                for key in SHELL_EXIT_KEYS {
                    if let Some(code) = meta.get(*key).and_then(|v| v.as_i64()) {
                        if code != 0 {
                            return Some(format!("exit code {}", code));
                        }
                        saw_zero_exit = true;
                    }
                }
            }
            for key in ["is_error", "isError"] {
                if obj.get(key).and_then(|v| v.as_bool()) == Some(true) {
                    return Some(format!("{}=true", key));
                }
            }
            for key in ["success", "ok"] {
                if obj.get(key).and_then(|v| v.as_bool()) == Some(false) {
                    return Some(format!("{}=false", key));
                }
            }
            if let Some(status) = obj.get("status").and_then(|v| v.as_str()) {
                let lower = status.trim().to_ascii_lowercase();
                if lower == "failed" || lower == "error" {
                    return Some(format!("status={}", lower));
                }
            }
            for key in ["error", "tool_error"] {
                if obj.contains_key(key) {
                    let (has_err, msg) = parse_error_field(obj.get(key));
                    if has_err {
                        return Some(msg);
                    }
                }
            }
            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = obj.get(key) {
                    if let Some(msg) = detect_error_in_response_value(
                        child,
                        is_shell && !saw_zero_exit,
                        depth + 1,
                    ) {
                        return Some(msg);
                    }
                }
            }
            if let Some(items) = obj.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(msg) = detect_error_in_response_value(
                            text_val,
                            is_shell && !saw_zero_exit,
                            depth + 1,
                        ) {
                            return Some(msg);
                        }
                    }
                }
            }
            if is_shell && !saw_zero_exit {
                for key in ["output", "stdout"] {
                    if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                        if let Some(msg) = detect_shell_header_exit_error(s) {
                            return Some(msg);
                        }
                    }
                }
            }
            None
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                    return detect_error_in_response_value(&parsed, is_shell, depth + 1);
                }
            }
            if is_shell {
                detect_shell_header_exit_error(s)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Classification of a shell tool response: completed (`Terminal`) vs still in-flight (`Running`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellOutcome {
    Terminal,
    Running { session_id: Option<String> },
}

fn extract_shell_id_value(val: &Value) -> Option<String> {
    match val {
        Value::Number(n) => n
            .as_u64()
            .map(|u| u.to_string())
            .or_else(|| n.as_i64().map(|i| i.to_string())),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn text_has_terminal_exit_code(text: &str) -> bool {
    const PHRASES: &[&str] = &["command exited with code", "process exited with code"];
    let mut non_empty_seen = 0usize;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_shell_header_terminator(trimmed, &lower) {
            break;
        }
        non_empty_seen += 1;
        if non_empty_seen > SHELL_HEADER_MAX_NON_EMPTY_LINES {
            break;
        }
        let bytes = lower.as_bytes();
        for phrase in PHRASES {
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find(phrase) {
                let pos = search_from + rel;
                let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
                let mut after = pos + phrase.len();
                if before_ok {
                    while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                        after += 1;
                    }
                    if after < bytes.len() && (bytes[after] == b':' || bytes[after] == b'=') {
                        after += 1;
                        while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                            after += 1;
                        }
                    }
                    if after > pos + phrase.len() && after < bytes.len() {
                        if bytes[after] == b'-' {
                            after += 1;
                        }
                        let digits_start = after;
                        while after < bytes.len() && bytes[after].is_ascii_digit() {
                            after += 1;
                        }
                        let boundary_ok =
                            after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
                        if after > digits_start && boundary_ok {
                            return true;
                        }
                    }
                }
                search_from = pos + phrase.len();
            }
        }
    }
    false
}

fn text_has_background_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "running in the background",
        "still running in the background",
        "command is still running",
        "command did not finish within",
        "tool is running as a background task",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

fn extract_text_running_session_id(text: &str) -> Option<String> {
    const PREFIX: &str = "process running with session id";
    let mut non_empty_seen = 0usize;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_shell_header_terminator(trimmed, &lower) {
            break;
        }
        non_empty_seen += 1;
        if non_empty_seen > SHELL_HEADER_MAX_NON_EMPTY_LINES {
            break;
        }
        if let Some(rel) = lower.find(PREFIX) {
            if let Some(after) = trimmed.get(rel + PREFIX.len()..) {
                let rest = after
                    .trim_start()
                    .trim_start_matches(|c| c == ':' || c == '=')
                    .trim_start();
                let id: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                    .collect();
                if !id.is_empty() {
                    return Some(id);
                }
            }
        }
    }
    None
}

#[derive(Default)]
struct ShellResponseInspection {
    has_terminal_exit: bool,
    has_running_signal: bool,
    session_id: Option<String>,
}

fn inspect_shell_text(text: &str, out: &mut ShellResponseInspection) {
    if text_has_terminal_exit_code(text) {
        out.has_terminal_exit = true;
    }
    if text_has_background_marker(text) {
        out.has_running_signal = true;
    }
    if out.session_id.is_none() {
        if let Some(id) = extract_text_running_session_id(text) {
            out.session_id = Some(id);
            out.has_running_signal = true;
        }
    }
}

fn inspect_shell_response_value(val: &Value, depth: usize, out: &mut ShellResponseInspection) {
    if depth > 4 {
        return;
    }
    match val {
        Value::Object(obj) => {
            for key in SHELL_EXIT_KEYS {
                if obj.get(*key).and_then(|v| v.as_i64()).is_some() {
                    out.has_terminal_exit = true;
                }
            }
            if let Some(meta) = obj.get("metadata").and_then(|v| v.as_object()) {
                for key in SHELL_EXIT_KEYS {
                    if meta.get(*key).and_then(|v| v.as_i64()).is_some() {
                        out.has_terminal_exit = true;
                    }
                }
                if out.session_id.is_none() {
                    for key in ["session_id", "process_id"] {
                        if let Some(id) = meta.get(key).and_then(extract_shell_id_value) {
                            out.session_id = Some(id);
                            break;
                        }
                    }
                }
            }
            if out.session_id.is_none() {
                for key in ["session_id", "process_id"] {
                    if let Some(id) = obj.get(key).and_then(extract_shell_id_value) {
                        out.session_id = Some(id);
                        break;
                    }
                }
            }
            if let Some(status) = obj.get("status").and_then(|v| v.as_str()) {
                let lower = status.trim().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "running" | "in_progress" | "pending" | "started" | "background"
                ) {
                    out.has_running_signal = true;
                }
            }
            for key in ["running", "still_running", "background"] {
                if obj.get(key).and_then(|v| v.as_bool()) == Some(true) {
                    out.has_running_signal = true;
                }
            }
            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = obj.get(key) {
                    inspect_shell_response_value(child, depth + 1, out);
                }
            }
            if let Some(items) = obj.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        inspect_shell_response_value(text_val, depth + 1, out);
                    }
                }
            }
            for key in ["output", "stdout"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    inspect_shell_text(s, out);
                }
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                    inspect_shell_response_value(&parsed, depth + 1, out);
                    return;
                }
            }
            inspect_shell_text(s, out);
        }
        _ => {}
    }
}

/// Classify whether a shell tool response represents a completed (`Terminal`)
/// command or an in-flight/background (`Running`) command.
pub(crate) fn classify_shell_response(
    tool_response: Option<&Value>,
    has_error: bool,
) -> ShellOutcome {
    if has_error {
        return ShellOutcome::Terminal;
    }
    let Some(resp) = tool_response else {
        return ShellOutcome::Terminal;
    };
    let mut info = ShellResponseInspection::default();
    inspect_shell_response_value(resp, 0, &mut info);
    if info.has_terminal_exit {
        ShellOutcome::Terminal
    } else if info.session_id.is_some() || info.has_running_signal {
        ShellOutcome::Running {
            session_id: info.session_id,
        }
    } else {
        ShellOutcome::Terminal
    }
}

/// Detect tool-level or result-level errors across Antigravity & Codex payloads.
pub(crate) fn detect_tool_result_error(
    payload: &Value,
    tool_response: Option<&Value>,
    is_shell: bool,
) -> (bool, String) {
    let (err_flag, err_msg) = parse_error_field(payload.get("error"));
    if err_flag {
        return (true, err_msg);
    }
    let (terr_flag, terr_msg) = parse_error_field(payload.get("tool_error"));
    if terr_flag {
        return (true, terr_msg);
    }
    if let Some(resp) = tool_response {
        if let Some(msg) = detect_error_in_response_value(resp, is_shell, 0) {
            return (true, msg);
        }
    }
    (false, String::new())
}

fn normalize_lexical_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let is_abs = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last() {
                if last != ".." {
                    parts.pop();
                    continue;
                }
            }
            if !is_abs {
                parts.push("..");
            }
            continue;
        }
        parts.push(seg);
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn path_is_under(norm_path: &str, norm_root: &str) -> bool {
    if norm_root.is_empty() {
        return false;
    }
    if norm_root == "/" {
        return norm_path.starts_with('/');
    }
    norm_path == norm_root
        || (norm_path.starts_with(norm_root)
            && norm_path.as_bytes().get(norm_root.len()) == Some(&b'/'))
}

/// Return `true` when `path` is empty, an Antigravity artifact/brain scratch path,
/// or an absolute path outside all effective workspace roots.
pub(crate) fn is_ephemeral_or_external_edit_path(
    path: &str,
    artifact_dir: Option<&str>,
    workspace_paths: &[String],
    cwd: Option<&str>,
) -> bool {
    let norm = normalize_lexical_path(path);
    if norm.is_empty() {
        return true;
    }

    if let Some(art) = artifact_dir {
        let norm_art = normalize_lexical_path(art);
        if !norm_art.is_empty() && path_is_under(&norm, &norm_art) {
            return true;
        }
    }
    for marker in [
        "/antigravity-acp/brain/",
        "/antigravity/brain/",
        "/antigravity-cli/brain/",
        "/antigravity-ide/brain/",
    ] {
        if norm.contains(marker) {
            return true;
        }
    }

    let roots: Vec<String> = effective_workspace_list(workspace_paths, cwd)
        .into_iter()
        .map(|r| normalize_lexical_path(&r))
        .filter(|r| !r.is_empty())
        .collect();
    if !roots.is_empty() && norm.starts_with('/') {
        return !roots.iter().any(|root| path_is_under(&norm, root));
    }

    false
}

pub(crate) fn build_milestone_directive_hint(
    cfg: &ProjectConfig,
    state_repo: Option<&str>,
    effective_ws: &[String],
    cwd: Option<&str>,
    state_dir: Option<&Path>,
) -> Option<String> {
    if !cfg.inject_github_milestones {
        return None;
    }
    let repo = state_repo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| detect_repo_from_git_config(effective_ws, cwd))?;
    let cache = MilestoneCacheStore::new(state_dir).load();
    let entry = cache.as_ref().and_then(|c| c.find_repo(&repo));
    let ttl = cfg.effective_milestone_cache_ttl_secs();
    let now = now_secs();
    match entry {
        Some(e) if e.has_open_milestones() => {
            let is_stale = e.is_stale(now, ttl);
            let eff_req = cfg.effective_require_milestone(true);
            format_milestone_directive_hint_with_freshness(
                &repo,
                &e.milestones,
                &today_utc_ymd(),
                eff_req,
                is_stale,
            )
        }
        Some(e) if !e.is_stale(now, ttl) => {
            if cfg.require_milestone == Some(true) {
                Some(format_milestone_cold_hint(&repo, true))
            } else {
                None
            }
        }
        _ => Some(format_milestone_cold_hint(
            &repo,
            cfg.require_milestone == Some(true),
        )),
    }
}

pub(crate) fn build_duplicate_directive_hint(
    cfg: &ProjectConfig,
    prompt: &str,
    state_repo: Option<&str>,
    state: &BoulderState,
    effective_ws: &[String],
    cwd: Option<&str>,
    state_dir: Option<&Path>,
) -> Option<String> {
    if !cfg.check_github_duplicates {
        return None;
    }
    let repo = state_repo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| detect_repo_from_git_config(effective_ws, cwd))?;
    let cache = GithubWorkCacheStore::new(state_dir).load();
    if let Some(snap) = cache.as_ref().and_then(|c| c.find_repo(&repo)) {
        let is_stale = snap.is_stale(now_secs(), cfg.effective_work_cache_ttl_secs());
        let mut issue_refs: Vec<u64> = state
            .issues
            .linked
            .iter()
            .map(|i| i.number)
            .filter(|&n| n >= 1)
            .collect();
        issue_refs.extend(
            state
                .issues
                .pr_closes_refs
                .iter()
                .copied()
                .filter(|&n| n >= 1),
        );
        issue_refs.extend(extract_hash_issue_refs(prompt));
        issue_refs.sort_unstable();
        issue_refs.dedup();

        let dirty_files: Vec<String> = state
            .dirty_files
            .iter()
            .map(|s| s.trim())
            .filter(|s| {
                !s.is_empty()
                    && !cfg.is_path_ignored(s)
                    && !is_ephemeral_or_external_edit_path(s, None, effective_ws, cwd)
            })
            .map(|s| s.to_string())
            .collect();

        let exclude_issue_numbers: Vec<u64> = state
            .issues
            .linked
            .iter()
            .map(|i| i.number)
            .filter(|&n| n >= 1)
            .collect();

        let exclude_pr_numbers: Vec<u64> = state
            .pr
            .number
            .or_else(|| parse_pr_number(&state.pr.url))
            .filter(|&n| n >= 1)
            .into_iter()
            .collect();

        let candidates = check_duplicates_against_snapshot(
            snap,
            &DuplicateQuery {
                title: prompt,
                body: "",
                issue_refs: &issue_refs,
                files: &dirty_files,
                exclude_issue_numbers: &exclude_issue_numbers,
                exclude_pr_numbers: &exclude_pr_numbers,
                acked_numbers: &state.issues.acked_duplicate_numbers,
                workspace_paths: effective_ws,
                min_score: 0.38,
            },
        );
        format_duplicate_directive_hint(&repo, &candidates, is_stale)
    } else if prompt_mentions_issue_or_pr_creation(prompt) || cfg.require_no_duplicates == Some(true)
    {
        Some(format_duplicate_cold_hint(&repo))
    } else {
        None
    }
}

pub(crate) fn maybe_mirror_milestone_to_pr(pr: &mut PrTracking, ev: &IssueToolEvent) {
    let IssueToolEvent::MilestoneAssigned {
        target_number,
        repo,
        url,
        milestone_number,
        milestone_title,
    } = ev
    else {
        return;
    };
    if url
        .as_deref()
        .and_then(crate::github::parse_issue_url)
        .is_some()
    {
        return;
    }
    let url_pr_num = url
        .as_deref()
        .and_then(crate::github::parse_pr_url)
        .map(|(_, n)| n);
    let pr_num = pr.number.or_else(|| parse_pr_number(&pr.url));
    let matches_pr = matches!((*target_number, pr_num), (Some(n), Some(pn)) if n == pn)
        || (url_pr_num.is_some()
            && (pr_num.is_none() || pr_num == url_pr_num)
            && pr.state == "OPEN");
    if matches_pr {
        apply_pr_event(
            pr,
            &PrToolEvent::PrMilestoneSet {
                number: target_number.or(url_pr_num),
                repo: repo.clone(),
                milestone_number: *milestone_number,
                milestone_title: milestone_title.clone(),
            },
        );
    }
}

fn is_shell_tool_name(tool_name: &str) -> bool {
    let norm = normalize_tool_name(tool_name);
    matches!(
        norm.as_str(),
        "run_command" | "bash" | "shell" | "shell_command" | "exec_command" | "local_shell_call"
    )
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
    let fp = fingerprint_turn_input(last_user_input);
    match payload
        .get("turnId")
        .or_else(|| payload.get("turn_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => format!("{}:{}:{}", step_tag, truncate_chars(tid, 128), fp),
        None => format!("{}:{}", step_tag, fp),
    }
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
    artifact_dir: Option<&str>,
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
    let phase = if !state.phase.trim().is_empty() {
        state.phase.trim()
    } else {
        state.compute_phase()
    };
    if !phase.is_empty() && phase != "explore" {
        parts.push(format!("phase={}", phase));
    }
    let pending = state.checklist.iter().filter(|i| !i.done).count();
    if pending > 0 {
        parts.push(format!("pending_items={}", pending));
    }
    if !state.plan_steps.is_empty() {
        let done_steps = state.plan_steps.iter().filter(|s| s.done).count();
        parts.push(format!("steps={}/{}", done_steps, state.plan_steps.len()));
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
    if let Some(n) = state
        .issues
        .milestone_number
        .filter(|&n| n >= 1)
        .or_else(|| state.pr.milestone_number.filter(|&n| n >= 1))
    {
        parts.push(format!("milestone=#{}", n));
    } else {
        let ms_title = if !state.issues.milestone.trim().is_empty() {
            state.issues.milestone.trim()
        } else {
            state.pr.milestone.trim()
        };
        if !ms_title.is_empty() {
            parts.push(format!("milestone={}", truncate_chars(ms_title, 40)));
        }
    }
    if let Some(swarm_part) = state.swarm.format_summary_part() {
        parts.push(swarm_part);
    }
    let dirty = state
        .dirty_files
        .iter()
        .filter(|p| {
            let t = p.trim();
            !t.is_empty()
                && !is_ephemeral_or_external_edit_path(t, artifact_dir, workspace_paths, cwd)
        })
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
    artifact_dir: Option<&str>,
    workspace_paths: &[String],
    cwd: Option<&str>,
    state_dir: Option<&Path>,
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
    if !state.turn_read_only && !state.plan_steps.is_empty() {
        let has_dirty = state.dirty_files.iter().any(|s| {
            let t = s.trim();
            !t.is_empty()
                && !cfg.is_path_ignored(t)
                && !is_ephemeral_or_external_edit_path(t, artifact_dir, workspace_paths, cwd)
        });
        if has_dirty || !state.edited_this_turn.is_empty() || state.active {
            let pending_steps: Vec<&crate::state::ChecklistItem> =
                state.plan_steps.iter().filter(|s| !s.done).collect();
            if !pending_steps.is_empty() {
                let next_title = if !pending_steps[0].title.trim().is_empty() {
                    pending_steps[0].title.trim()
                } else if !pending_steps[0].id.trim().is_empty() {
                    pending_steps[0].id.trim()
                } else {
                    "step"
                };
                reasons.push(format!(
                    "{} unfinished step(s) in update_steps (next: {})",
                    pending_steps.len(),
                    truncate_chars(next_title, 80)
                ));
            }
        }
    }
    if !cfg.disable_quality_guard && !state.edited_this_turn.is_empty() {
        let scan_paths: Vec<String> = state
            .edited_this_turn
            .iter()
            .filter(|p| {
                let t = p.trim();
                !t.is_empty()
                    && !is_ephemeral_or_external_edit_path(t, artifact_dir, workspace_paths, cwd)
            })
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
    let resolved_repo = if cfg.require_milestone != Some(false)
        || cfg.require_no_duplicates != Some(false)
    {
        if !state.pr.repo.trim().is_empty() {
            Some(state.pr.repo.trim().to_string())
        } else {
            state
                .issues
                .linked
                .iter()
                .find(|i| !i.repo.trim().is_empty())
                .map(|i| i.repo.trim().to_string())
                .or_else(|| detect_repo_from_git_config(workspace_paths, cwd))
        }
    } else {
        None
    };
    if cfg.require_milestone != Some(false) {
        let ms_repo = resolved_repo.as_deref();
        let ms_cache = ms_repo.and_then(|_| MilestoneCacheStore::new(state_dir).load());
        let ms_entry = ms_repo.and_then(|r| ms_cache.as_ref().and_then(|c| c.find_repo(r)));
        let has_open = ms_entry.map(|e| e.has_open_milestones()).unwrap_or(false);
        let eff_req = cfg.effective_require_milestone(has_open);
        if let Some(ms_reason) = evaluate_milestone_gate_full(&MilestoneGateContext {
            issues: &state.issues,
            pr_state: &state.pr.state,
            pr_number: state.pr.number.or_else(|| parse_pr_number(&state.pr.url)),
            pr_repo: &state.pr.repo,
            pr_milestone_number: state.pr.milestone_number,
            pr_milestone: &state.pr.milestone,
            require_milestone: eff_req,
            exclude_issues: &cfg.milestone_exclude_issues,
            exclude_labels: &cfg.milestone_exclude_labels,
            repo_hint: ms_repo,
            cached_milestones: ms_entry.map(|e| e.milestones.as_slice()).unwrap_or(&[]),
        }) {
            reasons.push(ms_reason);
        }
    }
    if cfg.require_no_duplicates != Some(false) {
        if let Some(repo) = resolved_repo.as_deref() {
            if let Some(cache) = GithubWorkCacheStore::new(state_dir).load() {
                if let Some(snap) = cache.find_repo(repo) {
                    let eff_ws = effective_workspace_list(workspace_paths, cwd);
                    let dirty_files: Vec<&str> = state
                        .dirty_files
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| {
                            !s.is_empty()
                                && !cfg.is_path_ignored(s)
                                && !is_ephemeral_or_external_edit_path(
                                    s,
                                    artifact_dir,
                                    workspace_paths,
                                    cwd,
                                )
                        })
                        .collect();
                    if let Some(dup_reason) = evaluate_duplicate_gate(&DuplicateGateContext {
                        issues: &state.issues,
                        pr_state: &state.pr.state,
                        pr_number: state.pr.number.or_else(|| parse_pr_number(&state.pr.url)),
                        dirty_files: &dirty_files,
                        workspace_paths: &eff_ws,
                        snapshot: snap,
                        require_no_duplicates: cfg.require_no_duplicates,
                        repo_hint: Some(repo),
                    }) {
                        reasons.push(dup_reason);
                    }
                }
            }
        }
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

pub(crate) fn format_failed_verification_reason(state: &BoulderState) -> String {
    if let Some(rec) = state.verifications.iter().rev().find(|v| !v.ok) {
        let cmd = truncate_chars(rec.command.trim(), 80);
        let err = truncate_chars(rec.error.trim(), 80);
        if !cmd.is_empty() && !err.is_empty() {
            return format!(
                "last verification failed (`{}`: {}); fix and re-run verification",
                cmd, err
            );
        }
        if !cmd.is_empty() {
            return format!(
                "last verification failed (`{}`); fix and re-run verification",
                cmd
            );
        }
        if !err.is_empty() {
            return format!(
                "last verification failed ({}); fix and re-run verification",
                err
            );
        }
    }
    "last verification failed; fix and re-run verification".to_string()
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
    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let effective_ws = if payload_ws.is_empty() {
        state.workspace_paths.as_slice()
    } else {
        payload_ws.as_slice()
    };
    let has_dirty = state.dirty_files.iter().any(|p| {
        let t = p.trim();
        !t.is_empty()
            && !cfg.is_path_ignored(t)
            && !is_ephemeral_or_external_edit_path(t, artifact_dir, effective_ws, payload_cwd)
    });
    let has_pending =
        state.checklist.iter().any(|i| !i.done) || state.plan_steps.iter().any(|i| !i.done);
    let has_plan = !state.plan_file.trim().is_empty();
    let has_issues = !state.issues.linked.is_empty();
    let has_swarm = state.swarm.has_activity();
    if !(state.active || has_dirty || has_pending || has_plan || has_issues || has_swarm) {
        return json!({});
    }
    let out = SessionStartOutput {
        inject_steps: Some(vec![system_message_step(format_session_summary(
            &state,
            artifact_dir,
            effective_ws,
            payload_cwd,
        ))]),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

fn read_only_harness_classification(signal: &str) -> Classification {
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

fn format_last_failed_cmd(state: &BoulderState) -> Option<&str> {
    if state.last_verification_ok != Some(false) {
        return None;
    }
    state
        .verifications
        .iter()
        .rev()
        .find(|v| !v.ok && !v.command.trim().is_empty())
        .map(|v| v.command.as_str())
}

fn state_repo_hint(state: &BoulderState) -> Option<String> {
    if !state.pr.repo.trim().is_empty() {
        Some(state.pr.repo.trim().to_string())
    } else {
        state
            .issues
            .linked
            .iter()
            .find(|i| !i.repo.trim().is_empty())
            .map(|i| i.repo.trim().to_string())
    }
}

fn pre_invocation_inject(message: String) -> Value {
    let out = PreInvocationOutput {
        inject_steps: Some(vec![system_message_step(message)]),
        termination_behavior: Some(String::new()),
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

fn handle_pre_invocation_mid_turn(payload: &Value, state_dir: Option<&Path>) -> Value {
    let cid = match payload.get("conversationId").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s,
        _ => return json!({}),
    };
    let store = BoulderStore::new(state_dir);
    let (state, status) = store.load(cid);
    if status != LoadStatus::Ok || state.paused {
        return json!({});
    }

    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let effective_ws = if !payload_ws.is_empty() {
        payload_ws
    } else {
        effective_workspace_list(&state.workspace_paths, payload_cwd)
    };
    let cfg = load_project_config(&effective_ws, payload_cwd);
    if cfg.disabled {
        return json!({});
    }
    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());

    // 1) Pending dynamic read-only -> active promotion hint.
    if state.promotion_hint_pending {
        let Some(_lock) = store.lock_for(cid) else {
            return json!({});
        };
        let (mut locked_state, locked_status) = store.load(cid);
        if locked_status != LoadStatus::Ok
            || locked_state.paused
            || !locked_state.promotion_hint_pending
        {
            return json!({});
        }
        locked_state.promotion_hint_pending = false;
        let _ = store.save(&mut locked_state);
        drop(_lock);

        let mut parts = vec![
            "[agentworkflow:promoted] Edit detected — turn promoted to active.".to_string(),
        ];
        if cfg.inject_workspace_context {
            if let Some(ctx) = crate::context::format_workspace_context_hint(
                &effective_ws,
                payload_cwd,
                locked_state.compute_phase(),
                format_last_failed_cmd(&locked_state),
            ) {
                parts.push(ctx);
            }
        }
        let repo_hint = state_repo_hint(&locked_state);
        if let Some(ms) = build_milestone_directive_hint(
            &cfg,
            repo_hint.as_deref(),
            &effective_ws,
            payload_cwd,
            state_dir,
        ) {
            parts.push(ms);
        }
        MetricsStore::new(state_dir)
            .record_many(&[MetricEvent::PreInvocation, MetricEvent::PreInvocationInjected]);
        return pre_invocation_inject(parts.join(" "));
    }

    // Suppress mid-turn quality/context-rot nudges on pure harness notification turns
    // unless actual edits promoted the turn into active work.
    if state.turn_is_harness_notification && !state.dynamic_promoted {
        return json!({});
    }

    // 2) Mid-turn quality scan on edited_this_turn (deduplicated by finding fingerprint).
    if !cfg.disable_quality_guard && !state.edited_this_turn.is_empty() {
        let scan_paths: Vec<String> = state
            .edited_this_turn
            .iter()
            .filter(|p| {
                let t = p.trim();
                !t.is_empty()
                    && !cfg.is_path_ignored(t)
                    && !is_ephemeral_or_external_edit_path(
                        t,
                        artifact_dir,
                        &effective_ws,
                        payload_cwd,
                    )
            })
            .map(|p| {
                resolve_workspace_path(p, &effective_ws, payload_cwd)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        if !scan_paths.is_empty() {
            let findings = scan_files_for_issues(
                &scan_paths,
                QualityOptions {
                    check_comment_slop: cfg.check_comment_slop,
                },
            );
            if let Some(first) = findings.first() {
                let fp = format!("{}:{}:{}", first.path, first.line, first.kind);
                if fp != state.quality_warned_fingerprint {
                    let Some(_lock) = store.lock_for(cid) else {
                        return json!({});
                    };
                    let (mut locked_state, locked_status) = store.load(cid);
                    if locked_status != LoadStatus::Ok
                        || locked_state.paused
                        || locked_state.quality_warned_fingerprint == fp
                    {
                        return json!({});
                    }
                    locked_state.quality_warned_fingerprint = fp;
                    let _ = store.save(&mut locked_state);
                    drop(_lock);

                    MetricsStore::new(state_dir).record_many(&[
                        MetricEvent::PreInvocation,
                        MetricEvent::PreInvocationInjected,
                    ]);
                    return pre_invocation_inject(format!(
                        "[agentworkflow:quality] {}:{} [{}] {} — fix before proceeding.",
                        truncate_chars(&first.path, 80),
                        first.line,
                        first.kind,
                        truncate_chars(&first.snippet, 80)
                    ));
                }
            }
        }
    }

    // 3) Context-rot health check (one-shot per turn when steps or transcript bytes exceed threshold).
    if state.context_rot_warned_step == 0 {
        let initial_steps = payload
            .get("initialNumSteps")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(0);
        let transcript_bytes = payload
            .get("transcriptPath")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|tp| fs::metadata(tp).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        let steps_exceeded = cfg
            .effective_context_rot_steps()
            .map(|t| initial_steps >= t)
            .unwrap_or(false);
        let bytes_exceeded = cfg
            .effective_context_rot_bytes()
            .map(|t| transcript_bytes >= t)
            .unwrap_or(false);
        if steps_exceeded || bytes_exceeded {
            let Some(_lock) = store.lock_for(cid) else {
                return json!({});
            };
            let (mut locked_state, locked_status) = store.load(cid);
            if locked_status != LoadStatus::Ok
                || locked_state.paused
                || locked_state.context_rot_warned_step != 0
            {
                return json!({});
            }
            locked_state.context_rot_warned_step = initial_steps.max(1);
            let _ = store.save(&mut locked_state);
            drop(_lock);

            let kib = transcript_bytes / 1024;
            MetricsStore::new(state_dir).record_many(&[
                MetricEvent::PreInvocation,
                MetricEvent::PreInvocationInjected,
            ]);
            return pre_invocation_inject(format!(
                "[agentworkflow:context-health] Long turn (steps={}, transcript={} KiB) — verify incremental edits, checkpoint/commit progress, or delegate remaining slices to avoid context rot.",
                initial_steps, kib
            ));
        }
    }

    json!({})
}

pub fn handle_pre_invocation(payload: &Value, state_dir: Option<&Path>) -> Value {
    let inv_num = match payload.get("invocationNum") {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    match inv_num {
        Some(0) => {}
        Some(n) if n > 0 => return handle_pre_invocation_mid_turn(payload, state_dir),
        _ => return json!({}),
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
    let incoming_turn_id = payload
        .get("turnId")
        .or_else(|| payload.get("turn_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 128));
    let turn_key = make_turn_key(payload, &effective_input);

    let store = BoulderStore::new(state_dir);
    let (classification, state_snapshot, effective_ws, cfg, state_repo, routing_input) = {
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

        let turn_id_differs = match (&incoming_turn_id, state.last_turn_id.trim()) {
            (Some(inc), prev) if !prev.is_empty() => inc.as_str() != prev,
            _ => false,
        };

        // Stop-hook continuation re-entry: preserve continuation_count and do not re-inject.
        if state.pending_continuation
            && !turn_id_differs
            && state.matches_turn_input(&effective_input)
        {
            state.pending_continuation = false;
            let _ = store.save(&mut state);
            return json!({});
        }

        if is_turn_debounced(artifact_dir, cid, &turn_key, state_dir) {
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
        state.last_user_input = normalize_turn_input(&effective_input);
        state.last_user_input_hash = fingerprint_turn_input(&effective_input);
        state.last_turn_id = incoming_turn_id.unwrap_or_default();
        if !payload_ws.is_empty() {
            state.workspace_paths = payload_ws;
        }

        let notification = detect_harness_notification(&effective_input);
        let (classification, should_save, routing_input) = match notification {
            Some(HarnessNotification::PrMerged { number, url, repo }) => {
                apply_pr_event(&mut state.pr, &PrToolEvent::PrMerged { number, url, repo });
                state.reconcile_on_pr_settled(true);
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_harness_classification("harness_pr_merged"),
                    true,
                    effective_input.clone(),
                )
            }
            Some(HarnessNotification::PrClosed { number, url, repo }) => {
                apply_pr_event(&mut state.pr, &PrToolEvent::PrClosed { number, url, repo });
                state.reconcile_on_pr_settled(false);
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_harness_classification("harness_pr_closed"),
                    true,
                    effective_input.clone(),
                )
            }
            Some(HarnessNotification::PrUpdate { has_failure, .. }) => {
                if !has_failure {
                    state.turn_read_only = true;
                    state.turn_intent = "read_only".to_string();
                    state.turn_is_harness_notification = true;
                    (
                        read_only_harness_classification("harness_pr_update"),
                        true,
                        effective_input.clone(),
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
                    (c, status == LoadStatus::Ok, effective_input.clone())
                }
            }
            Some(HarnessNotification::SessionResume) => {
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_harness_classification("harness_session_resume"),
                    true,
                    effective_input.clone(),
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
                    payload_cwd,
                );
                state.turn_read_only = true;
                state.turn_intent = "read_only".to_string();
                state.turn_is_harness_notification = true;
                (
                    read_only_harness_classification("harness_delegate_update"),
                    true,
                    effective_input.clone(),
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
                    read_only_harness_classification("harness_noise"),
                    status == LoadStatus::Ok,
                    effective_input.clone(),
                )
            }
            None => {
                let c = classify_effective_prompt(&effective_input);
                state.turn_intent = c.intent.clone();
                state.turn_read_only = c.read_only;
                state.turn_is_harness_notification = false;
                let mut save = status == LoadStatus::Ok || c.should_boulder || c.read_only;
                if c.should_boulder {
                    state.active = true;
                    state.mode = c.intent.clone();
                    if state.goal.trim().is_empty() {
                        state.goal = truncate_chars(effective_input.trim(), 200);
                    }
                    save = true;
                }
                (c, save, effective_input.clone())
            }
        };

        state.phase = state.compute_phase().to_string();
        if should_save || !state.last_turn_id.is_empty() {
            let _ = store.save(&mut state);
        }
        let state_repo = state_repo_hint(&state);
        (
            classification,
            state,
            eff_ws,
            cfg,
            state_repo,
            routing_input,
        )
    };

    record_turn_debounce(artifact_dir, cid, &turn_key, state_dir);

    let metrics = MetricsStore::new(state_dir);
    if classification.read_only || state_snapshot.paused {
        metrics.record(MetricEvent::PreInvocation);
        return json!({});
    }
    let context_hint = if cfg.inject_workspace_context {
        crate::context::format_workspace_context_hint(
            &effective_ws,
            payload_cwd,
            state_snapshot.compute_phase(),
            format_last_failed_cmd(&state_snapshot),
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
        payload_cwd,
        state_dir,
    );
    let duplicate_hint = build_duplicate_directive_hint(
        &cfg,
        &routing_input,
        state_repo.as_deref(),
        &state_snapshot,
        &effective_ws,
        payload_cwd,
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
        let mut text = build_pre_invocation_directive(&classification, &routing_plan);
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

fn pre_tool_deny(reason: String) -> Value {
    let out = PreToolUseOutput {
        decision: Some("deny".to_string()),
        reason: Some(reason),
        permission_overrides: None,
        overwrite: None,
    };
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
}

fn tokenize_shell_with_quote_flags(segment: &str) -> Option<Vec<(String, bool)>> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_token = false;
    let mut was_quoted = false;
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
            was_quoted = true;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_token = true;
            was_quoted = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if in_token {
                tokens.push((std::mem::take(&mut buf), was_quoted));
                in_token = false;
                was_quoted = false;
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
        tokens.push((buf, was_quoted));
    }
    Some(tokens)
}

fn is_shell_redirect_op(tok: &str) -> bool {
    if tok == "&>" || tok == "&>>" {
        return true;
    }
    let bytes = tok.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    matches!(
        &tok[i..],
        ">" | ">>" | "<" | "<<" | "<<<" | "<>" | ">|" | ">&" | "<&"
    )
}

fn is_shell_attached_redirect(tok: &str) -> bool {
    if tok.starts_with("&>") && tok.len() > 2 && tok != "&>>" {
        return true;
    }
    let bytes = tok.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let rest = &tok[i..];
    for op in [">>&", ">>", ">|", ">&", "<&", "<>", ">", "<"] {
        if let Some(after) = rest.strip_prefix(op) {
            return !after.is_empty();
        }
    }
    false
}

fn strip_shell_redirections(tokens: Vec<(String, bool)>) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut skip_next = false;
    for (tok, quoted) in tokens {
        if skip_next {
            skip_next = false;
            continue;
        }
        if !quoted {
            if is_shell_redirect_op(&tok) {
                skip_next = true;
                continue;
            }
            if is_shell_attached_redirect(&tok) {
                continue;
            }
        }
        out.push(tok);
    }
    out
}

fn protected_branch_from_refspec(spec: &str) -> Option<&'static str> {
    let dest = match spec.split_once(':') {
        Some((_, rhs)) => rhs,
        None => spec,
    };
    let dest = dest.strip_prefix('+').unwrap_or(dest);
    let dest = dest.strip_prefix("refs/heads/").unwrap_or(dest);
    match dest {
        "main" => Some("main"),
        "master" => Some("master"),
        _ => None,
    }
}

fn check_destructive_git_push(
    args: &[String],
    effective_ws: &[String],
    payload_cwd: Option<&str>,
) -> Option<String> {
    let mut i = 0usize;
    let mut git_c_dir: Option<&str> = None;
    while i < args.len() {
        let t = args[i].as_str();
        if t == "-C" {
            if let Some(dir) = args.get(i + 1) {
                git_c_dir = Some(dir.as_str());
            }
            i += 2;
            continue;
        }
        if matches!(
            t,
            "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
        ) {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    if args.get(i).map(|s| s.as_str()) != Some("push") {
        return None;
    }

    let push_args = &args[i + 1..];
    let mut has_force = false;
    let mut has_force_with_lease = false;
    let mut after_dd = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut j = 0usize;
    while j < push_args.len() {
        let tok = push_args[j].as_str();
        if !after_dd && tok == "--" {
            after_dd = true;
            j += 1;
            continue;
        }
        if !after_dd {
            if tok == "--force-with-lease" || tok.starts_with("--force-with-lease=") {
                has_force_with_lease = true;
                j += 1;
                continue;
            }
            if tok == "--force" {
                has_force = true;
                j += 1;
                continue;
            }
            if matches!(
                tok,
                "--repo" | "--receive-pack" | "--exec" | "-o" | "--push-option"
            ) {
                j += 2;
                continue;
            }
            if tok.starts_with("--") {
                j += 1;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                if tok[1..].contains('f') {
                    has_force = true;
                }
                j += 1;
                continue;
            }
        }
        positionals.push(tok);
        j += 1;
    }

    if !has_force || has_force_with_lease {
        return None;
    }

    if positionals.len() >= 2 {
        if let Some(branch) = positionals[1..]
            .iter()
            .find_map(|spec| protected_branch_from_refspec(spec))
        {
            return Some(format!(
                "[agentworkflow:pre-tool] Refusing destructive `git push --force` to protected branch '{}' — use `--force-with-lease` or a feature branch.",
                branch
            ));
        }
        return None;
    }

    if positionals.len() == 1 {
        if let Some(branch) = protected_branch_from_refspec(positionals[0]) {
            return Some(format!(
                "[agentworkflow:pre-tool] Refusing destructive `git push --force` to protected branch '{}' — use `--force-with-lease` or a feature branch.",
                branch
            ));
        }
    }

    // Bare `git push --force` or `git push --force <remote>` without branch arg: check current HEAD branch.
    let head_info = if let Some(dir) = git_c_dir {
        crate::context::detect_git_head_info(&[dir.to_string()], payload_cwd)
    } else {
        crate::context::detect_git_head_info(effective_ws, payload_cwd)
    };
    if let Some(info) = head_info {
        if matches!(info.branch.as_str(), "main" | "master") {
            return Some(format!(
                "[agentworkflow:pre-tool] Refusing bare `git push --force` while HEAD is on protected branch '{}' — use `--force-with-lease` or switch branches.",
                info.branch
            ));
        }
    }
    None
}

fn is_dangerous_rm_target(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if t.chars().all(|c| c == '/') {
        return true;
    }
    if t.starts_with('/') && t.trim_start_matches('/') == "*" {
        return true;
    }
    matches!(
        t,
        "~" | "~/"
            | "~/*"
            | "$HOME"
            | "$HOME/"
            | "$HOME/*"
            | "${HOME}"
            | "${HOME}/"
            | "${HOME}/*"
    )
}

fn check_destructive_rm(args: &[String]) -> Option<String> {
    let mut has_recursive = false;
    let mut has_force = false;
    let mut after_dd = false;
    let mut targets: Vec<&str> = Vec::new();
    for raw in args {
        let tok = raw.as_str();
        if !after_dd && tok == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd {
            if tok == "--recursive" {
                has_recursive = true;
                continue;
            }
            if tok == "--force" {
                has_force = true;
                continue;
            }
            if tok.starts_with("--") {
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                for ch in tok[1..].chars() {
                    if ch == 'r' || ch == 'R' {
                        has_recursive = true;
                    } else if ch == 'f' {
                        has_force = true;
                    }
                }
                continue;
            }
        }
        targets.push(tok);
    }
    if !(has_recursive && has_force) {
        return None;
    }
    for target in targets {
        if is_dangerous_rm_target(target) {
            return Some(format!(
                "[agentworkflow:pre-tool] Refusing destructive `rm -rf` targeting '{}'.",
                truncate_chars(target, 64)
            ));
        }
    }
    None
}

fn detect_destructive_shell_command_depth(
    cmd: &str,
    effective_ws: &[String],
    payload_cwd: Option<&str>,
    depth: u8,
) -> Option<String> {
    if depth > 2 || cmd.trim().is_empty() {
        return None;
    }
    for clause in split_top_level_clauses(cmd) {
        let trimmed = clause.trim();
        if (trimmed.starts_with('(') && trimmed.ends_with(')'))
            || (trimmed.starts_with('{') && trimmed.ends_with('}'))
        {
            if let Some(inner) = trimmed.get(1..trimmed.len() - 1) {
                if let Some(reason) = detect_destructive_shell_command_depth(
                    inner,
                    effective_ws,
                    payload_cwd,
                    depth + 1,
                ) {
                    return Some(reason);
                }
            }
        }
        for sub in split_clause_subcommands(trimmed) {
            let Some(raw_tokens) = tokenize_shell_with_quote_flags(&sub) else {
                continue;
            };
            let tokens = strip_shell_redirections(raw_tokens);
            let mut idx = 0usize;
            while idx < tokens.len() {
                let start_idx = idx;
                let tok = tokens[idx].as_str();
                if is_env_assignment(tok) {
                    idx += 1;
                    continue;
                }
                let base = cmd_basename(tok);
                match base.as_str() {
                    "env" => {
                        idx += 1;
                        while idx < tokens.len() {
                            let t = tokens[idx].as_str();
                            if t == "--" {
                                idx += 1;
                                break;
                            }
                            if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
                                idx = (idx + 2).min(tokens.len());
                                continue;
                            }
                            if t.starts_with('-') && t.len() > 1 {
                                idx += 1;
                                continue;
                            }
                            break;
                        }
                    }
                    "command" | "exec" | "nohup" | "time" => {
                        idx += 1;
                        if tokens.get(idx).map(|s| s.as_str()) == Some("--") {
                            idx += 1;
                        }
                    }
                    "sudo" | "nice" => {
                        idx += 1;
                        while idx < tokens.len() {
                            let t = tokens[idx].as_str();
                            if t == "--" {
                                idx += 1;
                                break;
                            }
                            if matches!(t, "-u" | "-g" | "-C" | "-n") {
                                idx = (idx + 2).min(tokens.len());
                                continue;
                            }
                            if t.starts_with('-') && t.len() > 1 {
                                idx += 1;
                                continue;
                            }
                            break;
                        }
                    }
                    "timeout" => {
                        idx += 1;
                        while idx < tokens.len() {
                            let t = tokens[idx].as_str();
                            if t == "--" {
                                idx += 1;
                                break;
                            }
                            if matches!(t, "-k" | "--kill-after" | "-s" | "--signal") {
                                idx = (idx + 2).min(tokens.len());
                                continue;
                            }
                            if t.starts_with('-') && t.len() > 1 {
                                idx += 1;
                                continue;
                            }
                            break;
                        }
                        if idx < tokens.len()
                            && tokens[idx]
                                .as_bytes()
                                .first()
                                .map(|b| b.is_ascii_digit())
                                .unwrap_or(false)
                        {
                            idx += 1;
                        }
                    }
                    _ => {}
                }
                if idx == start_idx {
                    break;
                }
            }
            if idx >= tokens.len() {
                continue;
            }
            let bin = cmd_basename(&tokens[idx]);
            let rest = &tokens[idx + 1..];
            match bin.as_str() {
                "git" => {
                    if let Some(reason) =
                        check_destructive_git_push(rest, effective_ws, payload_cwd)
                    {
                        return Some(reason);
                    }
                }
                "rm" => {
                    if let Some(reason) = check_destructive_rm(rest) {
                        return Some(reason);
                    }
                }
                "sh" | "bash" | "zsh" => {
                    let mut k = 0usize;
                    while k < rest.len() {
                        let t = rest[k].as_str();
                        if t == "--" {
                            break;
                        }
                        if matches!(t, "-c" | "-lc" | "-cl") {
                            if let Some(script) = rest.get(k + 1) {
                                if let Some(reason) = detect_destructive_shell_command_depth(
                                    script,
                                    effective_ws,
                                    payload_cwd,
                                    depth + 1,
                                ) {
                                    return Some(reason);
                                }
                            }
                            break;
                        }
                        if t.starts_with('-') {
                            k += 1;
                            continue;
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub(crate) fn extract_update_steps(
    tool_name: &str,
    raw_args: Option<&Value>,
    has_error: bool,
) -> Option<Vec<crate::state::ChecklistItem>> {
    if has_error || normalize_tool_name(tool_name) != "update_steps" {
        return None;
    }
    let args_val = raw_args?;
    let parsed_owned;
    let obj = match args_val {
        Value::Object(m) => m,
        Value::String(s) => {
            parsed_owned = serde_json::from_str::<Value>(s).ok()?;
            parsed_owned.as_object()?
        }
        _ => return None,
    };
    let steps_arr = obj.get("steps").and_then(|v| v.as_array())?;
    let mut items = Vec::with_capacity(steps_arr.len());
    for (idx, step) in steps_arr.iter().enumerate() {
        let Some(title) = step
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let status = step
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let done = matches!(status.as_str(), "done" | "skipped");
        items.push(crate::state::ChecklistItem {
            id: format!("step-{}", idx + 1),
            title: title.to_string(),
            done,
        });
    }
    Some(items)
}

pub fn handle_pre_tool_use(payload: &Value, state_dir: Option<&Path>) -> Value {
    let tool_call = match payload.get("toolCall").and_then(|v| v.as_object()) {
        Some(m) => m,
        None => return json!({}),
    };
    let tool_name = tool_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if tool_name.trim().is_empty() {
        return json!({});
    }
    let empty_args = Value::Object(serde_json::Map::new());
    let raw_args = tool_call.get("args");
    let args = raw_args.unwrap_or(&empty_args);

    let store = BoulderStore::new(state_dir);
    let cid = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (state, status) = match cid {
        Some(id) => store.load(id),
        None => (BoulderState::default(), LoadStatus::Missing),
    };
    if status == LoadStatus::Corrupt {
        return json!({});
    }

    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let (cfg, effective_ws) = if !payload_ws.is_empty() || payload_cwd.is_some() {
        let eff = effective_workspace_list(&payload_ws, payload_cwd);
        let c = load_project_config(&payload_ws, payload_cwd);
        (c, eff)
    } else if status == LoadStatus::Ok && !state.workspace_paths.is_empty() {
        let c = load_project_config(&state.workspace_paths, None);
        (c, state.workspace_paths.clone())
    } else {
        (load_project_config(&[], None), Vec::new())
    };
    if cfg.disabled || !cfg.pre_tool_guards {
        return json!({});
    }

    // a. Unlanded Swarm Kill Guard.
    if let Some(target) = crate::swarm::detect_swarm_kill_target(tool_name, raw_args) {
        if let Some(w) = crate::swarm::find_unlanded_worker_for_kill(&state.swarm, &target) {
            return pre_tool_deny(format!(
                "[agentworkflow:pre-tool] Refusing to kill unlanded isolated worker '{}' ({}) — cherry-pick/merge/push its commits before killing so worktree commits are not permanently deleted.",
                w.name, w.workspace
            ));
        }
    }

    // b. Destructive Shell Command Guard.
    if let Some(cmd) = extract_shell_command_str(tool_name, args) {
        if let Some(reason) =
            detect_destructive_shell_command_depth(cmd, &effective_ws, payload_cwd, 0)
        {
            return pre_tool_deny(reason);
        }
    }

    // c. PR Create Pre-Flight Guard.
    if let Some((repo_opt, closes_refs)) = crate::pr::detect_pr_create_call(tool_name, args) {
        if !state.turn_read_only && state.last_verification_ok == Some(false) {
            return pre_tool_deny(
                "[agentworkflow:pre-tool] Refusing PR creation: last verification failed; fix and re-run verification before opening PR."
                    .to_string(),
            );
        }
        if !cfg.disable_quality_guard && !state.edited_this_turn.is_empty() {
            let scan_paths: Vec<String> = state
                .edited_this_turn
                .iter()
                .filter(|p| {
                    let t = p.trim();
                    !t.is_empty()
                        && !cfg.is_path_ignored(t)
                        && !is_ephemeral_or_external_edit_path(
                            t,
                            artifact_dir,
                            &effective_ws,
                            payload_cwd,
                        )
                })
                .map(|p| {
                    resolve_workspace_path(p, &effective_ws, payload_cwd)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            if !scan_paths.is_empty() {
                let findings = scan_files_for_issues(
                    &scan_paths,
                    QualityOptions {
                        check_comment_slop: false,
                    },
                );
                if let Some(conflict) = findings.iter().find(|f| f.kind == "merge_conflict") {
                    return pre_tool_deny(format!(
                        "[agentworkflow:pre-tool] Refusing PR creation: merge conflict marker in {}:{}; resolve before opening PR.",
                        truncate_chars(&conflict.path, 80),
                        conflict.line
                    ));
                }
            }
        }
        if cfg.require_no_duplicates != Some(false) && !closes_refs.is_empty() {
            let effective_repo = repo_opt
                .or_else(|| detect_repo_from_git_config(&effective_ws, payload_cwd))
                .or_else(|| state_repo_hint(&state));
            if let Some(repo) = effective_repo.as_deref() {
                if let Some(cache) = GithubWorkCacheStore::new(state_dir).load() {
                    if let Some(snap) = cache.find_repo(repo) {
                        if !snap.is_stale(now_secs(), cfg.effective_work_cache_ttl_secs()) {
                            let own_pr_num =
                                state.pr.number.or_else(|| parse_pr_number(&state.pr.url));
                            for open_pr in snap.open_prs_iter() {
                                if own_pr_num == Some(open_pr.number)
                                    || state
                                        .issues
                                        .acked_duplicate_numbers
                                        .contains(&open_pr.number)
                                {
                                    continue;
                                }
                                if let Some(&issue_num) = closes_refs
                                    .iter()
                                    .find(|n| open_pr.closes_issues.contains(n))
                                {
                                    return pre_tool_deny(format!(
                                        "[agentworkflow:pre-tool] Refusing PR creation: open PR #{} already closes #{} (run `agentwf issue ack-dup {}` to acknowledge if intentional).",
                                        open_pr.number, issue_num, open_pr.number
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    json!({})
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

    let tool_response = payload
        .get("toolResult")
        .or_else(|| payload.get("tool_response"))
        .or_else(|| payload.get("result"))
        .or_else(|| payload.get("response"));
    let is_shell = is_shell_tool_name(tool_name);
    let (has_error, error_str) = detect_tool_result_error(payload, tool_response, is_shell);

    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let payload_ws = extract_workspace_paths(payload);
    let payload_cwd = extract_cwd(payload);
    let store = BoulderStore::new(state_dir);
    let (cfg, effective_ws) = if !payload_ws.is_empty() || payload_cwd.is_some() {
        let eff = effective_workspace_list(&payload_ws, payload_cwd);
        let c = load_project_config(&payload_ws, payload_cwd);
        (c, eff)
    } else {
        let (st, st_status) = store.load(cid);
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
    if is_edit_tool(tool_name) {
        if !has_error {
            let paths: Vec<String> = extract_edited_paths(args)
                .into_iter()
                .filter(|p| {
                    !cfg.is_path_ignored(p)
                        && !is_ephemeral_or_external_edit_path(
                            p,
                            artifact_dir,
                            &effective_ws,
                            payload_cwd,
                        )
                })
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
                let (_, edit_status) = store.record_edit_with_options(
                    cid,
                    &paths,
                    ws_opt,
                    last_input.as_deref(),
                    cfg.auto_promote_on_edit,
                );
                if edit_status == LoadStatus::Ok {
                    metrics.record(MetricEvent::PostToolEdit);
                }
            }
        }
        return json!({});
    }

    let mut metric_events = Vec::new();
    let norm_tool = normalize_tool_name(tool_name);
    let is_fast_run_checks =
        norm_tool == "mcp_agy-fast_fast_run_checks" || norm_tool == "fast_run_checks";
    let (verify_cmd, matched_extra) = if let Some(cmd) = is_verification_tool_call(tool_name, args)
    {
        (Some(cmd), false)
    } else if let Some(cmd) = extract_shell_command_str(tool_name, args)
        .filter(|cmd| cfg.matches_extra_verify_command(cmd))
        .map(|cmd| truncate_chars(cmd, 240))
    {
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
                    let _ = store.record_pending_verification(cid, psid, &cmd_summary);
                }
            }
            ShellOutcome::Terminal => {
                let scope = if is_fast_run_checks || matched_extra {
                    crate::context::VerifyScope::Universal
                } else {
                    let raw_cmd = extract_shell_command_str(tool_name, args).unwrap_or(&cmd_summary);
                    crate::context::infer_verify_command_scope(raw_cmd)
                };
                let (_, ver_status) = store.record_verification_scoped(
                    cid,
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
    }

    let raw_args = tool_call.get("args");
    if let Some(steps) = extract_update_steps(tool_name, raw_args, has_error) {
        let _ = store.record_plan_steps(cid, steps);
    }
    let default_repo = detect_repo_from_git_config(&effective_ws, payload_cwd);
    let _ = crate::routing::maybe_update_catalog_from_tool_call(
        tool_name,
        raw_args,
        tool_response,
        has_error,
        state_dir,
    );
    let _ = maybe_update_milestone_cache_from_tool_call_with_repo(
        tool_name,
        raw_args,
        tool_response,
        has_error,
        state_dir,
        default_repo.as_deref(),
    );
    let _ = maybe_update_work_cache_from_tool_call_with_repo(
        tool_name,
        raw_args,
        tool_response,
        has_error,
        state_dir,
        default_repo.as_deref(),
    );
    let pr_events = detect_pr_or_review_tool_events(tool_name, args, tool_response, has_error);
    let issue_events = detect_issue_tool_events_with_repo(
        tool_name,
        raw_args,
        tool_response,
        has_error,
        default_repo.as_deref(),
    );
    let swarm_event = detect_swarm_tool_call(tool_name, raw_args, tool_response, has_error);
    if !pr_events.is_empty() || !issue_events.is_empty() || swarm_event.is_some() {
        if let Some(_lock) = store.lock_for(cid) {
            let (mut state, status) = store.load(cid);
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
                    let eff_ws = if payload_ws.is_empty() {
                        state.workspace_paths.as_slice()
                    } else {
                        payload_ws.as_slice()
                    };
                    apply_swarm_event_with_workspaces(&mut state.swarm, ev, eff_ws, payload_cwd);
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
                if !payload_ws.is_empty() {
                    state.workspace_paths = payload_ws;
                }
                state.phase = state.compute_phase().to_string();
                let _ = store.save(&mut state);
            }
        }
    }

    if !metric_events.is_empty() {
        metrics.record_many(&metric_events);
    }
    json!({})
}

fn clear_pending_continuation_fail_open(payload: &Value, state_dir: Option<&Path>) {
    let Some(cid) = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return;
    };
    let store = BoulderStore::new(state_dir);
    let Some(_lock) = store.lock_for(cid) else {
        return;
    };
    let (mut state, status) = store.load(cid);
    if status == LoadStatus::Ok
        && state.pending_continuation
        && !load_hook_config(payload, &state.workspace_paths).disabled
    {
        state.pending_continuation = false;
        let _ = store.save(&mut state);
    }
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
        clear_pending_continuation_fail_open(payload, state_dir);
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopFailOpen]);
        return json!({});
    }
    match payload.get("error") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(_) => {
            clear_pending_continuation_fail_open(payload, state_dir);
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

    // Guard 4a: harness notification immunity (eliminates stale post-merge / PR-update traps).
    if state.turn_is_harness_notification && state.edited_this_turn.is_empty() {
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record(MetricEvent::StopTotal);
        return json!({});
    }

    let artifact_dir = payload
        .get("artifactDirectoryPath")
        .and_then(|v| v.as_str());
    let effective_ws = if payload_ws.is_empty() {
        state.workspace_paths.as_slice()
    } else {
        payload_ws.as_slice()
    };
    let dirty_files: Vec<&str> = state
        .dirty_files
        .iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.is_empty()
                && !cfg.is_path_ignored(s)
                && !is_ephemeral_or_external_edit_path(s, artifact_dir, effective_ws, payload_cwd)
        })
        .collect();
    let background_running = payload.get("fullyIdle").and_then(|v| v.as_bool()) == Some(false);
    let pending_items: Vec<&crate::state::ChecklistItem> =
        state.checklist.iter().filter(|i| !i.done).collect();
    let extra_reasons = collect_extra_stop_reasons(
        &state,
        &cfg,
        artifact_dir,
        effective_ws,
        payload_cwd,
        state_dir,
        background_running,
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

    // Guard 4: read-only turn with no dirty files, no pending items, and no extra/PR blockers
    // exits immediately even if state.active == true and fullyIdle == false.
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
        if state.pending_continuation {
            state.pending_continuation = false;
            state.phase = state.compute_phase().to_string();
            let _ = store.save(&mut state);
        }
        drop(_lock);
        metrics.record_many(&[MetricEvent::StopTotal, MetricEvent::StopLoopBreakerHit]);
        return json!({});
    }

    // Guard 6: clean idle allowed to stop immediately.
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
    // Async-wait awareness: allow Turn 1 to park on swarm_wait / async delegates
    // when no local edits, pending items, or gate blockers remain.
    if background_running && !(state.swarm.has_in_flight_async() && reasons.is_empty()) {
        reasons.insert(0, "background task is still running (fullyIdle=false)".to_string());
    }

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
    if escalation_hint.is_some() {
        if let Some(primary) = reasons.first() {
            state.record_compound_note(primary);
        }
    }
    let next_count = effective + 1;
    state.continuation_count = next_count;
    state.pending_continuation = true;
    state.active_blockers = reasons.clone();
    state.phase = state.compute_phase().to_string();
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
        "pretooluse" => handle_pre_tool_use(payload, state_dir),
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

        // 1. Default config preserves Gemini-only lineup with zero DeepSeek/opencode/delegate_task.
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

        // 2. Explicit hybrid mode with cold cache emits dynamic discovery hint (zero hardcoded version).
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
        assert!(!cold_msg.contains("Codex") && !cold_msg.contains("Claude"), "{}", cold_msg);

        // 3. Cached catalog dynamically resolves newest DeepSeek versions in hybrid mode.
        let store = crate::routing::CatalogStore::new(Some(&state_dir));
        let mut cat = crate::routing::ModelCatalog::default();
        crate::routing::merge_catalog_providers(
            &mut cat,
            vec![crate::routing::DiscoveredProvider {
                driver_kind: "opencode".to_string(),
                available: true,
                models: vec![
                    "opencode/other-gemini-model".to_string(),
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
        assert!(!warm_msg.contains("other-gemini-model"), "{}", warm_msg);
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
        assert!(!ds_msg.contains("role:'review'"), "{}", ds_msg);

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

    #[test]
    fn defect1_detect_tool_result_error_and_post_tool_use_guards() {
        // Top-level error / tool_error checks.
        assert_eq!(detect_tool_result_error(&json!({}), None, false), (false, String::new()));
        assert_eq!(
            detect_tool_result_error(&json!({"error": "", "tool_error": null}), None, true),
            (false, String::new())
        );
        assert_eq!(
            detect_tool_result_error(&json!({"error": false}), None, false),
            (false, String::new())
        );
        assert!(detect_tool_result_error(&json!({"error": "boom"}), None, false).0);
        assert!(detect_tool_result_error(&json!({"tool_error": "denied"}), None, false).0);

        // Structured object & metadata & stringified JSON & MCP content[i].text.
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"exit_code": 1})), true).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"returncode": 2})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"exitCode": 127})), false).0);
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!({"metadata": {"exit_code": 101}})),
            true
        )
        .0);
        assert!(!detect_tool_result_error(
            &json!({}),
            Some(&json!({"exit_code": 0, "output": "Command exited with code 1"})),
            true
        )
        .0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"isError": true})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"is_error": true})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"success": false})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"ok": false})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"status": "FAILED"})), false).0);
        assert!(detect_tool_result_error(&json!({}), Some(&json!({"status": "error"})), false).0);
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!({"error": "write failed"})),
            false
        )
        .0);
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!("{\"isError\": true}")),
            false
        )
        .0);
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!({"content": [{"type": "text", "text": "{\"success\": false}"}]})),
            false
        )
        .0);

        // Shell plain-text header checks (first 3 non-empty lines, stop at Command output: / ---).
        for err_text in [
            "Command exited with code 1.\n\nCommand output:\nfail",
            "Exited with code 2\n",
            "Exit status 127",
            "Exit code: 3",
            "작업 실패\nCommand exited with code 101.\n",
        ] {
            assert!(
                detect_tool_result_error(&json!({}), Some(&json!(err_text)), true).0,
                "expected shell error for: {:?}",
                err_text
            );
            assert!(
                !detect_tool_result_error(&json!({}), Some(&json!(err_text)), false).0,
                "non-shell must not match plain text: {:?}",
                err_text
            );
        }
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!({"output": "Command exited with code 2.\n\nCommand output:\nerr"})),
            true
        )
        .0);
        assert!(detect_tool_result_error(
            &json!({}),
            Some(&json!({"content": [{"type": "text", "text": "Exit status 1\nCommand output:\nfail"}]})),
            true
        )
        .0);

        for ok_text in [
            "Command exited with code 0.\n\nCommand output:\nCommand exited with code 1",
            "---\nCommand exited with code 1",
            "Command output:\nExit status 2",
            "line 1\nline 2\nline 3\nCommand exited with code 1",
            "exit code 0",
            "noexit code 1",
        ] {
            assert!(
                !detect_tool_result_error(&json!({}), Some(&json!(ok_text)), true).0,
                "expected ok for: {:?}",
                ok_text
            );
        }

        // End-to-end PostToolUse: failed edit not recorded; failed shell verification keeps dirty.
        let td = TestDir::new("defect1");
        let store = BoulderStore::new(Some(&td.0));
        let cid = "c-d1";
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "src/bad.rs"}},
                "toolResult": {"isError": true}
            }),
            Some(&td.0),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "src/good.rs"}},
                "toolResult": {"success": true}
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(cid).0.dirty_files, vec!["src/good.rs"]);

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": "Command exited with code 101.\n\nCommand output:\ntest failed"
            }),
            Some(&td.0),
        );
        let st = store.load(cid).0;
        assert_eq!(st.last_verification_ok, Some(false));
        assert_eq!(st.dirty_files, vec!["src/good.rs"]);

        // Code 0 with body mentioning "Command exited with code 1" clears dirty files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": "Command exited with code 0.\n\nCommand output:\nCommand exited with code 1"
            }),
            Some(&td.0),
        );
        let st_ok = store.load(cid).0;
        assert_eq!(st_ok.last_verification_ok, Some(true));
        assert!(st_ok.dirty_files.is_empty());
    }

    #[test]
    fn defect2_ephemeral_and_external_paths_filtered_on_write_and_read() {
        let ws = vec!["/tmp/test-workspace".to_string()];
        let art = Some("/tmp/test-workspace/artifacts");

        // Priority 1: empty path.
        assert!(is_ephemeral_or_external_edit_path("", art, &ws, None));
        assert!(is_ephemeral_or_external_edit_path("   ", art, &ws, None));

        // Priority 2: artifact_dir and brain markers (always true, even inside workspace).
        assert!(is_ephemeral_or_external_edit_path(
            "/tmp/test-workspace/artifacts/plan.md",
            art,
            &ws,
            None
        ));
        assert!(is_ephemeral_or_external_edit_path(
            "/tmp/test-workspace/src/../artifacts/./notes.md",
            art,
            &ws,
            None
        ));
        for brain in [
            "/var/data/antigravity-acp/brain/conv1/task.md",
            "/var/data/antigravity/brain/conv1/task.md",
            "/var/data/antigravity-cli/brain/conv1/task.md",
            "/var/data/antigravity-ide/brain/conv1/task.md",
        ] {
            assert!(is_ephemeral_or_external_edit_path(brain, None, &ws, None));
        }

        // Priority 3: inside workspace root -> false (even under /tmp/); outside -> true.
        assert!(!is_ephemeral_or_external_edit_path(
            "/tmp/test-workspace/src/hooks.rs",
            art,
            &ws,
            None
        ));
        assert!(is_ephemeral_or_external_edit_path(
            "/tmp/test-workspace-other/src/hooks.rs",
            art,
            &ws,
            None
        ));
        assert!(is_ephemeral_or_external_edit_path(
            "/tmp/pr-body.md",
            art,
            &ws,
            None
        ));
        assert!(is_ephemeral_or_external_edit_path(
            "/opt/user/.agents/rules.md",
            art,
            &ws,
            None
        ));

        // Priority 4: relative path or empty workspace roots -> false.
        assert!(!is_ephemeral_or_external_edit_path("src/hooks.rs", art, &ws, None));
        assert!(!is_ephemeral_or_external_edit_path("/tmp/pr-body.md", None, &[], None));

        // End-to-end PostToolUse filters external/ephemeral paths.
        let td = TestDir::new("defect2");
        let ws_dir = td.0.join("repo");
        let art_dir = td.0.join("art");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::create_dir_all(&art_dir).unwrap();
        let ws_str = ws_dir.to_string_lossy().into_owned();
        let art_str = art_dir.to_string_lossy().into_owned();
        let cid = "c-d2";

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws_str],
                "artifactDirectoryPath": art_str,
                "toolCall": {"name": "write_file", "args": {"Path": "/tmp/pr-body.md"}}
            }),
            Some(&td.0),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws_str],
                "artifactDirectoryPath": art_str,
                "toolCall": {"name": "write_file", "args": {"Path": format!("{}/scratch.md", art_str)}}
            }),
            Some(&td.0),
        );
        assert!(BoulderStore::new(Some(&td.0)).load(cid).0.dirty_files.is_empty());

        // Pre-existing state containing only ephemeral/external dirty paths auto-heals in Stop & SessionStart.
        let store = BoulderStore::new(Some(&td.0));
        store.record_edit(
            "c-d2-heal",
            &[
                "/tmp/pr-body.md".to_string(),
                "/var/data/antigravity-acp/brain/cid/notes.md".to_string(),
            ],
            Some(&[ws_str.clone()]),
        );
        assert_eq!(
            handle_session_start(
                &json!({"conversationId": "c-d2-heal", "workspacePaths": [ws_str]}),
                Some(&td.0)
            ),
            json!({})
        );
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": "c-d2-heal",
                    "workspacePaths": [ws_str],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                }),
                Some(&td.0)
            ),
            json!({})
        );
    }

    #[test]
    fn defect3_errexit_multiclause_and_expanded_verification_parser() {
        // parse_set_errexit_toggle
        assert_eq!(parse_set_errexit_toggle("set -e"), Some(true));
        assert_eq!(parse_set_errexit_toggle("set -euo pipefail"), Some(true));
        assert_eq!(parse_set_errexit_toggle("set -eo pipefail"), Some(true));
        assert_eq!(parse_set_errexit_toggle("set -o errexit"), Some(true));
        assert_eq!(parse_set_errexit_toggle("set +e"), Some(false));
        assert_eq!(parse_set_errexit_toggle("set +o errexit"), Some(false));
        assert_eq!(parse_set_errexit_toggle("set -e +e"), Some(false));
        assert_eq!(parse_set_errexit_toggle("set -o pipefail"), None);
        assert_eq!(parse_set_errexit_toggle("set -eopipefail"), None);
        assert_eq!(parse_set_errexit_toggle("(set -e)"), None);
        assert_eq!(parse_set_errexit_toggle("set -- -e"), None);

        // Multi-clause under errexit accepted.
        for ok in [
            "set -euo pipefail\ncargo test\ngit status",
            "set -e\ncargo check\necho done",
            "set -euo pipefail\ncargo test 2>&1 | tail -5\ngit status",
            "set -o errexit\npytest tests/\ngit diff --stat",
            "set -e; set -o pipefail; cargo clippy | tail -5; echo ok",
        ] {
            assert!(
                final_clause_guarantees_verification(ok),
                "expected errexit verification accepted: {}",
                ok
            );
        }

        // Unsafe or disabled errexit rejected.
        for bad in [
            "set -o pipefail; set +e; cargo test; echo done",
            "set -e; set +o errexit; cargo test; echo done",
            "set -e; cargo test | tail -5; git status",
            "set -e; cargo test || true; git status",
            "set -e; ! cargo test; git status",
            "true || set -e; cargo test; echo done",
            "if true; then set -e; fi; cargo test; echo done",
            "(set -e); cargo test; echo done",
            "cargo test; echo done",
            "set -o pipefail; cargo test | tail -5; echo done",
        ] {
            assert!(
                !final_clause_guarantees_verification(bad),
                "expected verification rejected: {}",
                bad
            );
        }

        // Expanded prefix unwrapping & verification tools.
        for cmd in [
            "npx -y playwright test",
            "bunx vitest run",
            "uv run --directory backend --with pytest pytest tests/",
            "uv run -C app --python 3.12 ruff check .",
            "poetry run mypy src/",
            "pnpm exec tsc --noEmit",
            "yarn exec eslint src/",
            "npm exec -- jest",
            "mise exec -- cargo nextest run",
            "timeout 60s cargo test",
            "timeout -k 5 30 ty check",
            "cargo +nightly clippy --all-targets",
            "python3.12 -m py_compile app.py",
            "shellcheck scripts/deploy.sh",
            "golangci-lint run",
            "bun test",
            "bun run type-check",
            "npm run test:unit",
            "pnpm --filter web run ci-typecheck",
            "yarn validate_schema",
            "make -C subdir ci-typecheck",
            "make -j 4 validate-gitops-render",
            "make -j test-full",
            "just --justfile Justfile verify_all",
            "deno test",
            "deno check mod.ts",
            "deno lint",
            "node --test",
            "node --check index.js",
            "node -c index.js",
            "helm lint charts/app",
            "helm template charts/app",
            "terraform validate",
            "tofu -chdir=infra test",
            "bash -n scripts/run.sh",
            "sh -n scripts/run.sh",
            "biome lint src/",
            "mvn -B check",
            "gradle test",
        ] {
            assert!(
                final_clause_guarantees_verification(cmd),
                "expected verification tool recognized: {}",
                cmd
            );
        }

        for non_verify in [
            "make -C test clean",
            "make clean",
            "npm install",
            "bun dev",
            "bash -c \"test -n foo\"",
            "echo pytest",
            "git checkout main",
            "cargo fmt",
        ] {
            assert!(
                !final_clause_guarantees_verification(non_verify),
                "expected non-verification command rejected: {}",
                non_verify
            );
        }
    }

    #[test]
    fn defect5_harness_notifications_and_guard4_active_readonly_stop() {
        let td = TestDir::new("defect5");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("art");
        let art_str = art_dir.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));

        // 1. PrMerged updates state.pr, clears active when clean, preserves goal, returns {}, and debounces.
        let cid = "c-merged";
        store
            .init_boulder(cid, "Original Goal", &[], "ultrawork", 3, &[])
            .unwrap();
        let (mut st, _) = store.load(cid);
        st.pr.number = Some(42);
        st.pr.repo = "owner/repo".to_string();
        st.pr.state = "OPEN".to_string();
        store.save(&mut st).unwrap();

        let out = handle_pre_invocation(
            &json!({
                "conversationId": cid,
                "artifactDirectoryPath": art_str,
                "invocationNum": 0,
                "initialNumSteps": 5,
                "lastUserInput": "Pull request #42 (https://github.com/owner/repo/pull/42) was merged."
            }),
            Some(&state_dir),
        );
        assert_eq!(out, json!({}));
        let st_after = store.load(cid).0;
        assert_eq!(st_after.pr.state, "MERGED");
        assert_eq!(st_after.goal, "Original Goal");
        assert!(st_after.turn_read_only);
        assert_eq!(st_after.turn_intent, "read_only");
        assert!(!st_after.active);

        // 2. PrClosed updates state.pr, preserves goal, sets read_only.
        let cid_closed = "c-closed";
        store
            .init_boulder(cid_closed, "Keep Goal", &[], "boulder", 3, &[])
            .unwrap();
        assert_eq!(
            handle_pre_invocation(
                &json!({
                    "conversationId": cid_closed,
                    "artifactDirectoryPath": art_str,
                    "invocationNum": 0,
                    "initialNumSteps": 1,
                    "lastUserInput": "Pull request #17 (https://github.com/owner/repo/pull/17) was closed."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        let st_closed = store.load(cid_closed).0;
        assert_eq!(st_closed.pr.state, "CLOSED");
        assert_eq!(st_closed.goal, "Keep Goal");
        assert!(st_closed.turn_read_only);

        // 3. Guard 4 fix: active=true + turn_read_only=true + fullyIdle=false + no blockers exits immediately!
        assert!(st_closed.active);
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": cid_closed,
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": false
                }),
                Some(&state_dir),
            ),
            json!({})
        );

        // 4. PrUpdate without failure -> read_only; with failure -> single/ops (no auto_swarm, no goal overwrite).
        let cid_upd = "c-upd";
        store
            .init_boulder(cid_upd, "Main Goal", &[], "boulder", 3, &[])
            .unwrap();
        assert_eq!(
            handle_pre_invocation(
                &json!({
                    "conversationId": cid_upd,
                    "artifactDirectoryPath": art_str,
                    "invocationNum": 0,
                    "initialNumSteps": 2,
                    "lastUserInput": "Update on pull request #12 (https://github.com/owner/repo/pull/12):\nNew review comment on src/a.rs and src/b.rs."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        assert!(store.load(cid_upd).0.turn_read_only);

        let fail_out = handle_pre_invocation(
            &json!({
                "conversationId": cid_upd,
                "artifactDirectoryPath": art_str,
                "invocationNum": 0,
                "initialNumSteps": 3,
                "lastUserInput": "Update on pull request #12 (https://github.com/owner/repo/pull/12):\nChecks failed on src/a.rs and src/b.rs."
            }),
            Some(&state_dir),
        );
        assert_eq!(fail_out, json!({}));
        let st_fail = store.load(cid_upd).0;
        assert_eq!(st_fail.goal, "Main Goal");
        assert_eq!(st_fail.turn_intent, "single");
        assert!(!st_fail.turn_read_only);

        // 5. SessionResume preserves goal/mode and sets read_only.
        let cid_res = "c-resume";
        store
            .init_boulder(cid_res, "Resume Goal", &[], "ultrawork", 3, &[])
            .unwrap();
        assert_eq!(
            handle_pre_invocation(
                &json!({
                    "conversationId": cid_res,
                    "artifactDirectoryPath": art_str,
                    "invocationNum": 0,
                    "initialNumSteps": 4,
                    "lastUserInput": "Continue where you left off. Your last turn was cut short."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        let st_res = store.load(cid_res).0;
        assert_eq!(st_res.goal, "Resume Goal");
        assert_eq!(st_res.mode, "ultrawork");
        assert!(st_res.turn_read_only);

        // 6. DelegatedTaskUpdate updates delegate status and preserves goal.
        let cid_del = "c-del";
        store
            .init_boulder(cid_del, "Delegate Goal", &[], "auto_swarm", 3, &[])
            .unwrap();
        let (mut st_del, _) = store.load(cid_del);
        st_del.swarm.delegates.push(crate::swarm::DelegatedChild {
            task_id: "del-99".to_string(),
            title: "worker".to_string(),
            role: "implement".to_string(),
            isolation: "worktree".to_string(),
            provider: "opencode".to_string(),
            model: "deepseek".to_string(),
            status: "running".to_string(),
            owned_paths: vec![],
            updated_at: 0.0,
        });
        store.save(&mut st_del).unwrap();

        assert_eq!(
            handle_pre_invocation(
                &json!({
                    "conversationId": cid_del,
                    "artifactDirectoryPath": art_str,
                    "invocationNum": 0,
                    "initialNumSteps": 5,
                    "lastUserInput": "Delegated task del-99 completed successfully."
                }),
                Some(&state_dir),
            ),
            json!({})
        );
        let st_del_after = store.load(cid_del).0;
        assert_eq!(st_del_after.goal, "Delegate Goal");
        assert_eq!(st_del_after.swarm.delegates[0].status, "completed");
        assert!(st_del_after.turn_read_only);

        // 7. InterThreadMessage classifies inner body and uses body for goal (never wrapper prefix).
        let cid_it = "c-inter";
        let it_out = handle_pre_invocation(
            &json!({
                "conversationId": cid_it,
                "artifactDirectoryPath": art_str,
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "[T3 Code: the agent in T3 thread abc sent this message]\n1. src/a.rs\n2. src/b.rs\n구현해줘"
            }),
            Some(&state_dir),
        );
        assert!(it_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("auto-swarm"));
        let st_it = store.load(cid_it).0;
        assert!(!st_it.goal.contains("[T3 Code:"));
        assert!(st_it.goal.contains("src/a.rs"));
    }

    #[test]
    fn github_milestone_hooks_end_to_end() {
        let td = TestDir::new("milestone");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"require_milestone": true, "inject_github_milestones": true, "milestone_exclude_issues": [99]}"#,
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();
        let cid = "c-ms";

        // 1. Passive cache update via `gh api repos/owner/repo/milestones`.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api repos/owner/repo/milestones"}
                },
                "toolResult": [
                    {
                        "number": 3,
                        "title": "v1.0 마일스톤",
                        "state": "open",
                        "due_on": "2020-01-01T00:00:00Z",
                        "open_issues": 2,
                        "closed_issues": 5
                    }
                ]
            }),
            Some(&state_dir),
        );
        let cache = MilestoneCacheStore::new(Some(&state_dir)).load().unwrap();
        assert!(cache.find_repo("owner/repo").is_some());

        // 2. PreInvocation injects `[milestone]` hint even for a `single` intent prompt.
        let pre = handle_pre_invocation(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreInvocation", &pre).is_empty());
        let pre_msg = pre["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(pre_msg.contains("[milestone]"), "pre_msg: {}", pre_msg);
        assert!(pre_msg.contains("required"), "pre_msg: {}", pre_msg);
        assert!(pre_msg.contains("#3"), "pre_msg: {}", pre_msg);

        // 3. Link issue #10 and open PR #20 (both missing milestone -> Stop blocks).
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue create --title bug --body body"}
                },
                "toolResult": "https://github.com/owner/repo/issues/10"
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr create --title fix --body \"Closes #10\""}
                },
                "toolResult": "https://github.com/owner/repo/pull/20"
            }),
            Some(&state_dir),
        );
        let stop_blocked = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_blocked["decision"], "continue");
        let reason = stop_blocked["reason"].as_str().unwrap();
        assert!(reason.contains("milestone required"), "reason: {}", reason);
        assert!(reason.contains("#10"), "reason: {}", reason);
        assert!(reason.contains("PR #20"), "reason: {}", reason);

        // 4. Assign milestone #3 to issue #10 -> must NOT mirror onto PR #20.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/owner/repo/issues/10 -F milestone=3"}
                },
                "toolResult": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        let st_mid = BoulderStore::new(Some(&state_dir)).load(cid).0;
        assert_eq!(st_mid.issues.linked[0].milestone_number, Some(3));
        assert_eq!(st_mid.pr.milestone_number, None);

        // 5. Assign milestone #3 to PR #20 via issues/20 REST endpoint -> mirrors onto state.pr!
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/owner/repo/issues/20 -F milestone=3"}
                },
                "toolResult": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        let st_done = BoulderStore::new(Some(&state_dir)).load(cid).0;
        assert_eq!(st_done.pr.milestone_number, Some(3));

        // 6. SessionStart summary includes `milestone=#3`.
        let ss = handle_session_start(
            &json!({"conversationId": cid, "workspacePaths": [ws]}),
            Some(&state_dir),
        );
        let ss_msg = ss["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(ss_msg.contains("milestone=#3"), "ss_msg: {}", ss_msg);

        // 7. Stop now passes!
        let stop_ok = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_ok, json!({}));
    }

    #[test]
    fn milestone_auto_enforce_opt_out_cold_stale_and_parity() {
        let td = TestDir::new("ms-auto");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();

        // 1. Cold cache (no .agentworkflow.json, no _milestones_cache.json) emits cold hint.
        let pre_cold = handle_pre_invocation(
            &json!({
                "conversationId": "c-cold",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        let cold_msg = pre_cold["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(cold_msg.contains("cache missing"), "cold_msg: {}", cold_msg);
        assert!(
            !cold_msg.contains("required |"),
            "auto mode cold hint should not claim required before cache exists: {}",
            cold_msg
        );

        // 2. Seed open milestones into cache -> auto-enforce activates WITHOUT `.agentworkflow.json`!
        let ms_store = MilestoneCacheStore::new(Some(&state_dir));
        assert!(ms_store.upsert_repo_nonblocking(
            "owner/repo",
            vec![
                crate::github::MilestoneInfo {
                    number: 1,
                    title: "M1".to_string(),
                    state: "open".to_string(),
                    due_on: String::new(),
                    open_issues: 1,
                    closed_issues: 0,
                    description: String::new(),
                },
                crate::github::MilestoneInfo {
                    number: 2,
                    title: "M2".to_string(),
                    state: "open".to_string(),
                    due_on: String::new(),
                    open_issues: 1,
                    closed_issues: 0,
                    description: String::new(),
                },
            ],
        ));

        let cid = "c-auto";
        // Open PR #30 with `Closes #10` and milestone #1 while issue #10 has milestone #2 -> parity block!
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue create --title bug --body body --milestone 2"}
                },
                "toolResult": "https://github.com/owner/repo/issues/10"
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr create --title fix --body \"Closes #10\" --milestone 1"}
                },
                "toolResult": "https://github.com/owner/repo/pull/30"
            }),
            Some(&state_dir),
        );

        let stop_mismatch = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_mismatch["decision"], "continue");
        let reason = stop_mismatch["reason"].as_str().unwrap();
        assert!(
            reason.contains("mismatch") || reason.contains("PR #30"),
            "expected PR <-> Closes mismatch: {}",
            reason
        );

        // 3. Explicit `require_milestone: false` disables auto-enforce cleanly.
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"require_milestone": false}"#,
        )
        .unwrap();
        let stop_opt_out = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_opt_out, json!({}));

        // 4. Stale cache directive hint when updated_at is older than TTL.
        fs::remove_file(repo_dir.join(".agentworkflow.json")).unwrap();
        let cache_path = state_dir.join(crate::github::MILESTONES_CACHE_FILE);
        let mut cache_val: Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        cache_val["repos"][0]["updated_at"] = json!(1.0);
        fs::write(&cache_path, serde_json::to_string(&cache_val).unwrap()).unwrap();
        let pre_stale = handle_pre_invocation(
            &json!({
                "conversationId": "c-stale",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        let stale_msg = pre_stale["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(stale_msg.contains("stale:"), "stale_msg: {}", stale_msg);
        assert!(stale_msg.contains("required"), "stale_msg: {}", stale_msg);
    }

    #[test]
    fn unnumbered_issue_does_not_bypass_open_pr_and_link_pr_placeholder_flow() {
        let td = TestDir::new("ms-mirror");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:owner/repo.git\n",
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();
        assert!(MilestoneCacheStore::new(Some(&state_dir)).upsert_repo_nonblocking(
            "owner/repo",
            vec![crate::github::MilestoneInfo {
                number: 4,
                title: "M4".to_string(),
                state: "open".to_string(),
                due_on: String::new(),
                open_issues: 1,
                closed_issues: 0,
                description: String::new(),
            }],
        ));

        let cid = "c-mirror";
        // Create unnumbered OPEN PR (no URL in response).
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "pull_request_create",
                    "args": {"title": "feat: new"}
                },
                "toolResult": {"ok": true}
            }),
            Some(&state_dir),
        );
        // Create unnumbered issue with milestone=4 -> MUST NOT mirror onto unrelated open PR!
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "create_issue",
                    "args": {"title": "unrelated issue", "milestone": 4}
                },
                "toolResult": {"ok": true}
            }),
            Some(&state_dir),
        );
        let st_mid = BoulderStore::new(Some(&state_dir)).load(cid).0;
        assert_eq!(st_mid.pr.milestone_number, None);

        // Stop still blocks because open PR has no milestone.
        let blocked = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(blocked["decision"], "continue");

        // Backfill PR #55 via `tool_call(link_pull_request)`, then assign via `gh api repos/{owner}/{repo}/issues/55`!
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "mcp_t3-code_tool_call",
                    "args": {
                        "name": "link_pull_request",
                        "arguments": "{\"pullRequestUrl\": \"https://github.com/owner/repo/pull/55\"}"
                    }
                },
                "toolResult": {"ok": true}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh api -X PATCH repos/{owner}/{repo}/issues/55 -F milestone=4"}
                },
                "toolResult": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        let st_after = BoulderStore::new(Some(&state_dir)).load(cid).0;
        assert_eq!(st_after.pr.number, Some(55));
        assert_eq!(st_after.pr.milestone_number, Some(4));

        // Stop now passes!
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": cid,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                }),
                Some(&state_dir),
            ),
            json!({})
        );
    }

    #[test]
    fn node_flag_parsing_and_errexit_chained_control_flow() {
        // Node verifier flag parsing: reject script flags after positional / `-e` / `--`, accept leading flags.
        assert!(!segment_is_verification("node scripts/app.js -c cfg.json"));
        assert!(!segment_is_verification("node -e \"console.log(1)\" -- -c"));
        assert!(!segment_is_verification("node -C development app.js"));
        assert!(!segment_is_verification("node -- -c"));
        assert!(segment_is_verification("node --test tests/a.test.js"));
        assert!(segment_is_verification("node -r dotenv/config --check app.js"));
        assert!(segment_is_verification("node --env-file .env -c app.js"));

        // `cd repo && if [ -f run.sh ]; then pytest; fi; echo done` must NOT treat conditional `pytest` as verified.
        let conditional = "set -e\ncd repo && if [ -f run.sh ]; then\n  pytest\nfi\necho done";
        assert!(!final_clause_guarantees_verification(conditional));
        let segs = final_clause_verification_segments(conditional).unwrap();
        assert_eq!(segs, vec!["echo done".to_string()]);
    }

    #[test]
    fn duplicate_directive_korean_english_collision_and_stale_hint() {
        let td = TestDir::new("dup-dir");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
        )
        .unwrap();
        // Silence milestone hints so assertions focus on `[github-dup]`.
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"inject_github_milestones": false, "require_milestone": false}"#,
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();

        let cache_store = GithubWorkCacheStore::new(Some(&state_dir));
        cache_store
            .upsert_repo(
                "owner/repo",
                vec![crate::dup::CachedGithubIssue {
                    number: 12,
                    title: "중복 이슈 및 중복 작업 감지 훅 통합".to_string(),
                    state: "open".to_string(),
                    labels: vec!["enhancement".to_string()],
                    assignees: Vec::new(),
                    milestone_number: None,
                    updated_at: String::new(),
                }],
                vec![crate::dup::CachedGithubPr {
                    number: 44,
                    title: "feat(hooks): duplicate issue and work detection".to_string(),
                    state: "open".to_string(),
                    draft: false,
                    head_ref: "feat/dup-hooks".to_string(),
                    closes_issues: vec![12],
                    assignees: vec!["alice".to_string()],
                    labels: Vec::new(),
                    files: vec!["src/hooks.rs".to_string(), "src/codex.rs".to_string()],
                    updated_at: String::new(),
                }],
            )
            .unwrap();

        // 1. Single-slice Korean overlapping prompt referencing #12 triggers `[github-dup]` with work-collision PR#44.
        let pre_ko = handle_pre_invocation(
            &json!({
                "conversationId": "c-dup-ko",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "#12 중복이슈 및 중복작업 감지 훅 통합 구현해줘"
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreInvocation", &pre_ko).is_empty());
        let msg_ko = pre_ko["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(msg_ko.contains("[github-dup]"), "msg_ko: {}", msg_ko);
        assert!(msg_ko.contains("PR#44(work-collision)"), "msg_ko: {}", msg_ko);
        assert!(msg_ko.contains("#12(dup-issue)"), "msg_ko: {}", msg_ko);
        assert!(!msg_ko.contains("(stale)"), "fresh cache should not be stale: {}", msg_ko);

        // 2. Multi-slice English overlapping prompt also appends `[github-dup]` alongside swarm directive.
        let pre_en = handle_pre_invocation(
            &json!({
                "conversationId": "c-dup-en",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "Implement duplicate issue and work detection in parallel:\n1. src/hooks.rs\n2. src/codex.rs"
            }),
            Some(&state_dir),
        );
        let msg_en = pre_en["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(msg_en.contains("[github-dup]"), "msg_en: {}", msg_en);
        assert!(msg_en.contains("PR#44"), "msg_en: {}", msg_en);

        // 3. Stale work cache adds `(stale)` and `--refresh` guidance.
        let cache_path = state_dir.join(crate::dup::GITHUB_WORK_CACHE_FILE);
        let mut cache_val: Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        cache_val["repos"][0]["updated_at"] = json!(1.0);
        fs::write(&cache_path, serde_json::to_string(&cache_val).unwrap()).unwrap();

        let pre_stale = handle_pre_invocation(
            &json!({
                "conversationId": "c-dup-stale",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "#12 중복 이슈 감지 수정해줘"
            }),
            Some(&state_dir),
        );
        let msg_stale = pre_stale["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(msg_stale.contains("(stale)"), "msg_stale: {}", msg_stale);
        assert!(
            msg_stale.contains("check-dup --refresh"),
            "msg_stale: {}",
            msg_stale
        );

        // 4. Session's own linked assigned/in-progress issue must NOT self-warn active-claim or dup-issue,
        //    while still warning on a competing open PR#44 targeting that issue.
        cache_store
            .upsert_repo(
                "owner/repo",
                vec![crate::dup::CachedGithubIssue {
                    number: 12,
                    title: "중복 이슈 및 중복 작업 감지 훅 통합".to_string(),
                    state: "open".to_string(),
                    labels: vec!["in-progress".to_string()],
                    assignees: vec!["bob".to_string()],
                    milestone_number: None,
                    updated_at: String::new(),
                }],
                vec![crate::dup::CachedGithubPr {
                    number: 44,
                    title: "feat(hooks): duplicate issue and work detection".to_string(),
                    state: "open".to_string(),
                    draft: false,
                    head_ref: "feat/dup-hooks".to_string(),
                    closes_issues: vec![12],
                    assignees: vec!["alice".to_string()],
                    labels: Vec::new(),
                    files: vec!["src/hooks.rs".to_string(), "src/codex.rs".to_string()],
                    updated_at: String::new(),
                }],
            )
            .unwrap();
        let store = BoulderStore::new(Some(&state_dir));
        let (mut linked_state, _) = store.load("c-dup-self");
        linked_state.issues.linked.push(crate::github::LinkedIssue {
            number: 12,
            repo: "owner/repo".to_string(),
            url: "https://github.com/owner/repo/issues/12".to_string(),
            title: "중복 이슈 및 중복 작업 감지 훅 통합".to_string(),
            status: "open".to_string(),
            board_added: false,
            labels: Vec::new(),
            milestone: String::new(),
            milestone_number: None,
            updated_at: 1.0,
        });
        store.save(&mut linked_state).unwrap();

        let pre_self = handle_pre_invocation(
            &json!({
                "conversationId": "c-dup-self",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 2,
                "lastUserInput": "#12 중복 이슈 및 중복 작업 감지 훅 통합 수정해줘"
            }),
            Some(&state_dir),
        );
        let msg_self = pre_self["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(msg_self.contains("PR#44(work-collision)"), "msg_self: {}", msg_self);
        assert!(
            !msg_self.contains("active-claim") && !msg_self.contains("#12(dup-issue)"),
            "own linked issue must not self-match: {}",
            msg_self
        );
    }

    #[test]
    fn duplicate_cold_cache_hint_only_on_issue_pr_intent_or_strict_config() {
        let td = TestDir::new("dup-cold");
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

        // 1. Cold cache + unrelated single-file edit stays completely silent (no noise).
        let pre_quiet = handle_pre_invocation(
            &json!({
                "conversationId": "c-cold-quiet",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        assert_eq!(pre_quiet, json!({}));

        // 2. Cold cache + explicit issue/PR creation intent emits cold hint.
        let pre_intent = handle_pre_invocation(
            &json!({
                "conversationId": "c-cold-intent",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "버그 리포트 새 이슈 생성해줘"
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreInvocation", &pre_intent).is_empty());
        let intent_msg = pre_intent["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(
            intent_msg.contains("[github-dup] work cache missing for owner/repo"),
            "intent_msg: {}",
            intent_msg
        );

        // 3. Cold cache + `require_no_duplicates: true` emits cold hint even on unrelated edits.
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"inject_github_milestones": false, "require_milestone": false, "require_no_duplicates": true}"#,
        )
        .unwrap();
        let pre_strict = handle_pre_invocation(
            &json!({
                "conversationId": "c-cold-strict",
                "workspacePaths": [ws],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "src/hooks.rs 수정해줘"
            }),
            Some(&state_dir),
        );
        let strict_msg = pre_strict["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(
            strict_msg.contains("[github-dup] work cache missing for owner/repo"),
            "strict_msg: {}",
            strict_msg
        );
    }

    #[test]
    fn duplicate_post_tool_use_work_cache_and_stop_gate_ack_and_opt_out() {
        let td = TestDir::new("dup-stop");
        let state_dir = td.0.join("state");
        let repo_dir = td.0.join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(
            repo_dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"inject_github_milestones": false, "require_milestone": false}"#,
        )
        .unwrap();
        let ws = repo_dir.to_string_lossy().into_owned();

        // 1. Passive PostToolUse work-cache update from `Command output:` header-prefixed JSON.
        handle_post_tool_use(
            &json!({
                "conversationId": "c-cache",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh issue list --json number,title,state,labels"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\n[{\"number\": 5, \"title\": \"Fix duplicate PR stop gate validation\", \"state\": \"OPEN\", \"labels\": []}]"
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": "c-cache",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr list --json number,title,state,body,files"}
                },
                "toolResult": "Command exited with code 0.\n\nCommand output:\n[{\"number\": 77, \"title\": \"fix(hooks): address #5\", \"state\": \"OPEN\", \"body\": \"Closes #5\", \"files\": [{\"path\": \"src/hooks.rs\"}, {\"path\": \"src/codex.rs\"}]}]"
            }),
            Some(&state_dir),
        );
        let cache = GithubWorkCacheStore::new(Some(&state_dir)).load().unwrap();
        let snap = cache.find_repo("owner/repo").unwrap();
        assert_eq!(snap.issues.len(), 1);
        assert_eq!(snap.prs.len(), 1);
        assert_eq!(snap.prs[0].number, 77);
        assert_eq!(snap.prs[0].closes_issues, vec![5]);
        assert_eq!(snap.prs[0].files, vec!["src/hooks.rs", "src/codex.rs"]);

        // 2. Stop auto-block on duplicate open PR closing the same linked issue (#5).
        let cid_pr = "c-stop-pr";
        let store = BoulderStore::new(Some(&state_dir));
        let (mut st_pr, _) = store.load(cid_pr);
        st_pr.workspace_paths = vec![ws.clone()];
        st_pr.issues.linked.push(crate::github::LinkedIssue {
            number: 5,
            repo: "owner/repo".to_string(),
            url: "https://github.com/owner/repo/issues/5".to_string(),
            title: "Fix duplicate PR stop gate validation".to_string(),
            status: "OPEN".to_string(),
            board_added: false,
            milestone: String::new(),
            milestone_number: None,
            labels: Vec::new(),
            updated_at: 0.0,
        });
        store.save(&mut st_pr).unwrap();

        let blk_pr = handle_stop(
            &json!({
                "conversationId": cid_pr,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(blk_pr["decision"], "continue");
        let pr_reason = blk_pr["reason"].as_str().unwrap();
        assert!(pr_reason.contains("open PR #77"), "pr_reason: {}", pr_reason);

        // Ack PR #77 unblocks Stop cleanly.
        let (mut st_pr_ack, _) = store.load(cid_pr);
        st_pr_ack.issues.acked_duplicate_numbers.push(77);
        st_pr_ack.continuation_count = 0;
        store.save(&mut st_pr_ack).unwrap();
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": cid_pr,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                }),
                Some(&state_dir),
            ),
            json!({})
        );

        // 3. Stop auto-block on >= 2 overlapping dirty files with open PR #77.
        let cid_files = "c-stop-files";
        store.record_edit(
            cid_files,
            &[
                format!("{}/src/hooks.rs", ws),
                format!("{}/src/codex.rs", ws),
            ],
            Some(&[ws.clone()]),
        );
        let blk_files = handle_stop(
            &json!({
                "conversationId": cid_files,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(blk_files["decision"], "continue");
        let files_reason = blk_files["reason"].as_str().unwrap();
        assert!(
            files_reason.contains("open PR #77 overlaps 2 dirty files"),
            "files_reason: {}",
            files_reason
        );

        // 4. Stop auto-block on newly filed duplicate issue (#20 duplicating older open issue #5).
        let cid_issue = "c-stop-issue";
        let (mut st_issue, _) = store.load(cid_issue);
        st_issue.workspace_paths = vec![ws.clone()];
        st_issue.issues.linked.push(crate::github::LinkedIssue {
            number: 20,
            repo: "owner/repo".to_string(),
            url: "https://github.com/owner/repo/issues/20".to_string(),
            title: "Fix duplicate PR stop gate validation".to_string(),
            status: "OPEN".to_string(),
            board_added: false,
            milestone: String::new(),
            milestone_number: None,
            labels: Vec::new(),
            updated_at: 0.0,
        });
        store.save(&mut st_issue).unwrap();

        let blk_issue = handle_stop(
            &json!({
                "conversationId": cid_issue,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(blk_issue["decision"], "continue");
        let issue_reason = blk_issue["reason"].as_str().unwrap();
        assert!(
            issue_reason.contains("linked issue #20") && issue_reason.contains("#5"),
            "issue_reason: {}",
            issue_reason
        );

        // 5. Explicit `require_no_duplicates: false` opts out cleanly.
        fs::write(
            repo_dir.join(".agentworkflow.json"),
            r#"{"inject_github_milestones": false, "require_milestone": false, "require_no_duplicates": false}"#,
        )
        .unwrap();
        let (mut st_issue_reset, _) = store.load(cid_issue);
        st_issue_reset.continuation_count = 0;
        store.save(&mut st_issue_reset).unwrap();
        assert_eq!(
            handle_stop(
                &json!({
                    "conversationId": cid_issue,
                    "workspacePaths": [ws],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": true
                }),
                Some(&state_dir),
            ),
            json!({})
        );
    }

    #[test]
    fn bug6_rejects_non_exec_flags_and_preserves_valid_flags() {
        let rejected = [
            "cargo test --help",
            "cargo test -h",
            "cargo --version",
            "cargo -V",
            "cargo test --no-run",
            "cargo test --list",
            "cargo test -- --list",
            "cargo test -- --help",
            "cargo test -- -h",
            "pytest --help",
            "pytest -h",
            "pytest --version",
            "pytest -V",
            "pytest --collect-only",
            "pytest --co",
            "pytest --fixtures",
            "pytest --markers",
            "python -m pytest --collect-only",
            "python3 -m pytest --co",
            "python3.12 -m pytest --fixtures",
            "python -m pytest --markers",
            "python -m pytest -V",
            "python -m pytest -h",
            "make -n test",
            "make --just-print test",
            "make --dry-run test",
            "make --recon test",
            "make --list test",
            "just -n test",
            "just -l test",
            "just --list test",
            "just --dry-run test",
            "just --summary test",
            "just --dump test",
            "just --just-print test",
            "just --recon test",
            "npm test --dry-run",
            "pnpm run test --dry-run",
            "yarn test --dry-run",
            "bun test --dry-run",
            "go test -list .",
            "go test -list=. ./...",
            "go test -list=TestFoo ./...",
            "tsc --show-config",
            "tsc --init",
            "pyright --list",
            "mypy --show-config",
            "eslint --print-config src/index.ts",
            "ruff --show-config",
            "ty --dry-run",
            "vitest --list-tests",
            "jest --list-tests",
            "playwright test --list",
            "biome check --dry-run",
            "deno test --dry-run",
            "shellcheck --list",
            "golangci-lint --show-config",
            "bash --help",
            "bash --version",
            "sh -V",
        ];
        for cmd in rejected {
            assert!(
                is_verification_tool_call("run_command", &json!({"CommandLine": cmd})).is_none(),
                "non-exec flag must be rejected: {}",
                cmd
            );
        }

        let allowed = [
            "cargo test -v",
            "cargo test -- --nocapture",
            "pytest -v tests/",
            "python3 -m pytest -v tests/",
            "go test -v ./...",
            "bash -n scripts/check.sh",
            "sh -n scripts/check.sh",
            "bash -h -n scripts/check.sh",
            "make test",
            "make -j4 test",
            "just test",
            "npm test",
            "pnpm run test",
            "bun test",
            "tsc --noEmit",
            "playwright test",
            "vitest run",
        ];
        for cmd in allowed {
            assert!(
                is_verification_tool_call("run_command", &json!({"CommandLine": cmd})).is_some(),
                "valid verification command must be allowed: {}",
                cmd
            );
        }
    }

    #[test]
    fn bug1_classify_shell_response_and_async_verification_guard() {
        // Error always forces Terminal.
        assert_eq!(
            classify_shell_response(Some(&json!({"session_id": 42, "status": "running"})), true),
            ShellOutcome::Terminal
        );
        // Minimal mocks remain Terminal.
        assert_eq!(classify_shell_response(None, false), ShellOutcome::Terminal);
        assert_eq!(
            classify_shell_response(Some(&json!({"output": "ok"})), false),
            ShellOutcome::Terminal
        );
        // Terminal exit code beats session_id/status.
        assert_eq!(
            classify_shell_response(Some(&json!({"exit_code": 0, "session_id": 42})), false),
            ShellOutcome::Terminal
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!({"metadata": {"return_code": 0}, "process_id": "p1"})),
                false
            ),
            ShellOutcome::Terminal
        );
        // Non-exit `status_code` must NOT override an explicit running status into Terminal.
        assert_eq!(
            classify_shell_response(
                Some(&json!({"status_code": 0, "status": "running"})),
                false
            ),
            ShellOutcome::Running { session_id: None }
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!({"session_id": 42, "output": "Process exited with code 0\nOutput:\nok"})),
                false
            ),
            ShellOutcome::Terminal
        );
        // Running shapes.
        assert_eq!(
            classify_shell_response(Some(&json!({"session_id": 42, "output": "building..."})), false),
            ShellOutcome::Running {
                session_id: Some("42".to_string())
            }
        );
        assert_eq!(
            classify_shell_response(Some(&json!({"process_id": "bg-7"})), false),
            ShellOutcome::Running {
                session_id: Some("bg-7".to_string())
            }
        );
        assert_eq!(
            classify_shell_response(Some(&json!({"status": "in_progress"})), false),
            ShellOutcome::Running { session_id: None }
        );
        assert_eq!(
            classify_shell_response(Some(&json!({"still_running": true})), false),
            ShellOutcome::Running { session_id: None }
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!({"output": "Command did not finish within 5000ms and is running in the background."})),
                false
            ),
            ShellOutcome::Running { session_id: None }
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!("Tool is running as a background task with id task-9")),
                false
            ),
            ShellOutcome::Running { session_id: None }
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!({
                    "content": [{"type": "text", "text": "{\"session_id\": 99, \"status\": \"running\"}"}]
                })),
                false
            ),
            ShellOutcome::Running {
                session_id: Some("99".to_string())
            }
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!({
                    "structuredContent": {"exitCode": 0, "session_id": 99}
                })),
                false
            ),
            ShellOutcome::Terminal
        );
        assert_eq!(
            classify_shell_response(
                Some(&json!("Chunk ID: a\nWall time: 1s\nProcess running with session ID 777\nOutput:\ncompiling")),
                false
            ),
            ShellOutcome::Running {
                session_id: Some("777".to_string())
            }
        );

        // End-to-end PostToolUse: backgrounded cargo test must NOT clear dirty_files.
        let td = TestDir::new("bug1-async");
        let store = BoulderStore::new(Some(&td.0));
        let cid = "c-async";
        store.record_edit(cid, &["src/lib.rs".to_string()], None);

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": {"process_id": "bg-1", "status": "running"}
            }),
            Some(&td.0),
        );
        let st1 = store.load(cid).0;
        assert_eq!(st1.dirty_files, vec!["src/lib.rs"]);
        assert_eq!(st1.last_verification_ok, None);
        assert_eq!(st1.pending_verifications.len(), 1);
        assert_eq!(st1.pending_verifications[0].session_id, "bg-1");

        // Background text without session_id also does NOT clear dirty_files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": "Command is still running in the background."
            }),
            Some(&td.0),
        );
        assert_eq!(store.load(cid).0.dirty_files, vec!["src/lib.rs"]);

        // Terminal exit_code=0 clears dirty_files.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": {"exit_code": 0, "output": "ok"}
            }),
            Some(&td.0),
        );
        let st2 = store.load(cid).0;
        assert!(st2.dirty_files.is_empty());
        assert_eq!(st2.last_verification_ok, Some(true));
    }

    #[test]
    fn bug2_stop_blocks_on_failed_verification_after_dirty_files_cleared() {
        let td = TestDir::new("bug2-fail-after-build");
        let store = BoulderStore::new(Some(&td.0));
        let cid = "c-build-then-fail";

        // 1. Edit file -> cargo build passes (clears dirty_files) -> cargo test fails.
        store.record_edit(cid, &["src/lib.rs".to_string()], None);
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo build"}},
                "toolResult": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test --lib hooks::"}},
                "toolResult": {"exit_code": 101}
            }),
            Some(&td.0),
        );
        let st_fail = store.load(cid).0;
        assert!(st_fail.dirty_files.is_empty());
        assert_eq!(st_fail.last_verification_ok, Some(false));

        // 2. Stop MUST block even though dirty_files is empty!
        let blk = handle_stop(
            &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&td.0),
        );
        assert!(validate_hook_output("Stop", &blk).is_empty());
        assert_eq!(blk["decision"], "continue");
        let reason = blk["reason"].as_str().unwrap();
        assert!(reason.contains("last verification failed"), "reason: {}", reason);
        assert!(reason.contains("cargo test --lib hooks::"), "reason: {}", reason);
        assert!(reason.contains("exit code 101"), "reason: {}", reason);

        // 3. Re-running cargo test and passing unblocks Stop.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test --lib hooks::"}},
                "toolResult": {"exit_code": 0}
            }),
            Some(&td.0),
        );
        assert_eq!(
            handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                Some(&td.0),
            ),
            json!({})
        );

        // 4. Read-only turn is NOT blocked by prior failed verification.
        let (mut st_ro, _) = store.load(cid);
        st_ro.last_verification_ok = Some(false);
        st_ro.turn_read_only = true;
        store.save(&mut st_ro).unwrap();
        assert_eq!(
            handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                Some(&td.0),
            ),
            json!({})
        );

        // 5. Non-active session with zero edits is NOT blocked by a failed test run.
        let cid_no_edit = "c-no-edit-fail";
        handle_post_tool_use(
            &json!({
                "conversationId": cid_no_edit,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": {"exit_code": 1}
            }),
            Some(&td.0),
        );
        assert_eq!(
            handle_stop(
                &json!({"conversationId": cid_no_edit, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                Some(&td.0),
            ),
            json!({})
        );
    }

    #[test]
    fn bug4_continuation_reset_on_allow_stop_and_new_turn_id() {
        let td = TestDir::new("bug4-cont");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("artifacts");
        let store = BoulderStore::new(Some(&state_dir));
        let cid = "c-bug4";

        // 1. Start turn 1 with prompt "진행해", edit file, exhaust 3/3 continuations, hit loop-breaker on 4th Stop.
        handle_pre_invocation(
            &json!({
                "conversationId": cid,
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 1,
                "invocationNum": 0,
                "turnId": "turn-1",
                "lastUserInput": "진행해"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(cid).0.last_turn_id, "turn-1");

        store.record_edit(cid, &["src/a.rs".to_string()], None);
        for expected in 1..=3 {
            let blk = handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                Some(&state_dir),
            );
            assert_eq!(blk["decision"], "continue");
            assert!(blk["reason"].as_str().unwrap().contains(&format!("{}/3", expected)));
            assert!(store.load(cid).0.pending_continuation);
        }
        // 4th Stop hits loop-breaker -> allows stop AND clears pending_continuation!
        assert_eq!(
            handle_stop(
                &json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                Some(&state_dir),
            ),
            json!({})
        );
        let st_lb = store.load(cid).0;
        assert_eq!(st_lb.continuation_count, 3);
        assert!(!st_lb.pending_continuation);

        // Next turn with SAME prompt ("진행해") and higher initialNumSteps resets continuation_count to 0!
        handle_pre_invocation(
            &json!({
                "conversationId": cid,
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 20,
                "invocationNum": 0,
                "lastUserInput": "진행해"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(cid).0.continuation_count, 0);

        // 2. Guard 1 (USER_CANCELED / error), Guard 4 (read-only), and Guard 6 (clean idle) all clear pending_continuation.
        for (label, payload, setup_ro, clean_dirty) in [
            (
                "guard1-cancel",
                json!({"conversationId": cid, "terminationReason": "USER_CANCELED"}),
                false,
                false,
            ),
            (
                "guard1-err",
                json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "error": "net"}),
                false,
                false,
            ),
            (
                "guard4-ro",
                json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                true,
                true,
            ),
            (
                "guard6-clean",
                json!({"conversationId": cid, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
                false,
                true,
            ),
        ] {
            let (mut st, _) = store.load(cid);
            st.pending_continuation = true;
            st.turn_read_only = setup_ro;
            if clean_dirty {
                st.dirty_files.clear();
            } else {
                st.dirty_files = vec!["src/a.rs".to_string()];
            }
            store.save(&mut st).unwrap();

            assert_eq!(handle_stop(&payload, Some(&state_dir)), json!({}), "{}", label);
            assert!(
                !store.load(cid).0.pending_continuation,
                "{} must clear pending_continuation",
                label
            );
        }

        // 3. Part B: distinct turnId bypasses stale pending_continuation even with identical prompt.
        let cid_tid = "c-bug4-tid";
        handle_pre_invocation(
            &json!({
                "conversationId": cid_tid,
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 1,
                "invocationNum": 0,
                "turnId": "t-alpha",
                "lastUserInput": "다시 해봐"
            }),
            Some(&state_dir),
        );
        let (mut st_tid, _) = store.load(cid_tid);
        st_tid.continuation_count = 2;
        st_tid.pending_continuation = true;
        store.save(&mut st_tid).unwrap();

        // Same turnId -> continuation re-entry preserves continuation_count.
        handle_pre_invocation(
            &json!({
                "conversationId": cid_tid,
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 5,
                "invocationNum": 0,
                "turnId": "t-alpha",
                "lastUserInput": "다시 해봐"
            }),
            Some(&state_dir),
        );
        assert_eq!(store.load(cid_tid).0.continuation_count, 2);
        assert!(!store.load(cid_tid).0.pending_continuation);

        // Stale pending_continuation + DIFFERENT turnId -> new turn resets continuation_count = 0!
        let (mut st_tid2, _) = store.load(cid_tid);
        st_tid2.pending_continuation = true;
        store.save(&mut st_tid2).unwrap();
        handle_pre_invocation(
            &json!({
                "conversationId": cid_tid,
                "artifactDirectoryPath": art_dir.to_str().unwrap(),
                "initialNumSteps": 5,
                "invocationNum": 0,
                "turnId": "t-beta",
                "lastUserInput": "다시 해봐"
            }),
            Some(&state_dir),
        );
        let st_after = store.load(cid_tid).0;
        assert_eq!(st_after.continuation_count, 0);
        assert_eq!(st_after.last_turn_id, "t-beta");
    }

    #[test]
    fn verifier_audit_shell_symmetry_and_flag_bypasses() {
        // 1. status_code alone must NOT override an in-flight session_id into Terminal false-pass.
        let running_with_status = json!({
            "session_id": 42,
            "status_code": 1,
            "output": "running..."
        });
        assert_eq!(
            classify_shell_response(Some(&running_with_status), false),
            ShellOutcome::Running {
                session_id: Some("42".to_string())
            }
        );

        // 2. 3-line shell header ending with Process exited with code 101 must be detected as error,
        //    and a 4th-line exit phrase must NOT falsely flip an in-flight session_id into Terminal
        //    (exact symmetric 3-line header bound across error & terminal detectors).
        let header_3_lines = "Chunk ID: abc\nWall time: 2.1s\nProcess exited with code 101\nCommand output:\nFAILED";
        let (has_err, err_msg) = detect_tool_result_error(
            &json!({}),
            Some(&json!({"output": header_3_lines})),
            true,
        );
        assert!(has_err, "3-line shell header error must be caught");
        assert!(err_msg.contains("101"));
        let body_4th_line = "line 1\nline 2\nline 3\nProcess exited with code 0\n";
        assert_eq!(
            classify_shell_response(
                Some(&json!({"session_id": 42, "output": body_4th_line})),
                false
            ),
            ShellOutcome::Running {
                session_id: Some("42".to_string())
            }
        );

        // 3. Antigravity `Log output:` terminates header scan so log body cannot spoof terminal exit.
        let bg_with_log_body = "Tool is running as a background task with task id: t-99\nLog output:\nProcess exited with code 0\n";
        assert_eq!(
            classify_shell_response(Some(&json!({"output": bg_with_log_body})), false),
            ShellOutcome::Running { session_id: None }
        );

        // 4. Post-`--` non-exec flags for npm/pnpm/yarn/bun/just and `cargo nextest list` rejected.
        for rejected in [
            "npm test -- --help",
            "npm run test -- --version",
            "pnpm run test -- --listTests",
            "yarn test -- --help",
            "bun test -- --help",
            "just test -- --help",
            "cargo nextest list",
            "cargo nextest show-config",
            "cargo nextest",
        ] {
            assert!(
                !segment_is_verification(rejected),
                "should reject non-exec command: {}",
                rejected
            );
        }
        // Real `cargo nextest run` and forwarding normal test flags remain accepted.
        for accepted in [
            "cargo nextest run",
            "cargo +nightly nextest run --workspace",
            "npm test -- --runInBand",
            "bun test -- --bail",
        ] {
            assert!(
                segment_is_verification(accepted),
                "should accept real verification command: {}",
                accepted
            );
        }
    }

    #[test]
    fn pre_tool_use_schema_and_validation() {
        assert!(STRICT_SCHEMA_EVENTS.contains(&"PreToolUse"));
        assert!(validate_hook_output("PreToolUse", &json!({})).is_empty());
        for valid in ["allow", "deny", "ask", "force_ask"] {
            assert!(
                validate_hook_output(
                    "PreToolUse",
                    &json!({"decision": valid, "reason": "policy"})
                )
                .is_empty(),
                "valid decision {} should pass",
                valid
            );
        }
        assert!(validate_hook_output(
            "PreToolUse",
            &json!({
                "decision": "allow",
                "permissionOverrides": ["fs:write"],
                "overwrite": {"cmd": "safe"}
            })
        )
        .is_empty());
        assert!(!validate_hook_output("PreToolUse", &json!({"decision": "block"})).is_empty());
        assert!(
            !validate_hook_output("PreToolUse", &json!({"unknownField": true})).is_empty()
        );
    }

    #[test]
    fn pre_tool_use_unlanded_swarm_kill_guard() {
        let td = TestDir::new("pretool-kill");
        let state_dir = td.0.join("state");
        let repo = td.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let store = BoulderStore::new(Some(&state_dir));
        let cid = "c-kill-guard";

        let (mut st, _) = store.load(cid);
        st.workspace_paths = vec![repo.to_string_lossy().into_owned()];
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-core".to_string(),
            workspace: "share".to_string(),
            status: "done".to_string(),
            was_done: true,
            landed: false,
            commit_refs: vec!["abc1234".to_string()],
            ..Default::default()
        });
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-landed".to_string(),
            workspace: "branch".to_string(),
            status: "done".to_string(),
            was_done: true,
            landed: true,
            ..Default::default()
        });
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "monitor".to_string(),
            workspace: "share".to_string(),
            status: "done".to_string(),
            was_done: true,
            landed: false,
            ..Default::default()
        });
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-inherit".to_string(),
            workspace: "inherit".to_string(),
            status: "done".to_string(),
            was_done: true,
            landed: false,
            ..Default::default()
        });
        store.save(&mut st).unwrap();

        let denied = dispatch_hook(
            "PreToolUse",
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "w-core"}}
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreToolUse", &denied).is_empty());
        assert_eq!(denied["decision"], "deny");
        let reason = denied["reason"].as_str().unwrap();
        assert!(reason.contains("w-core"));
        assert!(reason.contains("share"));

        // Landed worker, inherit worker, and helper worker are allowed.
        for name in ["w-landed", "w-inherit", "monitor", "unknown-worker"] {
            let allowed = dispatch_hook(
                "PreToolUse",
                &json!({
                    "conversationId": cid,
                    "toolCall": {"name": "swarm", "args": {"action": "kill", "name": name}}
                }),
                Some(&state_dir),
            );
            assert_eq!(allowed, json!({}), "worker {} should be allowed", name);
        }

        // Disabled via pre_tool_guards: false allows kill.
        fs::write(
            repo.join(".agentworkflow.json"),
            r#"{"pre_tool_guards": false}"#,
        )
        .unwrap();
        let bypassed = dispatch_hook(
            "PreToolUse",
            &json!({
                "conversationId": cid,
                "workspacePaths": [repo.to_string_lossy().into_owned()],
                "toolCall": {"name": "swarm", "args": {"action": "kill", "name": "w-core"}}
            }),
            Some(&state_dir),
        );
        assert_eq!(bypassed, json!({}));

        // Corrupt state fails open.
        fs::write(store.path_for("c-corrupt"), "{not-json").unwrap();
        let corrupt_out = dispatch_hook(
            "PreToolUse",
            &json!({
                "conversationId": "c-corrupt",
                "toolCall": {"name": "run_command", "args": {"CommandLine": "rm -rf /"}}
            }),
            Some(&state_dir),
        );
        assert_eq!(corrupt_out, json!({}));
    }

    #[test]
    fn pre_tool_use_destructive_shell_guard() {
        let td = TestDir::new("pretool-shell");
        let state_dir = td.0.join("state");
        let repo_main = td.0.join("repo-main");
        fs::create_dir_all(repo_main.join(".git")).unwrap();
        fs::write(repo_main.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let repo_feat = td.0.join("repo-feat");
        fs::create_dir_all(repo_feat.join(".git")).unwrap();
        fs::write(
            repo_feat.join(".git").join("HEAD"),
            "ref: refs/heads/feat/safe\n",
        )
        .unwrap();

        for cmd in [
            "git push --force origin main",
            "git push -f origin master",
            "git push -uf origin HEAD:refs/heads/main",
            "cd /tmp && git push --force origin main",
            "rm -rf /",
            "rm -rf /*",
            "rm -Rf ~",
            "rm -rf ~/*",
            "rm --recursive --force $HOME",
            "rm -r -f ${HOME}",
            "echo ok; rm -rf /",
        ] {
            let out = handle_pre_tool_use(
                &json!({
                    "conversationId": "c-shell",
                    "toolCall": {"name": "run_command", "args": {"CommandLine": cmd}}
                }),
                Some(&state_dir),
            );
            assert!(validate_hook_output("PreToolUse", &out).is_empty());
            assert_eq!(out["decision"], "deny", "should deny: {}", cmd);
        }

        // Bare force push denied on main, allowed on feature branch.
        let bare_main = handle_pre_tool_use(
            &json!({
                "conversationId": "c-shell",
                "workspacePaths": [repo_main.to_string_lossy().into_owned()],
                "toolCall": {"name": "bash", "args": {"command": "git push -f"}}
            }),
            Some(&state_dir),
        );
        assert_eq!(bare_main["decision"], "deny");

        let bare_feat = handle_pre_tool_use(
            &json!({
                "conversationId": "c-shell",
                "workspacePaths": [repo_feat.to_string_lossy().into_owned()],
                "toolCall": {"name": "bash", "args": {"command": "git push -f"}}
            }),
            Some(&state_dir),
        );
        assert_eq!(bare_feat, json!({}));

        // Safe / quoted commands must NEVER false-trigger.
        for safe_cmd in [
            "git push --force-with-lease origin main",
            "git push -f --force-with-lease origin main",
            "git push --force origin feat/my-branch",
            "echo \"rm -rf /\"",
            "echo 'git push --force origin main'",
            "git commit -m \"never run rm -rf / or git push -f origin main\"",
            "rm -rf /tmp/agentwf-scratch",
            "rm -f /",
            "rm -r /",
        ] {
            let out = handle_pre_tool_use(
                &json!({
                    "conversationId": "c-shell",
                    "workspacePaths": [repo_main.to_string_lossy().into_owned()],
                    "toolCall": {"name": "run_command", "args": {"CommandLine": safe_cmd}}
                }),
                Some(&state_dir),
            );
            assert_eq!(out, json!({}), "should allow safe cmd: {}", safe_cmd);
        }
    }

    #[test]
    fn pre_tool_use_pr_create_preflight_guard() {
        let td = TestDir::new("pretool-pr");
        let state_dir = td.0.join("state");
        let repo = td.0.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(
            repo.join(".git").join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/acme/demo.git\n",
        )
        .unwrap();
        let store = BoulderStore::new(Some(&state_dir));
        let ws = repo.to_string_lossy().into_owned();
        let cid = "c-pr-guard";

        // 1. Failed verification denies PR creation.
        let (mut st, _) = store.load(cid);
        st.workspace_paths = vec![ws.clone()];
        st.turn_read_only = false;
        st.last_verification_ok = Some(false);
        store.save(&mut st).unwrap();

        let deny_ver = handle_pre_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "gh pr create --title test --body \"Closes #42\""}
                }
            }),
            Some(&state_dir),
        );
        assert_eq!(deny_ver["decision"], "deny");
        assert!(deny_ver["reason"]
            .as_str()
            .unwrap()
            .contains("last verification failed"));

        // 2. Merge conflict marker in edited_this_turn denies PR creation.
        let bad_file = repo.join("src_conflict.rs");
        fs::write(&bad_file, "fn a() {}\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> b\n").unwrap();
        st.last_verification_ok = Some(true);
        st.edited_this_turn = vec![bad_file.to_string_lossy().into_owned()];
        store.save(&mut st).unwrap();

        let deny_conflict = handle_pre_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {
                    "name": "pull_request_create",
                    "args": {"title": "fix", "body": "Closes #42"}
                }
            }),
            Some(&state_dir),
        );
        assert_eq!(deny_conflict["decision"], "deny");
        assert!(deny_conflict["reason"]
            .as_str()
            .unwrap()
            .contains("merge conflict marker"));

        // 3. Duplicate open PR closing same issue denies PR creation until acked.
        fs::write(&bad_file, "fn a() {}\n").unwrap();
        let work_cache = GithubWorkCacheStore::new(Some(&state_dir));
        let _ = work_cache.upsert_repo(
            "acme/demo",
            Vec::new(),
            vec![crate::dup::CachedGithubPr {
                number: 77,
                title: "Existing fix".to_string(),
                state: "OPEN".to_string(),
                closes_issues: vec![42],
                ..Default::default()
            }],
        );

        let deny_dup = handle_pre_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {
                    "name": "pull_request_create",
                    "args": {"title": "fix", "body": "Closes #42"}
                }
            }),
            Some(&state_dir),
        );
        assert_eq!(deny_dup["decision"], "deny");
        let dup_reason = deny_dup["reason"].as_str().unwrap();
        assert!(dup_reason.contains("#77"));
        assert!(dup_reason.contains("ack-dup"));

        // Acknowledging #77 allows PR creation.
        st.issues.acked_duplicate_numbers.push(77);
        store.save(&mut st).unwrap();
        let allow_acked = handle_pre_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "pull_request_create",
                    "args": {"title": "fix", "body": "Closes #42"}
                }
            }),
            Some(&state_dir),
        );
        assert_eq!(allow_acked, json!({}));
    }

    #[test]
    fn verification_iron_law_ruff_biome_and_scoped_clearing() {
        // ruff & biome rules
        for accepted in [
            "ruff check .",
            "ruff format --check .",
            "ruff format --diff src/",
            "python3 -m ruff check .",
            "python3 -m ruff format --check .",
            "biome check src/",
            "biome lint src/",
            "biome ci src/",
        ] {
            assert!(
                segment_is_verification(accepted),
                "should accept verification: {}",
                accepted
            );
        }
        for rejected in [
            "ruff format .",
            "ruff format",
            "ruff",
            "python3 -m ruff format .",
            "biome format src/",
        ] {
            assert!(
                !segment_is_verification(rejected),
                "should reject non-verification: {}",
                rejected
            );
        }

        // Scoped verification: cargo test clears .rs only, leaving .py dirty.
        let td = TestDir::new("scoped-verify");
        let state_dir = td.0.join("state");
        let store = BoulderStore::new(Some(&state_dir));
        let cid = "c-scoped";

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "src/lib.rs"}}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "app/main.py"}}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                "toolResult": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        let st_mid = store.load(cid).0;
        assert_eq!(st_mid.dirty_files, vec!["app/main.py"]);

        // Running pytest clears the remaining Python file.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "run_command", "args": {"CommandLine": "pytest"}},
                "toolResult": {"exit_code": 0}
            }),
            Some(&state_dir),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());

        // fast_run_checks uses Universal scope and clears mixed languages.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "src/a.rs"}}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "edit_file", "args": {"Path": "app/b.py"}}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "toolCall": {"name": "fast_run_checks", "args": {"commands": ["cargo test"]}},
                "toolResult": {"ok": true}
            }),
            Some(&state_dir),
        );
        assert!(store.load(cid).0.dirty_files.is_empty());
    }

    #[test]
    fn update_steps_and_swarm_verifier_bridge_to_pr() {
        let td = TestDir::new("steps-bridge");
        let state_dir = td.0.join("state");
        let repo = td.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join(".agentworkflow.json"),
            r#"{"require_peer_review": true}"#,
        )
        .unwrap();
        let ws = repo.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));
        let cid = "c-steps-bridge";

        // update_steps records structured plan_steps.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {
                    "name": "update_steps",
                    "args": {
                        "steps": [
                            {"title": "Implement core", "status": "done"},
                            {"title": "Wire hooks", "status": "in_progress"},
                            {"title": "Optional docs", "status": "skipped"}
                        ]
                    }
                }
            }),
            Some(&state_dir),
        );
        let st = store.load(cid).0;
        assert_eq!(st.plan_steps.len(), 3);
        assert!(st.plan_steps[0].done);
        assert!(!st.plan_steps[1].done);
        assert!(st.plan_steps[2].done);

        // SessionStart summary includes phase and steps=2/3.
        let summary_out = handle_session_start(
            &json!({"conversationId": cid, "workspacePaths": [ws.clone()]}),
            Some(&state_dir),
        );
        let summary_msg = summary_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(summary_msg.contains("steps=2/3"), "summary: {}", summary_msg);
        assert!(summary_msg.contains("phase="), "summary: {}", summary_msg);

        // Mark active so Stop checks unfinished update_steps + require_peer_review.
        let (mut st2, _) = store.load(cid);
        st2.active = true;
        store.save(&mut st2).unwrap();
        let stop_blk = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_blk["decision"], "continue");
        let stop_reason = stop_blk["reason"].as_str().unwrap();
        assert!(stop_reason.contains("1 unfinished step(s) in update_steps (next: Wire hooks)"));

        // Complete remaining step and bridge swarm @verifier PASS into state.pr.
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {
                    "name": "update_steps",
                    "args": {
                        "steps": [
                            {"title": "Implement core", "status": "done"},
                            {"title": "Wire hooks", "status": "done"}
                        ]
                    }
                }
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {"name": "swarm", "args": {"action": "add", "name": "verifier", "brief": "review diff"}}
            }),
            Some(&state_dir),
        );
        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {"name": "read_board", "args": {}},
                "toolResult": {
                    "messages": [{"seq": 2, "from": "verifier", "text": "@coordinator [done] VERDICT: FAIL\nfound a bug"}]
                }
            }),
            Some(&state_dir),
        );
        let st_failed = store.load(cid).0;
        assert!(st_failed.swarm.verifier_failed);
        assert_eq!(st_failed.pr.review_status, "changes_requested");

        handle_post_tool_use(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws.clone()],
                "toolCall": {"name": "read_board", "args": {}},
                "toolResult": {
                    "messages": [{"seq": 3, "from": "verifier", "text": "@coordinator [done] VERDICT: PASS"}]
                }
            }),
            Some(&state_dir),
        );
        let st_bridged = store.load(cid).0;
        assert!(st_bridged.swarm.verifier_passed);
        assert_eq!(st_bridged.pr.review_status, "approved");
        assert_eq!(st_bridged.pr.review_provider, "gemini");
        assert!(!st_bridged.pr.review_model.is_empty());

        let stop_ok = handle_stop(
            &json!({
                "conversationId": cid,
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_ok, json!({}));
    }

    #[test]
    fn workspace_context_injection_and_mid_turn_autopilot() {
        let td = TestDir::new("midturn");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("art");
        let repo = td.0.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/feat/wave2\n").unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(
            repo.join(".agentworkflow.json"),
            r#"{"context_rot_step_threshold": 5, "context_rot_bytes_threshold": 1024}"#,
        )
        .unwrap();
        let ws = repo.to_string_lossy().into_owned();
        let art = art_dir.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));

        // 1. Single prompt injects [context] hint with branch & verify command.
        let cid_ctx = "c-ctx";
        let out_ctx = handle_pre_invocation(
            &json!({
                "conversationId": cid_ctx,
                "artifactDirectoryPath": art.clone(),
                "workspacePaths": [ws.clone()],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "Fix typo in src/main.rs"
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreInvocation", &out_ctx).is_empty());
        let ctx_msg = out_ctx["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(ctx_msg.contains("[context]"), "msg: {}", ctx_msg);
        assert!(ctx_msg.contains("branch=feat/wave2"), "msg: {}", ctx_msg);
        assert!(ctx_msg.contains("verify=cargo test"), "msg: {}", ctx_msg);

        // 2. Read-only turn -> edit dynamically promotes -> invocationNum: 1 injects [agentworkflow:promoted].
        let cid_mid = "c-mid";
        let q_out = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "artifactDirectoryPath": art.clone(),
                "workspacePaths": [ws.clone()],
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "이거 왜 안됨?"
            }),
            Some(&state_dir),
        );
        assert_eq!(q_out, json!({}));
        assert!(store.load(cid_mid).0.turn_read_only);

        let edited_file = repo.join("src_todo.rs");
        fs::write(&edited_file, "pub fn wip() { todo!(); }\n").unwrap();
        handle_post_tool_use(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws.clone()],
                "toolCall": {"name": "edit_file", "args": {"Path": edited_file.to_string_lossy().into_owned()}}
            }),
            Some(&state_dir),
        );
        let st_after_edit = store.load(cid_mid).0;
        assert!(!st_after_edit.turn_read_only);
        assert!(st_after_edit.dynamic_promoted);
        assert!(st_after_edit.promotion_hint_pending);

        let mid1 = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws.clone()],
                "invocationNum": 1,
                "initialNumSteps": 2
            }),
            Some(&state_dir),
        );
        assert!(validate_hook_output("PreInvocation", &mid1).is_empty());
        let mid1_msg = mid1["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(mid1_msg.contains("[agentworkflow:promoted]"), "mid1: {}", mid1_msg);
        assert!(mid1_msg.contains("[context]"), "mid1: {}", mid1_msg);
        assert!(!store.load(cid_mid).0.promotion_hint_pending);

        // 3. Next mid-turn invocation catches quality finding once and deduplicates it.
        let mid2 = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws.clone()],
                "invocationNum": 2,
                "initialNumSteps": 3
            }),
            Some(&state_dir),
        );
        let mid2_msg = mid2["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(mid2_msg.contains("[agentworkflow:quality]"), "mid2: {}", mid2_msg);

        // Same finding is deduplicated -> silent {}.
        let mid3 = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws.clone()],
                "invocationNum": 3,
                "initialNumSteps": 3
            }),
            Some(&state_dir),
        );
        assert_eq!(mid3, json!({}));

        // 4. Context-rot fires once when steps >= threshold (or transcript bytes >= threshold).
        let transcript = td.0.join("transcript.jsonl");
        fs::write(&transcript, vec![b'x'; 2048]).unwrap();
        let mid4 = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws.clone()],
                "invocationNum": 4,
                "initialNumSteps": 6,
                "transcriptPath": transcript.to_string_lossy().into_owned()
            }),
            Some(&state_dir),
        );
        let mid4_msg = mid4["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(
            mid4_msg.contains("[agentworkflow:context-health]"),
            "mid4: {}",
            mid4_msg
        );
        assert!(mid4_msg.contains("steps=6"), "mid4: {}", mid4_msg);
        assert!(mid4_msg.contains("transcript=2 KiB"), "mid4: {}", mid4_msg);
        assert_eq!(store.load(cid_mid).0.context_rot_warned_step, 6);

        // Subsequent mid-turn invocation is silent (debounced).
        let mid5 = handle_pre_invocation(
            &json!({
                "conversationId": cid_mid,
                "workspacePaths": [ws],
                "invocationNum": 5,
                "initialNumSteps": 7,
                "transcriptPath": transcript.to_string_lossy().into_owned()
            }),
            Some(&state_dir),
        );
        assert_eq!(mid5, json!({}));
    }

    #[test]
    fn stop_guard4_harness_immunity_reconcile_and_compound_notes() {
        let td = TestDir::new("guard4-notes");
        let state_dir = td.0.join("state");
        let art_dir = td.0.join("art");
        let art = art_dir.to_string_lossy().into_owned();
        let store = BoulderStore::new(Some(&state_dir));

        // 1. PrMerged reconciles unlanded isolated workers & dirty files and sets harness immunity.
        let cid_m = "c-reconcile";
        store
            .init_boulder(cid_m, "Ship PR", &[], "ultrawork", 3, &[])
            .unwrap();
        let (mut st, _) = store.load(cid_m);
        st.dirty_files = vec!["src/stale.rs".to_string()];
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-1".to_string(),
            workspace: "share".to_string(),
            status: "done".to_string(),
            was_done: true,
            landed: false,
            ..Default::default()
        });
        store.save(&mut st).unwrap();

        handle_pre_invocation(
            &json!({
                "conversationId": cid_m,
                "artifactDirectoryPath": art.clone(),
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "Pull request #99 (https://github.com/acme/demo/pull/99) was merged."
            }),
            Some(&state_dir),
        );
        let st_m = store.load(cid_m).0;
        assert!(st_m.turn_is_harness_notification);
        assert!(st_m.dirty_files.is_empty());
        assert!(st_m.swarm.unlanded_done_workers().is_empty());
        assert_eq!(st_m.phase, "done");
        assert!(!st_m.active);

        // 2. Non-failure PrUpdate with stale dirty files still exits cleanly via Guard 4 immunity.
        let cid_upd = "c-pr-upd-immune";
        store
            .init_boulder(cid_upd, "Keep work", &["task".to_string()], "boulder", 3, &[])
            .unwrap();
        let (mut st_u, _) = store.load(cid_upd);
        st_u.dirty_files = vec!["src/old.rs".to_string()];
        st_u.pending_continuation = true;
        store.save(&mut st_u).unwrap();

        handle_pre_invocation(
            &json!({
                "conversationId": cid_upd,
                "artifactDirectoryPath": art,
                "invocationNum": 0,
                "initialNumSteps": 2,
                "lastUserInput": "Update on pull request #15 (https://github.com/acme/demo/pull/15):\nComment added."
            }),
            Some(&state_dir),
        );
        assert!(store.load(cid_upd).0.turn_is_harness_notification);
        let stop_immune = handle_stop(
            &json!({
                "conversationId": cid_upd,
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }),
            Some(&state_dir),
        );
        assert_eq!(stop_immune, json!({}));

        // 3. Repeated identical Stop blocker records compound_notes & updates phase.
        let cid_notes = "c-notes";
        store.record_edit(cid_notes, &["src/a.rs".to_string()], None);
        let s1 = handle_stop(
            &json!({"conversationId": cid_notes, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&state_dir),
        );
        assert_eq!(s1["decision"], "continue");
        assert!(store.load(cid_notes).0.compound_notes.is_empty());

        let s2 = handle_stop(
            &json!({"conversationId": cid_notes, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
            Some(&state_dir),
        );
        assert_eq!(s2["decision"], "continue");
        let st_n = store.load(cid_notes).0;
        assert_eq!(st_n.compound_notes.len(), 1);
        assert!(st_n.compound_notes[0].contains("src/a.rs"));
        assert_eq!(st_n.phase, "verify");
    }
}
