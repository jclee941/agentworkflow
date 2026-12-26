//! Lightweight swarm & worktree ledger, ownership overlap detection,
//! landing/verifier gates, and progressive stall escalation.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::hooks::final_clause_safe_and_segments;
use crate::state::{fingerprint_turn_input, now_secs, truncate_chars};

pub const SWARM_TOOL_NAMES: &[&str] = &[
    "swarm",
    "post_message",
    "read_board",
    "swarm_wait",
    "task_cancel",
    "mcp_t3-code_task_cancel",
    "mcp__t3_code__task_cancel",
];

const MAX_WORKERS: usize = 32;
const MAX_DELEGATES: usize = 32;
const MAX_OWNED_PATHS: usize = 16;
const MAX_COMMIT_REFS: usize = 8;
const MAX_OVERLAP_WARNINGS: usize = 8;
const MAX_TITLE_CHARS: usize = 160;
const MAX_NAME_CHARS: usize = 64;
const MAX_PATH_CHARS: usize = 160;
const MAX_TASK_ID_CHARS: usize = 128;
const MAX_PROVIDER_CHARS: usize = 64;
const MAX_MODEL_CHARS: usize = 128;
const MAX_ROLE_CHARS: usize = 32;
const MAX_WARNING_CHARS: usize = 200;

const KNOWN_REPO_DIRS: &[&str] = &[
    "src", "tests", "test", "plugin", "plugins", "docs", "doc", "scripts", "script", "config",
    "configs", "crates", "packages", "apps", "lib", "bin", "cmd", "internal", "pkg", "app", "web",
    "api", "frontend", "backend", ".github", ".codex", ".gemini",
];

const KNOWN_FILE_EXTS: &[&str] = &[
    "rs", "toml", "md", "json", "yml", "yaml", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "sh",
    "bash", "sql", "html", "css", "scss", "go", "c", "h", "cc", "cpp", "hpp", "java", "kt", "swift",
    "rb", "php", "lock", "txt", "cfg", "ini", "xml", "proto", "tf", "hcl",
];

const PROSE_SLASH_STOPWORDS: &[&str] = &[
    "and/or",
    "or/and",
    "yes/no",
    "true/false",
    "on/off",
    "pass/fail",
    "read/write",
    "get/set",
    "push/pull",
    "open/closed",
    "share/branch",
    "inherit/share",
    "cherry-pick/merge",
    "start/stop",
    "left/right",
    "up/down",
    "in/out",
    "min/max",
    "key/value",
    "stdout/stderr",
    "input/output",
    "client/server",
    "codex/antigravity",
    "antigravity/codex",
    "p0/p1",
    "p1/p2",
    "p0/p1/p2",
    "bug/enhancement",
    "status/set",
    "bind/clear",
    "link/clear",
    "set/review/clear",
    "dry-run/apply",
];

const NEGATIVE_OWNERSHIP_MARKERS: &[&str] = &[
    "do not touch",
    "don't touch",
    "must not touch",
    "never touch",
    "non-touch",
    "do not modify",
    "must not modify",
    "never modify",
    "do not edit",
    "must not edit",
    "never edit",
    "off-limits",
];

const POSITIVE_OWNERSHIP_MARKERS: &[&str] = &[
    "only touch",
    "you own",
    "ownership:",
    "ownership (",
    "files owned",
    "scope & ownership",
    "deliverables",
    "also update",
    "also edit",
    "also modify",
];

const READONLY_REFERENCE_MARKERS: &[&str] = &[
    "read ",
    "see ",
    "follow ",
    "per ",
    "reference ",
    "refer to ",
    "git diff",
];

/// Returns `true` for swarm helper workers (`monitor`, `narrator`, or `<prefix>-*`)
/// that must never block `Stop` or count as in-flight write workers.
pub fn is_helper_worker_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "monitor"
        || lower == "narrator"
        || lower.starts_with("monitor-")
        || lower.starts_with("narrator-")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SwarmWorker {
    pub name: String,
    pub workspace: String,
    pub status: String,
    pub owned_paths: Vec<String>,
    pub commit_refs: Vec<String>,
    pub was_done: bool,
    pub landed: bool,
    pub is_verifier: bool,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DelegatedChild {
    pub task_id: String,
    pub title: String,
    pub role: String,
    pub isolation: String,
    pub provider: String,
    pub model: String,
    pub status: String,
    pub owned_paths: Vec<String>,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SwarmTracking {
    pub title: String,
    pub workers: Vec<SwarmWorker>,
    pub delegates: Vec<DelegatedChild>,
    pub verifier_passed: bool,
    pub verifier_failed: bool,
    pub overlap_warnings: Vec<String>,
    pub last_board_seq: u64,
    pub generation: u64,
    pub last_blocker_fingerprint: String,
    pub blocker_repeat_count: usize,
    pub updated_at: f64,
}

impl SwarmTracking {
    /// True when any non-helper worker is `"active"` or any delegate is `"running"`.
    pub fn has_in_flight_async(&self) -> bool {
        self.workers
            .iter()
            .any(|w| !is_helper_worker_name(&w.name) && w.status == "active")
            || self.delegates.iter().any(|d| d.status == "running")
    }

    /// Non-helper isolated (`share`/`branch`) workers marked `"done"` (or killed after `[done]`)
    /// that are not yet landed.
    pub fn unlanded_done_workers(&self) -> Vec<&SwarmWorker> {
        self.workers
            .iter()
            .filter(|w| {
                !is_helper_worker_name(&w.name)
                    && is_isolated_workspace(&w.workspace)
                    && (w.status == "done" || (w.status == "killed" && w.was_done))
                    && !w.landed
            })
            .collect()
    }

    /// True when the ledger holds any title, worker, or delegate record.
    pub fn has_activity(&self) -> bool {
        !self.title.is_empty() || !self.workers.is_empty() || !self.delegates.is_empty()
    }

    /// Concise status fragment for `SessionStart` / diagnostics; `None` when inactive.
    pub fn format_summary_part(&self) -> Option<String> {
        if !self.has_activity() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        let active_workers = self
            .workers
            .iter()
            .filter(|w| !is_helper_worker_name(&w.name) && w.status == "active")
            .count();
        let non_helper_workers = self
            .workers
            .iter()
            .filter(|w| !is_helper_worker_name(&w.name))
            .count();
        let unlanded = self.unlanded_done_workers().len();
        let running_delegates = self.delegates.iter().filter(|d| d.status == "running").count();

        if active_workers > 0 {
            parts.push(format!("swarm={} active", active_workers));
        } else if non_helper_workers > 0 {
            parts.push(format!("swarm={} tracked", non_helper_workers));
        } else if !self.title.is_empty() {
            parts.push(format!("swarm={}", truncate_chars(&self.title, 24)));
        }

        if unlanded > 0 {
            parts.push(format!("{} unlanded", unlanded));
        }
        if running_delegates > 0 {
            parts.push(format!("delegates={} running", running_delegates));
        } else if !self.delegates.is_empty() {
            parts.push(format!("delegates={}", self.delegates.len()));
        }
        if self.verifier_failed {
            parts.push("verifier=FAIL".to_string());
        } else if self.verifier_passed {
            parts.push("verifier=PASS".to_string());
        }
        if !self.overlap_warnings.is_empty() {
            parts.push(format!("overlaps={}", self.overlap_warnings.len()));
        }
        if parts.is_empty() {
            parts.push(format!("swarm={} helper", self.workers.len()));
        }
        Some(parts.join(", "))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SwarmToolEvent {
    TitleSet { title: String },
    WorkersAdded { workers: Vec<SwarmWorker> },
    WorkerKilled { name: String },
    BoardObserved { messages: Vec<(Option<u64>, String, String)> },
    GitLanded {
        target_dir: Option<String>,
        refs: Vec<String>,
        is_continue: bool,
    },
    DelegateStarted { child: DelegatedChild },
    DelegateUpdated { task_id: String, status: String },
}

fn is_isolated_workspace(ws: &str) -> bool {
    ws == "share" || ws == "branch"
}

fn normalize_workspace(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("share") => "share".to_string(),
        Some("branch") => "branch".to_string(),
        _ => "inherit".to_string(),
    }
}

fn normalize_isolation(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("worktree") => "worktree".to_string(),
        _ => "shared".to_string(),
    }
}

fn normalize_tool_name(name: &str) -> String {
    let mut s = name.trim().to_ascii_lowercase();
    if let Some(stripped) = s.strip_prefix("cortex_step_type_") {
        s = stripped.to_string();
    }
    for prefix in [
        "mcp_t3-code_",
        "mcp__t3_code__",
        "mcp__t3-code__",
        "mcp_t3_code_",
    ] {
        if let Some(stripped) = s.strip_prefix(prefix) {
            return stripped.to_string();
        }
    }
    s
}

fn is_shell_tool(norm: &str) -> bool {
    matches!(
        norm,
        "run_command" | "bash" | "shell" | "exec_command" | "shell_command"
    )
}

fn is_verifier_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty()
        || is_helper_worker_name(&lower)
        || lower == "coordinator"
        || lower.starts_with("coordinator-")
    {
        return false;
    }
    lower.contains("verif") || lower.contains("audit") || lower.contains("review")
}

fn is_verifier_worker(name: &str, brief: &str) -> bool {
    if is_helper_worker_name(name) {
        return false;
    }
    if is_verifier_name(name) {
        return true;
    }
    let brief_lower = brief.to_ascii_lowercase();
    [
        "read-only verifier",
        "readonly verifier",
        "read-only reviewer",
        "read-only auditor",
        "you are a verifier",
        "you are the verifier",
        "you are this swarm's verifier",
    ]
    .iter()
    .any(|marker| brief_lower.contains(marker))
}

fn parse_json_object_value(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(|v| v.is_object()),
        _ => None,
    }
}

fn parse_response_obj_inner(val: &Value, depth: u8) -> Option<Value> {
    let root = parse_json_object_value(val)?;
    if depth >= 3 {
        return Some(root);
    }
    for key in ["structuredContent", "structured_content"] {
        if let Some(obj) = root.get(key).and_then(parse_json_object_value) {
            return parse_response_obj_inner(&obj, depth + 1).or(Some(obj));
        }
    }
    if let Some(items) = root.get("content").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(text_val) = item.get("text") {
                if let Some(obj) = parse_json_object_value(text_val) {
                    return parse_response_obj_inner(&obj, depth + 1).or(Some(obj));
                }
            }
        }
    }
    if let Some(output_obj) = root.get("output").and_then(parse_json_object_value) {
        return parse_response_obj_inner(&output_obj, depth + 1).or(Some(output_obj));
    }
    Some(root)
}

fn parse_response_obj(response: Option<&Value>) -> Option<Value> {
    parse_response_obj_inner(response?, 0)
}

fn extract_task_id(val: &Value) -> Option<String> {
    ["taskId", "task_id", "id"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_TASK_ID_CHARS))
}

fn extract_model(val: &Value) -> String {
    let from_target = val
        .get("target")
        .and_then(|v| v.as_object())
        .and_then(|target| {
            target
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let raw = from_target
        .or_else(|| {
            val.get("model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    truncate_chars(raw, MAX_MODEL_CHARS)
}

fn infer_provider_from_model(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("opencode-go/") || lower.starts_with("opencode/") {
        "opencode"
    } else if lower.starts_with("deepseek/") {
        "deepseek"
    } else if lower.starts_with("gemini-") {
        "antigravity"
    } else {
        ""
    }
}

fn extract_provider(val: &Value) -> String {
    let keys = [
        "providerInstanceId",
        "provider_instance_id",
        "driverKind",
        "driver_kind",
        "provider",
    ];
    let from_target = val
        .get("target")
        .and_then(|v| v.as_object())
        .and_then(|target| {
            keys.iter().find_map(|k| {
                target
                    .get(*k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        });
    let raw = from_target
        .or_else(|| {
            keys.iter().find_map(|k| {
                val.get(*k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
        .unwrap_or("");
    if !raw.is_empty() {
        return truncate_chars(raw, MAX_PROVIDER_CHARS);
    }
    let model = extract_model(val);
    truncate_chars(infer_provider_from_model(&model), MAX_PROVIDER_CHARS)
}

fn map_delegate_terminal_status(val: &Value) -> Option<&'static str> {
    let resp_status = val
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase());
    if let Some(ref s) = resp_status {
        match s.as_str() {
            "completed" => return Some("completed"),
            "failed" | "error" => return Some("failed"),
            "cancelled" | "canceled" => return Some("cancelled"),
            _ => {}
        }
    }
    let work_state = val
        .get("workState")
        .or_else(|| val.get("work_state"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase());
    if let Some(ref ws) = work_state {
        match ws.as_str() {
            "result_available" => return Some("completed"),
            "failed" | "error" => return Some("failed"),
            "cancelled" | "canceled" => return Some("cancelled"),
            _ => {}
        }
    }
    None
}

fn has_valid_path_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn normalize_path_candidate(raw: &str) -> Option<String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | '*' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'))
        .trim_end_matches(|c: char| matches!(c, ',' | ';' | ':' | '.' | '!' | '?'))
        .replace('\\', "/");

    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    for glob_tail in ["/**", "/*"] {
        if let Some(prefix) = s.strip_suffix(glob_tail) {
            if !prefix.is_empty() {
                s = format!("{}/", prefix.trim_end_matches('/'));
            }
        }
    }

    if s.is_empty() || s == "." || s == ".." {
        return None;
    }
    if s.contains("://") || s.starts_with('/') || s.starts_with('~') {
        return None;
    }
    if s.starts_with('@') || s.starts_with('-') || s.starts_with('#') || s.starts_with('$') {
        return None;
    }

    let trailing_slash = s.ends_with('/');
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if PROSE_SLASH_STOPWORDS.contains(&lower.as_str()) {
        return None;
    }

    let segs: Vec<&str> = trimmed.split('/').collect();
    if !segs.iter().all(|seg| has_valid_path_segment(seg)) {
        return None;
    }

    if segs.len() == 1 {
        let seg = segs[0];
        if trailing_slash {
            if KNOWN_REPO_DIRS.contains(&lower.as_str()) {
                return Some(truncate_chars(&format!("{}/", trimmed), MAX_PATH_CHARS));
            }
            return None;
        }
        let (_, ext) = seg.rsplit_once('.')?;
        let ext_lower = ext.to_ascii_lowercase();
        if KNOWN_FILE_EXTS.contains(&ext_lower.as_str()) && !seg.starts_with('.') {
            return Some(truncate_chars(trimmed, MAX_PATH_CHARS));
        }
        return None;
    }

    // Multi-segment relative path (`a/b` or `a/b/`).
    if trailing_slash {
        return Some(truncate_chars(&format!("{}/", trimmed), MAX_PATH_CHARS));
    }
    let last = segs[segs.len() - 1];
    let has_file_ext = last
        .rsplit_once('.')
        .map(|(stem, ext)| {
            !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && ext.bytes().any(|b| b.is_ascii_alphabetic())
        })
        .unwrap_or(false);
    let first_lower = segs[0].to_ascii_lowercase();
    if has_file_ext || KNOWN_REPO_DIRS.contains(&first_lower.as_str()) {
        return Some(truncate_chars(trimmed, MAX_PATH_CHARS));
    }
    None
}

fn find_negative_marker_byte_idx(lower_line: &str) -> Option<usize> {
    NEGATIVE_OWNERSHIP_MARKERS
        .iter()
        .filter_map(|m| lower_line.find(m))
        .min()
}

fn contains_phrase_word_boundary(lower: &str, phrase: &str) -> bool {
    let bytes = lower.as_bytes();
    let pbytes = phrase.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(phrase) {
        let idx = start + rel;
        let left_ok = idx == 0
            || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let end = idx + pbytes.len();
        let right_ok = pbytes.last() == Some(&b' ')
            || end >= bytes.len()
            || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_readonly_reference_line(lower: &str) -> bool {
    READONLY_REFERENCE_MARKERS
        .iter()
        .any(|m| contains_phrase_word_boundary(lower, m))
}

fn is_positive_ownership_line(lower: &str, is_heading: bool) -> bool {
    if POSITIVE_OWNERSHIP_MARKERS
        .iter()
        .any(|m| lower.contains(m))
    {
        return true;
    }
    if is_heading && lower.contains("ownership") {
        return true;
    }
    let stripped = lower
        .trim_start_matches(['-', '*', '+', ' ', '\t'])
        .trim_start();
    stripped.starts_with("own ")
}

fn is_unrelated_section_heading(trimmed: &str, lower: &str) -> bool {
    let is_heading = trimmed.starts_with('#');
    if is_positive_ownership_line(lower, is_heading) {
        return false;
    }
    if is_heading {
        return true;
    }
    trimmed.ends_with(':')
        && !trimmed.starts_with(['-', '*', '+'])
        && !trimmed.contains('/')
        && !trimmed.contains('.')
        && trimmed.split_whitespace().count() <= 5
}

fn is_boilerplate_meta_file(path: &str) -> bool {
    let lower = path.trim_end_matches('/').to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(base, "agents.md" | "claude.md")
        || lower == ".github/pull_request_template.md"
        || lower.ends_with("/.github/pull_request_template.md")
}

/// Extract normalized relative file/dir paths owned by a worker from a brief/task text,
/// skipping negative-ownership clauses (`Do NOT touch`, `must not touch`, etc.), read-only
/// reference lines, boilerplate meta files (unless explicitly under a positive ownership
/// marker), URLs, and absolute system paths. Prefers paths from explicit positive ownership
/// lines/sections when present, falling back to full-text filtered extraction otherwise.
/// Capped at 16 unique paths.
pub fn extract_owned_paths(text: &str) -> Vec<String> {
    let mut pos_out: Vec<String> = Vec::new();
    let mut pos_seen: HashSet<String> = HashSet::new();
    let mut fallback_out: Vec<String> = Vec::new();
    let mut fallback_seen: HashSet<String> = HashSet::new();
    let mut in_neg_section = false;
    let mut in_pos_section = false;
    let mut pos_section_from_heading = false;
    let mut saw_positive_marker = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            in_neg_section = false;
            if in_pos_section && !pos_section_from_heading {
                in_pos_section = false;
            }
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_heading = trimmed.starts_with('#');
        let neg_idx = find_negative_marker_byte_idx(&lower);
        let prefix_lower = match neg_idx {
            Some(idx) => &lower[..idx],
            None => lower.as_str(),
        };
        let has_pos_on_line = is_positive_ownership_line(prefix_lower, is_heading);

        if has_pos_on_line {
            saw_positive_marker = true;
            in_neg_section = false;
            if neg_idx.is_none() {
                in_pos_section = true;
                pos_section_from_heading = is_heading;
            }
        } else if is_unrelated_section_heading(trimmed, &lower) {
            in_pos_section = false;
            pos_section_from_heading = false;
        }

        if let Some(idx) = neg_idx {
            in_pos_section = false;
            pos_section_from_heading = false;
            if is_heading
                || idx == 0
                || trimmed[..idx]
                    .trim()
                    .trim_start_matches(['-', '*', ' '])
                    .is_empty()
            {
                in_neg_section = true;
                continue;
            }
            // Keep only the positive prefix on mixed lines like "Own src/a.rs; do not touch src/b.rs".
            let raw_prefix = &trimmed[..idx];
            let prefix = raw_prefix.strip_suffix('(').unwrap_or(raw_prefix);
            let prefix_l = prefix.to_ascii_lowercase();
            if has_pos_on_line || !is_readonly_reference_line(&prefix_l) {
                if has_pos_on_line {
                    collect_paths_from_slice(prefix, true, &mut pos_seen, &mut pos_out);
                }
                collect_paths_from_slice(
                    prefix,
                    has_pos_on_line,
                    &mut fallback_seen,
                    &mut fallback_out,
                );
            }
            continue;
        }

        if in_neg_section {
            if is_heading {
                in_neg_section = false;
            } else {
                continue;
            }
        }

        if !has_pos_on_line && is_readonly_reference_line(&lower) {
            continue;
        }

        let in_pos = has_pos_on_line || in_pos_section;
        if in_pos {
            collect_paths_from_slice(trimmed, true, &mut pos_seen, &mut pos_out);
        }
        collect_paths_from_slice(trimmed, in_pos, &mut fallback_seen, &mut fallback_out);
    }

    if saw_positive_marker && !pos_out.is_empty() {
        pos_out
    } else {
        fallback_out
    }
}

fn collect_paths_from_slice(
    slice: &str,
    allow_meta: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    for token in slice.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '=' | '|')
    }) {
        if out.len() >= MAX_OWNED_PATHS {
            break;
        }
        if let Some(path) = normalize_path_candidate(token) {
            if !allow_meta && is_boilerplate_meta_file(&path) {
                continue;
            }
            if seen.insert(path.clone()) {
                out.push(path);
            }
        }
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.ends_with('/') && b.starts_with(a) {
        return true;
    }
    if b.ends_with('/') && a.starts_with(b) {
        return true;
    }
    if b.starts_with(a) && b.as_bytes().get(a.len()) == Some(&b'/') {
        return true;
    }
    if a.starts_with(b) && a.as_bytes().get(b.len()) == Some(&b'/') {
        return true;
    }
    false
}

#[derive(Debug, Clone)]
struct ShellToken {
    text: String,
    quoted: bool,
}

fn tokenize_shell_segment(segment: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut was_quoted = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in segment.chars() {
        if escaped {
            cur.push(ch);
            in_token = true;
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            in_token = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            in_token = true;
            was_quoted = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_token = true;
            was_quoted = true;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && !in_token {
                break;
            }
            if ch.is_whitespace() {
                if in_token {
                    tokens.push(ShellToken {
                        text: std::mem::take(&mut cur),
                        quoted: was_quoted,
                    });
                    in_token = false;
                    was_quoted = false;
                }
                continue;
            }
        }
        cur.push(ch);
        in_token = true;
    }

    if in_token {
        tokens.push(ShellToken {
            text: cur,
            quoted: was_quoted,
        });
    }
    tokens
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
    tok.rsplit('/').next().unwrap_or(tok).to_ascii_lowercase()
}

fn is_redirect_operator(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    let mut i = 0usize;
    if tok.starts_with("&>") {
        return tok == "&>" || tok == "&>>";
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    matches!(
        &tok[i..],
        ">" | ">>" | "<" | "<<" | "<<<" | "<>" | ">|" | ">&" | "<&"
    )
}

fn is_self_contained_redirect(tok: &str) -> bool {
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

fn strip_redirections(tokens: Vec<ShellToken>) -> Vec<ShellToken> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut skip_next = false;
    for tok in tokens {
        if skip_next {
            skip_next = false;
            continue;
        }
        if !tok.quoted {
            if is_redirect_operator(&tok.text) {
                skip_next = true;
                continue;
            }
            if is_self_contained_redirect(&tok.text) {
                continue;
            }
        }
        out.push(tok);
    }
    out
}

fn extract_commit_and_branch_refs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in text.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '=' | '|')
    }) {
        if out.len() >= MAX_COMMIT_REFS {
            break;
        }
        let cleaned = raw
            .trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | '*' | '.'))
            .trim_end_matches(':');
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        let is_sha = lower.len() >= 7
            && lower.len() <= 40
            && lower.bytes().all(|b| b.is_ascii_hexdigit())
            && lower.bytes().any(|b| b.is_ascii_digit())
            && !lower.bytes().all(|b| b.is_ascii_digit());
        let is_branch = (lower.starts_with("swarm-") || lower.starts_with("swarm/"))
            && lower.len() > 6
            && lower
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'));
        if (is_sha || is_branch) && seen.insert(lower.clone()) {
            out.push(truncate_chars(&lower, MAX_PATH_CHARS));
        }
    }
    out
}

fn ends_with_shell_continuation_op(buf: &str) -> bool {
    let trimmed = buf.trim_end();
    trimmed.ends_with("&&")
        || trimmed.ends_with("||")
        || (trimmed.ends_with('|') && !trimmed.ends_with("||"))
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
                if paren_depth > 0 || brace_depth > 0 || ends_with_shell_continuation_op(&buf) {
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
                if ch == '\n' && ends_with_shell_continuation_op(&buf) {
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

fn clause_safe_and_segments(clause: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = clause.chars().collect();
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

fn clause_mentions_errexit_off(clause: &str) -> bool {
    if clause.contains("+o") && clause.contains("errexit") {
        return true;
    }
    for tok in clause.split_whitespace() {
        if tok.starts_with('+')
            && !tok.starts_with("++")
            && tok.len() > 1
            && tok[1..].bytes().all(|b| b.is_ascii_alphabetic())
            && tok[1..].contains('e')
        {
            return true;
        }
    }
    false
}

/// Parse a standalone `set` builtin command for valid POSIX/Bash `errexit` (`-e` / `-o errexit`)
/// toggles. Returns `Some(true)` on enable, `Some(false)` on disable (`+e` / `+o errexit`),
/// or `None` for invalid bundles, compound syntax, or unrelated commands.
fn parse_set_errexit_toggle(segment: &str) -> Option<bool> {
    if has_compound_or_subst_syntax(segment) {
        return None;
    }
    let trimmed = segment.trim_start();
    if let Some(first_word) = trimmed.split_whitespace().next() {
        if matches!(
            first_word,
            "if" | "elif" | "else" | "then" | "fi" | "while" | "until" | "for" | "do" | "done" | "case" | "esac"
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

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ControlFlowKind {
    Opener,
    Closer,
    Mid,
}

/// Split a single clause into top-level sub-command elements across unquoted `&&`, `||`, `|`
/// (respecting single/double quotes, backslash escapes, `#` comments, and balanced `(...)`/`{...}`).
fn split_top_level_subcommands(clause: &str) -> Vec<String> {
    let chars: Vec<char> = clause.chars().collect();
    let mut elements = Vec::new();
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
                buf.push(' ');
                at_comment_start = true;
            }
            i += 1;
            continue;
        }
        if !in_single && ch == '\\' {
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
            if paren_depth == 0 && brace_depth == 0 {
                if ch == '&' && chars.get(i + 1) == Some(&'&') {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        elements.push(trimmed.to_string());
                    }
                    buf.clear();
                    at_comment_start = true;
                    i += 2;
                    continue;
                }
                if ch == '|' && !(i > 0 && chars[i - 1] == '>') {
                    let is_or_or = chars.get(i + 1) == Some(&'|');
                    let is_pipe_amp = !is_or_or && chars.get(i + 1) == Some(&'&');
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        elements.push(trimmed.to_string());
                    }
                    buf.clear();
                    at_comment_start = true;
                    i += if is_or_or || is_pipe_amp { 2 } else { 1 };
                    continue;
                }
            }
        }
        buf.push(ch);
        at_comment_start =
            !in_single && !in_double && (ch.is_whitespace() || ch == '&' || ch == '|' || ch == '(');
        i += 1;
    }
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        elements.push(trimmed.to_string());
    }
    elements
}

/// Extract leading shell control-flow keyword (unquoted) from a sub-command element.
fn element_control_flow_kind(elem: &str) -> Option<ControlFlowKind> {
    let mut words = elem.trim_start().split_whitespace();
    let first = loop {
        let w = words.next()?;
        if w == "!" {
            continue;
        }
        break w;
    };
    match first {
        "if" | "for" | "while" | "until" | "case" => Some(ControlFlowKind::Opener),
        "fi" | "done" | "esac" => Some(ControlFlowKind::Closer),
        "then" | "elif" | "else" | "do" => Some(ControlFlowKind::Mid),
        _ => None,
    }
}

/// `#`-comment-aware POSIX shell parser that extends `final_clause_safe_and_segments`
/// to multi-clause commands guarded by unconditional `set -e` / `set -euo pipefail` /
/// `set -o errexit` (strict `&&`-only, NO `||`, NO unguarded `|`, NO standalone `&`,
/// NO leading `!`; stops tracking `errexit` if `set +e` / `set +o errexit` appears or
/// inside control-flow blocks). Falls back to `final_clause_safe_and_segments` when
/// `set -e` is not active.
pub(crate) fn errexit_safe_and_segments(cmd: &str) -> Option<Vec<String>> {
    let clauses = split_top_level_clauses(cmd);
    if clauses.len() <= 1 {
        return final_clause_safe_and_segments(cmd);
    }

    let mut errexit = false;
    let mut saw_errexit = false;
    let mut cf_depth: usize = 0;
    let mut accumulated: Vec<String> = Vec::new();
    let last_idx = clauses.len() - 1;

    for (idx, clause) in clauses.iter().enumerate() {
        let is_last = idx == last_idx;
        let mut saw_cf = false;
        for elem in split_top_level_subcommands(clause) {
            match element_control_flow_kind(&elem) {
                Some(ControlFlowKind::Opener) => {
                    cf_depth = cf_depth.saturating_add(1);
                    saw_cf = true;
                }
                Some(ControlFlowKind::Closer) => {
                    cf_depth = cf_depth.saturating_sub(1);
                    saw_cf = true;
                }
                Some(ControlFlowKind::Mid) => {
                    saw_cf = true;
                }
                None => {}
            }
        }
        if saw_cf {
            if clause_mentions_errexit_off(clause) {
                errexit = false;
            }
            continue;
        }

        if cf_depth > 0 {
            if clause_mentions_errexit_off(clause) {
                errexit = false;
            }
            continue;
        }

        if let Some(segs) = clause_safe_and_segments(clause) {
            let mut still_leading_set = true;
            for seg in segs {
                if let Some(toggle) = parse_set_errexit_toggle(&seg) {
                    if !toggle {
                        errexit = false;
                        still_leading_set = false;
                    } else if still_leading_set {
                        errexit = true;
                        saw_errexit = true;
                    }
                    continue;
                }
                still_leading_set = false;
                if errexit || is_last {
                    accumulated.push(seg);
                }
            }
        } else if clause_mentions_errexit_off(clause) {
            errexit = false;
        }
    }

    if !saw_errexit {
        return final_clause_safe_and_segments(cmd);
    }
    if accumulated.is_empty() {
        None
    } else {
        Some(accumulated)
    }
}

fn extract_swarm_dir_ref(target_dir: &str) -> Option<String> {
    let norm = target_dir.replace('\\', "/");
    for seg in norm.rsplit('/') {
        let trimmed = seg.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("swarm-") && lower.len() > "swarm-".len() {
            return Some(truncate_chars(trimmed, MAX_PATH_CHARS));
        }
    }
    None
}

fn parse_git_landing_segment(segment: &str) -> Option<(Option<String>, Vec<String>, bool)> {
    let tokens = strip_redirections(tokenize_shell_segment(segment));
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if !tok.quoted && is_env_assignment(&tok.text) {
            idx += 1;
            continue;
        }
        let base = cmd_basename(&tok.text);
        if base == "env" || base == "command" || base == "exec" {
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= tokens.len() || cmd_basename(&tokens[idx].text) != "git" {
        return None;
    }
    idx += 1;

    let mut target_dir: Option<String> = None;
    while idx < tokens.len() {
        let t = tokens[idx].text.as_str();
        if t == "-C" || t == "--work-tree" || t == "--git-dir" {
            if let Some(val) = tokens.get(idx + 1) {
                let trimmed = val.text.trim();
                if !trimmed.is_empty() {
                    target_dir = Some(trimmed.to_string());
                }
            }
            idx += 2;
            continue;
        }
        if let Some(val) = t
            .strip_prefix("--work-tree=")
            .or_else(|| t.strip_prefix("--git-dir="))
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                target_dir = Some(trimmed.to_string());
            }
            idx += 1;
            continue;
        }
        if matches!(t, "-c" | "--namespace" | "--exec-path") {
            idx += 2;
            continue;
        }
        if t.starts_with("--namespace=")
            || t.starts_with("--exec-path=")
            || matches!(
                t,
                "--no-pager"
                    | "--bare"
                    | "-p"
                    | "-P"
                    | "--paginate"
                    | "--no-replace-objects"
                    | "--literal-pathspecs"
            )
        {
            idx += 1;
            continue;
        }
        break;
    }

    let Some(subcmd) = tokens.get(idx).map(|t| t.text.as_str()) else {
        return None;
    };
    if subcmd == "push" {
        let mut positional: Vec<String> = Vec::new();
        let mut end_of_flags = false;
        let mut i = idx + 1;
        while i < tokens.len() {
            let t = tokens[i].text.as_str();
            if !end_of_flags {
                if matches!(t, "--dry-run" | "-n" | "--delete" | "-d" | "--help" | "-h") {
                    return None;
                }
                if t.starts_with('-')
                    && !t.starts_with("--")
                    && !t.starts_with("-o")
                    && t.len() > 2
                    && t[1..]
                        .bytes()
                        .any(|b| matches!(b, b'd' | b'n' | b'h'))
                {
                    return None;
                }
                if t == "--" {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                if matches!(
                    t,
                    "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec" | "--upload-pack"
                ) {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') {
                    i += 1;
                    continue;
                }
            }
            let cleaned = t.trim();
            if !cleaned.is_empty() {
                positional.push(cleaned.to_string());
            }
            i += 1;
        }

        let mut refs: Vec<String> = Vec::new();
        if let Some(ref dir) = target_dir {
            if let Some(swarm_ref) = extract_swarm_dir_ref(dir) {
                refs.push(swarm_ref);
            }
        }
        let ref_args: &[String] = if positional.len() >= 2 {
            &positional[1..]
        } else if positional.len() == 1 {
            let only = positional[0].trim_start_matches('+');
            let lower = only.to_ascii_lowercase();
            if only.contains(':') || lower.starts_with("swarm-") || lower.starts_with("swarm/") {
                &positional[..]
            } else {
                &[]
            }
        } else {
            &[]
        };
        for raw in ref_args {
            let stripped = raw.trim().trim_start_matches('+');
            // Skip deletion refspecs like `:old-branch`.
            if stripped.is_empty() || stripped.starts_with(':') {
                continue;
            }
            refs.push(truncate_chars(stripped, MAX_PATH_CHARS));
        }

        if refs.is_empty() {
            return None;
        }
        return Some((target_dir, refs, false));
    }

    if subcmd == "rebase" {
        let mut refs: Vec<String> = Vec::new();
        let mut is_continue = false;
        let mut end_of_flags = false;
        let mut i = idx + 1;
        while i < tokens.len() {
            let t = tokens[i].text.as_str();
            if !end_of_flags {
                if matches!(
                    t,
                    "--abort"
                        | "--quit"
                        | "--skip"
                        | "--help"
                        | "-h"
                        | "--show-current-patch"
                        | "--edit-todo"
                ) {
                    return None;
                }
                if t == "--continue" {
                    is_continue = true;
                    i += 1;
                    continue;
                }
                if t == "--" {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                if matches!(
                    t,
                    "--onto"
                        | "-s"
                        | "--strategy"
                        | "-X"
                        | "--strategy-option"
                        | "-x"
                        | "--exec"
                        | "--empty"
                        | "--whitespace"
                ) {
                    i += 2;
                    continue;
                }
                if t.starts_with('-') {
                    i += 1;
                    continue;
                }
            }
            let cleaned = t.trim();
            if !cleaned.is_empty() {
                refs.push(truncate_chars(cleaned, MAX_PATH_CHARS));
            }
            i += 1;
        }

        if refs.is_empty() && !is_continue {
            return None;
        }
        return Some((target_dir, refs, is_continue));
    }

    if subcmd != "cherry-pick" && subcmd != "merge" {
        return None;
    }

    let mut refs: Vec<String> = Vec::new();
    let mut is_continue = false;
    let mut end_of_flags = false;
    let mut i = idx + 1;
    while i < tokens.len() {
        let t = tokens[i].text.as_str();
        if !end_of_flags {
            if matches!(t, "--abort" | "--quit" | "--skip" | "--help" | "-h") {
                return None;
            }
            if t == "--continue" {
                is_continue = true;
                i += 1;
                continue;
            }
            if t == "--" {
                end_of_flags = true;
                i += 1;
                continue;
            }
            if matches!(
                t,
                "-m" | "--mainline"
                    | "-s"
                    | "--strategy"
                    | "-X"
                    | "--strategy-option"
                    | "-F"
                    | "--file"
                    | "-S"
                    | "--gpg-sign"
                    | "--cleanup"
                    | "--into-name"
            ) {
                i += 2;
                continue;
            }
            if t.starts_with('-') {
                i += 1;
                continue;
            }
        }
        let cleaned = t.trim();
        if !cleaned.is_empty() {
            refs.push(truncate_chars(cleaned, MAX_PATH_CHARS));
        }
        i += 1;
    }

    if refs.is_empty() && !is_continue {
        return None;
    }
    Some((target_dir, refs, is_continue))
}

fn parse_board_message_object(
    m: &serde_json::Map<String, Value>,
    require_agent: bool,
) -> Option<(Option<u64>, String, String)> {
    let seq = m.get("seq").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    });
    let agent = ["agent", "from", "sender", "author"]
        .iter()
        .find_map(|k| m.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .unwrap_or("");
    if require_agent && agent.is_empty() {
        return None;
    }
    let text = ["text", "message", "body", "content"]
        .iter()
        .find_map(|k| m.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .unwrap_or("");
    if text.is_empty() {
        return None;
    }
    Some((seq, truncate_chars(agent, MAX_NAME_CHARS), text.to_string()))
}

fn collect_board_messages_from_value(
    val: &Value,
    depth: u8,
    out: &mut Vec<(Option<u64>, String, String)>,
) {
    if depth > 4 {
        return;
    }
    match val {
        Value::String(raw) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw.trim()) {
                if parsed.is_object() || parsed.is_array() {
                    collect_board_messages_from_value(&parsed, depth + 1, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(m) = item.as_object() {
                    if m.get("type").and_then(|v| v.as_str()) == Some("text")
                        && m.get("agent").is_none()
                        && m.get("from").is_none()
                        && m.get("sender").is_none()
                        && m.get("author").is_none()
                    {
                        if let Some(text_val) = m.get("text") {
                            collect_board_messages_from_value(text_val, depth + 1, out);
                            continue;
                        }
                    }
                    if let Some(msg) = parse_board_message_object(m, false) {
                        out.push(msg);
                    }
                }
            }
        }
        Value::Object(map) => {
            for key in ["messages", "events", "posts"] {
                if let Some(items) = map.get(key).and_then(|v| v.as_array()) {
                    for item in items {
                        if let Some(m) = item.as_object() {
                            if let Some(msg) = parse_board_message_object(m, false) {
                                out.push(msg);
                            }
                        }
                    }
                    if !out.is_empty() {
                        return;
                    }
                }
            }

            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = map.get(key) {
                    let before = out.len();
                    collect_board_messages_from_value(child, depth + 1, out);
                    if out.len() > before {
                        return;
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                let before = out.len();
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        collect_board_messages_from_value(text_val, depth + 1, out);
                    }
                }
                if out.len() > before {
                    return;
                }
            }
            if let Some(output_val) = map.get("output") {
                let before = out.len();
                collect_board_messages_from_value(output_val, depth + 1, out);
                if out.len() > before {
                    return;
                }
            }

            if let Some(msg) = parse_board_message_object(map, true) {
                out.push(msg);
            }
        }
        _ => {}
    }
}

fn parse_board_messages(response: Option<&Value>) -> Vec<(Option<u64>, String, String)> {
    let Some(resp) = response else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_board_messages_from_value(resp, 0, &mut out);
    out
}

/// Extract the target worker name when `tool_name` normalizes to `"swarm"` and `args.action == "kill"`.
pub fn detect_swarm_kill_target(tool_name: &str, args: Option<&Value>) -> Option<String> {
    if normalize_tool_name(tool_name) != "swarm" {
        return None;
    }
    let args_val = args?;
    let action = args_val
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)?;
    if !action.eq_ignore_ascii_case("kill") {
        return None;
    }
    let name = args_val
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(truncate_chars(name, MAX_NAME_CHARS))
}

/// Return the matching worker if `name` refers to a non-helper isolated (`share`/`branch`)
/// worker that has not yet landed and is done, was previously done, or has recorded commit refs.
pub fn find_unlanded_worker_for_kill<'a>(
    tracking: &'a SwarmTracking,
    name: &str,
) -> Option<&'a SwarmWorker> {
    let target = name.trim();
    if target.is_empty() || is_helper_worker_name(target) {
        return None;
    }
    tracking.workers.iter().find(|w| {
        w.name == target
            && !is_helper_worker_name(&w.name)
            && is_isolated_workspace(&w.workspace)
            && !w.landed
            && (w.status == "done" || w.was_done || !w.commit_refs.is_empty())
    })
}

/// Detect a swarm, board, delegate, or git-landing event from a completed tool call.
/// Returns `None` on failed tool calls (`has_error == true`), malformed inputs, or unrelated tools.
pub fn detect_swarm_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
) -> Option<SwarmToolEvent> {
    if has_error {
        return None;
    }
    let norm = normalize_tool_name(tool_name);
    let empty_obj = Value::Object(serde_json::Map::new());
    let args_val = args.unwrap_or(&empty_obj);

    if norm == "tool_call" {
        let _ = args?;
        let inner_name = args_val
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if normalize_tool_name(inner_name) == "tool_call" {
            return None;
        }
        let parsed_inner_args = match args_val.get("arguments") {
            Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok()?,
            Some(v @ Value::Object(_)) => v.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        return detect_swarm_tool_call(inner_name, Some(&parsed_inner_args), response, false);
    }

    if is_shell_tool(&norm) {
        let cmd = ["CommandLine", "command", "cmd"]
            .iter()
            .find_map(|k| args_val.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty() {
            return None;
        }
        let segments = errexit_safe_and_segments(cmd)?;
        let mut landed: Option<(Option<String>, Vec<String>, bool)> = None;
        for seg in segments {
            if let Some((dir, refs, is_cont)) = parse_git_landing_segment(&seg) {
                if let Some((ref mut prev_dir, ref mut prev_refs, ref mut prev_cont)) = landed {
                    *prev_dir = dir;
                    prev_refs.extend(refs);
                    *prev_cont |= is_cont;
                } else {
                    landed = Some((dir, refs, is_cont));
                }
            }
        }
        if let Some((target_dir, refs, is_continue)) = landed {
            return Some(SwarmToolEvent::GitLanded {
                target_dir,
                refs,
                is_continue,
            });
        }
        return None;
    }

    match norm.as_str() {
        "swarm" => {
            let action = args_val
                .get("action")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())?;
            match action.as_str() {
                "title" => {
                    let title = args_val
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some(SwarmToolEvent::TitleSet {
                        title: truncate_chars(title, MAX_TITLE_CHARS),
                    })
                }
                "add" => {
                    let base_name = args_val
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let workspace = normalize_workspace(
                        args_val.get("workspace").and_then(|v| v.as_str()),
                    );
                    let brief = args_val
                        .get("brief")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let now = now_secs();

                    let tasks: Option<Vec<&str>> = args_val
                        .get("tasks")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
                        .filter(|v: &Vec<&str>| !v.is_empty());

                    let workers = if let Some(task_list) = tasks {
                        task_list
                            .into_iter()
                            .take(MAX_WORKERS)
                            .enumerate()
                            .map(|(idx, task_str)| {
                                let wname = truncate_chars(
                                    &format!("{}-{}", base_name, idx + 1),
                                    MAX_NAME_CHARS,
                                );
                                let combined = if brief.is_empty() {
                                    task_str.to_string()
                                } else {
                                    format!("{}\n{}", brief, task_str)
                                };
                                SwarmWorker {
                                    is_verifier: is_verifier_worker(&wname, &combined),
                                    owned_paths: extract_owned_paths(&combined),
                                    commit_refs: Vec::new(),
                                    was_done: false,
                                    name: wname,
                                    workspace: workspace.clone(),
                                    status: "active".to_string(),
                                    landed: false,
                                    updated_at: now,
                                }
                            })
                            .collect()
                    } else if let Some(n) = args_val
                        .get("n")
                        .and_then(|v| v.as_u64())
                        .filter(|&n| n > 1)
                    {
                        let count = (n as usize).min(MAX_WORKERS);
                        let owned = extract_owned_paths(brief);
                        (1..=count)
                            .map(|idx| {
                                let wname = truncate_chars(
                                    &format!("{}-{}", base_name, idx),
                                    MAX_NAME_CHARS,
                                );
                                SwarmWorker {
                                    is_verifier: is_verifier_worker(&wname, brief),
                                    owned_paths: owned.clone(),
                                    commit_refs: Vec::new(),
                                    was_done: false,
                                    name: wname,
                                    workspace: workspace.clone(),
                                    status: "active".to_string(),
                                    landed: false,
                                    updated_at: now,
                                }
                            })
                            .collect()
                    } else {
                        let wname = truncate_chars(base_name, MAX_NAME_CHARS);
                        vec![SwarmWorker {
                            is_verifier: is_verifier_worker(&wname, brief),
                            owned_paths: extract_owned_paths(brief),
                            commit_refs: Vec::new(),
                            was_done: false,
                            name: wname,
                            workspace,
                            status: "active".to_string(),
                            landed: false,
                            updated_at: now,
                        }]
                    };
                    Some(SwarmToolEvent::WorkersAdded { workers })
                }
                "kill" => {
                    let name = args_val
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some(SwarmToolEvent::WorkerKilled {
                        name: truncate_chars(name, MAX_NAME_CHARS),
                    })
                }
                _ => None,
            }
        }
        "post_message" => {
            let text = args_val
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some(SwarmToolEvent::BoardObserved {
                messages: vec![(None, "coordinator".to_string(), text.to_string())],
            })
        }
        "read_board" | "swarm_wait" => {
            let messages = parse_board_messages(response);
            if messages.is_empty() {
                None
            } else {
                Some(SwarmToolEvent::BoardObserved { messages })
            }
        }
        "delegate_task" => {
            let resp_obj = parse_response_obj(response);
            let task_id = resp_obj
                .as_ref()
                .and_then(extract_task_id)
                .or_else(|| extract_task_id(args_val))?;
            let title = args_val
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| truncate_chars(s.trim(), MAX_TITLE_CHARS))
                .unwrap_or_default();
            let role = args_val
                .get("role")
                .and_then(|v| v.as_str())
                .map(|s| truncate_chars(&s.trim().to_ascii_lowercase(), MAX_ROLE_CHARS))
                .unwrap_or_default();
            let isolation =
                normalize_isolation(args_val.get("isolation").and_then(|v| v.as_str()));
            let mut provider = extract_provider(args_val);
            if provider.is_empty() {
                if let Some(ref r) = resp_obj {
                    provider = extract_provider(r);
                }
            }
            let mut model = extract_model(args_val);
            if model.is_empty() {
                if let Some(ref r) = resp_obj {
                    model = extract_model(r);
                }
            }
            let owned_paths = args_val
                .get("task")
                .and_then(|v| v.as_str())
                .map(extract_owned_paths)
                .unwrap_or_default();
            let mode = args_val
                .get("mode")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let status = if mode == "wait" {
                resp_obj
                    .as_ref()
                    .and_then(map_delegate_terminal_status)
                    .unwrap_or("running")
                    .to_string()
            } else {
                "running".to_string()
            };
            Some(SwarmToolEvent::DelegateStarted {
                child: DelegatedChild {
                    task_id,
                    title,
                    role,
                    isolation,
                    provider,
                    model,
                    status,
                    owned_paths,
                    updated_at: now_secs(),
                },
            })
        }
        "task_status" => {
            let resp_obj = parse_response_obj(response)?;
            let task_id = extract_task_id(args_val).or_else(|| extract_task_id(&resp_obj))?;
            let status = map_delegate_terminal_status(&resp_obj)?;
            Some(SwarmToolEvent::DelegateUpdated {
                task_id,
                status: status.to_string(),
            })
        }
        "task_cancel" => {
            let resp_obj = parse_response_obj(response);
            let task_id = extract_task_id(args_val)
                .or_else(|| resp_obj.as_ref().and_then(extract_task_id))?;
            Some(SwarmToolEvent::DelegateUpdated {
                task_id,
                status: "cancelled".to_string(),
            })
        }
        _ => None,
    }
}

fn strip_inline_backticks(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let tick_run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let mut scan = i + tick_run;
            let mut found_close = None;
            while scan < bytes.len() {
                if bytes[scan] == b'`' {
                    let close_run = bytes[scan..].iter().take_while(|&&b| b == b'`').count();
                    if close_run == tick_run {
                        found_close = Some(scan + close_run);
                        break;
                    }
                    scan += close_run;
                    continue;
                }
                scan += 1;
            }
            if let Some(end_pos) = found_close {
                out.push(' ');
                i = end_pos;
                continue;
            }
            out.push_str(&line[i..i + tick_run]);
            i += tick_run;
            continue;
        }
        let step = if bytes[i] < 0x80 {
            1
        } else {
            line[i..].chars().next().map(char::len_utf8).unwrap_or(1)
        };
        out.push_str(&line[i..i + step]);
        i += step;
    }
    out
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let pb = prefix.as_bytes();
    if s.as_bytes()
        .get(..pb.len())
        .map_or(false, |head| head.eq_ignore_ascii_case(pb))
    {
        Some(&s[pb.len()..])
    } else {
        None
    }
}

pub(crate) fn find_last_verdict(text: &str) -> Option<bool> {
    let mut fence: Option<(char, usize)> = None;
    let mut last: Option<bool> = None;

    for raw_line in text.lines() {
        let trimmed_start = raw_line.trim_start();
        if let Some((open_ch, open_len)) = fence {
            let run = trimmed_start.chars().take_while(|&c| c == open_ch).count();
            if run >= open_len && trimmed_start[run * open_ch.len_utf8()..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(ch) = trimmed_start.chars().next() {
            if ch == '`' || ch == '~' {
                let run = trimmed_start.chars().take_while(|&c| c == ch).count();
                let rest = &trimmed_start[run * ch.len_utf8()..];
                if run >= 3 && (ch == '~' || !rest.contains('`')) {
                    fence = Some((ch, run));
                    continue;
                }
            }
        }
        // Ignore Markdown blockquotes (`> ...`).
        if trimmed_start.starts_with('>') {
            continue;
        }

        let no_code = strip_inline_backticks(trimmed_start);
        let mut s = no_code.trim_start();
        // Strip optional list marker (`- `, `* `, `+ `) or heading `#` prefix.
        if let Some(first) = s.chars().next() {
            if matches!(first, '-' | '*' | '+') {
                let after = &s[first.len_utf8()..];
                if after.starts_with([' ', '\t']) {
                    s = after.trim_start();
                }
            } else if first == '#' {
                let after = s.trim_start_matches('#');
                if after.starts_with([' ', '\t']) {
                    s = after.trim_start();
                }
            }
        }
        // Strip optional leading bold/italic markers (`*`, `_`).
        s = s.trim_start_matches(['*', '_']).trim_start();
        // Reject lines starting with quotes (`"VERDICT: PASS"` / `'VERDICT: PASS'`).
        if s.starts_with('"') || s.starts_with('\'') {
            continue;
        }
        // Strip optional leading `@mention` tokens and `[done]`.
        while s.starts_with('@') {
            match s.split_once(char::is_whitespace) {
                Some((_, rest)) => s = rest.trim_start(),
                None => {
                    s = "";
                    break;
                }
            }
        }
        if let Some(after_done) = strip_ascii_prefix_ignore_case(s, "[done]") {
            s = after_done.trim_start();
        }
        s = s.trim_start_matches(['*', '_']).trim_start();
        if s.starts_with('"') || s.starts_with('\'') {
            continue;
        }

        let Some(after_colon) = strip_ascii_prefix_ignore_case(s, "verdict:") else {
            continue;
        };
        let after_ws = after_colon.trim_start_matches([' ', '\t']);
        if after_ws.len() == after_colon.len() && !after_ws.is_empty() {
            // Require horizontal whitespace after `VERDICT:` (e.g. `VERDICT: PASS`).
            continue;
        }
        let cleaned = after_ws.trim_start_matches(['*', '_']);
        if let Some(after_pass) = strip_ascii_prefix_ignore_case(cleaned, "pass") {
            let rest = after_pass.trim_start_matches(['*', '_']);
            let next_is_word = rest
                .as_bytes()
                .first()
                .map(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .unwrap_or(false);
            if !next_is_word {
                last = Some(true);
            }
        } else if let Some(after_fail) = strip_ascii_prefix_ignore_case(cleaned, "fail") {
            let rest = after_fail.trim_start_matches(['*', '_']);
            let next_is_word = rest
                .as_bytes()
                .first()
                .map(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .unwrap_or(false);
            if !next_is_word {
                last = Some(false);
            }
        }
    }
    last
}

fn is_unresolved_unlanded(w: &SwarmWorker) -> bool {
    !is_helper_worker_name(&w.name)
        && is_isolated_workspace(&w.workspace)
        && (w.status == "done" || w.was_done)
        && !w.landed
}

fn is_unresolved_worker(w: &SwarmWorker) -> bool {
    !is_helper_worker_name(&w.name) && (w.status == "active" || is_unresolved_unlanded(w))
}

fn evict_workers_if_needed(workers: &mut Vec<SwarmWorker>) {
    while workers.len() > MAX_WORKERS {
        let victim = workers
            .iter()
            .enumerate()
            .filter(|(_, w)| !is_unresolved_worker(w))
            .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
            .map(|(i, _)| i)
            .or_else(|| {
                workers
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w.status == "active" && !is_unresolved_unlanded(w))
                    .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
                    .map(|(i, _)| i)
            })
            .or_else(|| {
                workers
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
                    .map(|(i, _)| i)
            });
        if let Some(idx) = victim {
            workers.remove(idx);
        } else {
            break;
        }
    }
}

fn evict_delegates_if_needed(delegates: &mut Vec<DelegatedChild>) {
    while delegates.len() > MAX_DELEGATES {
        let victim = delegates
            .iter()
            .enumerate()
            .filter(|(_, d)| d.status != "running")
            .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
            .map(|(i, _)| i)
            .or_else(|| {
                delegates
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
                    .map(|(i, _)| i)
            });
        if let Some(idx) = victim {
            delegates.remove(idx);
        } else {
            break;
        }
    }
}

fn recompute_overlap_warnings(tracking: &mut SwarmTracking) {
    let mut writers: Vec<(String, &[String])> = Vec::new();
    for w in &tracking.workers {
        if !is_helper_worker_name(&w.name)
            && is_isolated_workspace(&w.workspace)
            && w.status == "active"
            && !w.is_verifier
            && !w.owned_paths.is_empty()
        {
            writers.push((w.name.clone(), w.owned_paths.as_slice()));
        }
    }
    for d in &tracking.delegates {
        if d.status == "running"
            && d.isolation == "worktree"
            && !d.role.eq_ignore_ascii_case("review")
            && !d.owned_paths.is_empty()
        {
            let label = format!("delegate:{}", truncate_chars(&d.task_id, 24));
            writers.push((label, d.owned_paths.as_slice()));
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    'outer: for i in 0..writers.len() {
        for j in (i + 1)..writers.len() {
            let (ref label_a, paths_a) = writers[i];
            let (ref label_b, paths_b) = writers[j];
            let mut matched: Option<&str> = None;
            'paths: for pa in paths_a {
                for pb in paths_b {
                    if paths_overlap(pa, pb) {
                        matched = Some(if pb.len() >= pa.len() {
                            pb.as_str()
                        } else {
                            pa.as_str()
                        });
                        break 'paths;
                    }
                }
            }
            if let Some(shared_path) = matched {
                let msg = format!("{} <-> {} ({})", label_a, label_b, shared_path);
                warnings.push(truncate_chars(&msg, MAX_WARNING_CHARS));
                if warnings.len() >= MAX_OVERLAP_WARNINGS {
                    break 'outer;
                }
            }
        }
    }
    tracking.overlap_warnings = warnings;
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn target_dir_in_workspaces(
    target_dir: &str,
    workspace_paths: &[String],
    cwd: Option<&str>,
) -> bool {
    let roots: Vec<PathBuf> = workspace_paths
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .chain(cwd.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from))
        .collect();
    if roots.is_empty() {
        return true;
    }

    let raw_path = Path::new(target_dir.trim());
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        let base = cwd
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                workspace_paths
                    .iter()
                    .map(|s| s.trim())
                    .find(|s| !s.is_empty())
            });
        match base {
            Some(b) => Path::new(b).join(raw_path),
            None => raw_path.to_path_buf(),
        }
    };
    let effective = if resolved.file_name().and_then(|n| n.to_str()) == Some(".git") {
        resolved.parent().unwrap_or(&resolved).to_path_buf()
    } else {
        resolved
    };

    if let Ok(canon_target) = fs::canonicalize(&effective) {
        let canon_roots: Vec<PathBuf> = roots
            .iter()
            .filter_map(|r| fs::canonicalize(r).ok())
            .collect();
        if !canon_roots.is_empty() {
            return canon_roots.iter().any(|r| canon_target.starts_with(r));
        }
    }

    let norm_target = normalize_lexical_path(&effective);
    roots
        .iter()
        .map(|r| normalize_lexical_path(r))
        .any(|r| norm_target.starts_with(&r))
}

fn strip_git_rev_suffix(mut s: &str) -> &str {
    s = s.trim().trim_start_matches('^');
    loop {
        if let Some(stripped) = s.strip_suffix('^') {
            s = stripped;
            continue;
        }
        if let Some(stripped) = s.strip_suffix('~') {
            s = stripped;
            continue;
        }
        if let Some(pos) = s.rfind(['^', '~']) {
            if s[pos + 1..].bytes().all(|b| b.is_ascii_digit()) {
                s = &s[..pos];
                continue;
            }
        }
        break;
    }
    s
}

fn strip_git_ref_prefix(lower: &str) -> &str {
    if let Some(rest) = lower.strip_prefix("refs/heads/") {
        return rest;
    }
    if let Some(rest) = lower.strip_prefix("refs/remotes/") {
        if let Some((_, branch)) = rest.split_once('/') {
            return branch;
        }
        return rest;
    }
    lower
}

fn matches_single_land_candidate(w: &SwarmWorker, cand: &str, strict_cross_dir: bool) -> bool {
    if cand.is_empty() {
        return false;
    }
    let name_lower = w.name.trim().to_ascii_lowercase();
    if !name_lower.is_empty() {
        let swarm_dash = format!("swarm-{}", name_lower);
        let swarm_dash_prefix = format!("swarm-{}-", name_lower);
        let swarm_slash = format!("swarm/{}", name_lower);

        let is_explicit_swarm_branch = |s: &str| {
            s == swarm_dash || s.starts_with(&swarm_dash_prefix) || s == swarm_slash
        };
        if is_explicit_swarm_branch(cand) {
            return true;
        }
        if !cand.starts_with("swarm/") {
            if let Some((_, tail)) = cand.split_once('/') {
                if is_explicit_swarm_branch(tail) {
                    return true;
                }
            }
        }
        if !strict_cross_dir
            && (cand == name_lower || cand.ends_with(&format!("/{}", name_lower)))
        {
            return true;
        }
    }
    if cand.len() >= 7 {
        for c in &w.commit_refs {
            let cl = c.to_ascii_lowercase();
            if cl.len() >= 7 && (cl.starts_with(cand) || cand.starts_with(&cl)) {
                return true;
            }
        }
    }
    false
}

fn worker_matches_land_ref_inner(w: &SwarmWorker, raw_ref: &str, strict_cross_dir: bool) -> bool {
    let trimmed = raw_ref.trim().trim_start_matches('+');
    if trimmed.is_empty() {
        return false;
    }
    for side in trimmed.split(':') {
        let side = side.trim().trim_start_matches('+');
        if side.is_empty() {
            continue;
        }
        for part in side.split("...").flat_map(|s| s.split("..")) {
            let cleaned = strip_git_rev_suffix(part);
            if cleaned.is_empty() {
                continue;
            }
            let lower = cleaned.to_ascii_lowercase();
            let normalized = strip_git_ref_prefix(&lower);
            if matches_single_land_candidate(w, normalized, strict_cross_dir) {
                return true;
            }
        }
    }
    false
}

#[allow(dead_code)]
fn worker_matches_land_ref(w: &SwarmWorker, raw_ref: &str) -> bool {
    worker_matches_land_ref_inner(w, raw_ref, false)
}

/// Apply a normalized `SwarmToolEvent` to `SwarmTracking` without workspace context.
pub fn apply_swarm_event(tracking: &mut SwarmTracking, event: SwarmToolEvent) {
    apply_swarm_event_with_workspaces(tracking, event, &[], None);
}

/// Apply a normalized `SwarmToolEvent` to `SwarmTracking` with workspace boundary
/// checks for `GitLanded { target_dir, .. }`.
pub fn apply_swarm_event_with_workspaces(
    tracking: &mut SwarmTracking,
    event: SwarmToolEvent,
    workspace_paths: &[String],
    cwd: Option<&str>,
) {
    let now = now_secs();
    match event {
        SwarmToolEvent::TitleSet { title } => {
            tracking.title = truncate_chars(title.trim(), MAX_TITLE_CHARS);
            tracking.updated_at = now;
        }
        SwarmToolEvent::WorkersAdded { workers } => {
            let mut saw_new_isolated_writer = false;
            for mut w in workers {
                if w.name.trim().is_empty() {
                    continue;
                }
                if w.updated_at == 0.0 {
                    w.updated_at = now;
                }
                if !is_helper_worker_name(&w.name)
                    && is_isolated_workspace(&w.workspace)
                    && !w.is_verifier
                {
                    saw_new_isolated_writer = true;
                }
                if let Some(existing) = tracking.workers.iter_mut().find(|e| e.name == w.name) {
                    *existing = w;
                } else {
                    tracking.workers.push(w);
                }
            }
            if saw_new_isolated_writer {
                tracking.verifier_passed = false;
                tracking.verifier_failed = false;
                tracking.generation = tracking.generation.saturating_add(1);
            }
            evict_workers_if_needed(&mut tracking.workers);
            recompute_overlap_warnings(tracking);
            tracking.updated_at = now;
        }
        SwarmToolEvent::WorkerKilled { name } => {
            if let Some(w) = tracking.workers.iter_mut().find(|w| w.name == name.trim()) {
                w.status = "killed".to_string();
                w.updated_at = now;
            }
            recompute_overlap_warnings(tracking);
            tracking.updated_at = now;
        }
        SwarmToolEvent::BoardObserved { messages } => {
            let mut max_seq = tracking.last_board_seq;
            for (seq, agent, text) in messages {
                if let Some(s) = seq {
                    if s <= tracking.last_board_seq {
                        continue;
                    }
                    max_seq = max_seq.max(s);
                }
                let agent_trimmed = agent.trim();
                if is_helper_worker_name(agent_trimmed)
                    || agent_trimmed.eq_ignore_ascii_case("coordinator")
                {
                    continue;
                }
                let authorized_verifier =
                    match tracking.workers.iter().find(|w| w.name == agent_trimmed) {
                        Some(w) => w.is_verifier && !is_helper_worker_name(&w.name),
                        None => is_verifier_name(agent_trimmed),
                    };
                if text.to_ascii_lowercase().contains("[done]") {
                    let extracted_refs = extract_commit_and_branch_refs(&text);
                    if let Some(w) = tracking.workers.iter_mut().find(|w| w.name == agent_trimmed) {
                        w.was_done = true;
                        if w.status != "killed" {
                            w.status = "done".to_string();
                        }
                        for r in extracted_refs {
                            if w.commit_refs.len() >= MAX_COMMIT_REFS {
                                break;
                            }
                            if !w.commit_refs.iter().any(|existing| existing == &r) {
                                w.commit_refs.push(r);
                            }
                        }
                        w.updated_at = now;
                    }
                }
                if authorized_verifier {
                    if let Some(passed) = find_last_verdict(&text) {
                        tracking.verifier_passed = passed;
                        tracking.verifier_failed = !passed;
                    }
                }
            }
            tracking.last_board_seq = max_seq;
            recompute_overlap_warnings(tracking);
            tracking.updated_at = now;
        }
        SwarmToolEvent::GitLanded {
            target_dir,
            refs,
            is_continue,
        } => {
            let dir_allowed = target_dir
                .as_deref()
                .map(|dir| target_dir_in_workspaces(dir, workspace_paths, cwd))
                .unwrap_or(true);
            let unlanded_indices: Vec<usize> = tracking
                .workers
                .iter()
                .enumerate()
                .filter(|(_, w)| {
                    !is_helper_worker_name(&w.name)
                        && is_isolated_workspace(&w.workspace)
                        && (w.status == "done" || (w.status == "killed" && w.was_done))
                        && !w.landed
                })
                .map(|(i, _)| i)
                .collect();

            let mut matched_any = false;
            for &idx in &unlanded_indices {
                let w = &mut tracking.workers[idx];
                if refs
                    .iter()
                    .any(|r| worker_matches_land_ref_inner(w, r, !dir_allowed))
                {
                    w.landed = true;
                    w.updated_at = now;
                    matched_any = true;
                }
            }
            if !matched_any && unlanded_indices.len() == 1 && dir_allowed {
                let w = &mut tracking.workers[unlanded_indices[0]];
                if w.commit_refs.is_empty() && (!refs.is_empty() || is_continue) {
                    w.landed = true;
                    w.updated_at = now;
                }
            }
            tracking.updated_at = now;
        }
        SwarmToolEvent::DelegateStarted { mut child } => {
            if child.task_id.trim().is_empty() {
                return;
            }
            if child.updated_at == 0.0 {
                child.updated_at = now;
            }
            if let Some(existing) = tracking
                .delegates
                .iter_mut()
                .find(|d| d.task_id == child.task_id)
            {
                *existing = child;
            } else {
                tracking.delegates.push(child);
            }
            evict_delegates_if_needed(&mut tracking.delegates);
            recompute_overlap_warnings(tracking);
            tracking.updated_at = now;
        }
        SwarmToolEvent::DelegateUpdated { task_id, status } => {
            let trimmed_id = task_id.trim();
            if trimmed_id.is_empty() {
                return;
            }
            if let Some(d) = tracking
                .delegates
                .iter_mut()
                .find(|d| d.task_id == trimmed_id)
            {
                d.status = status;
                d.updated_at = now;
            }
            recompute_overlap_warnings(tracking);
            tracking.updated_at = now;
        }
    }
}

/// Evaluate swarm landing and verifier completion gates.
pub fn evaluate_swarm_gate(
    tracking: &SwarmTracking,
    require_swarm_verifier: bool,
    allow_async_wait: bool,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let unlanded = tracking.unlanded_done_workers();
    if !unlanded.is_empty() {
        let items = unlanded
            .iter()
            .map(|w| format!("{} ({})", truncate_chars(&w.name, MAX_NAME_CHARS), w.workspace))
            .collect::<Vec<_>>()
            .join(", ");
        reasons.push(format!(
            "unlanded isolated swarm worker(s): [{}] — cherry-pick/merge commits before killing/stopping",
            items
        ));
    }
    if tracking.verifier_failed {
        reasons.push(
            "swarm verifier reported VERDICT: FAIL — fix findings and re-verify before stopping"
                .to_string(),
        );
    }
    if require_swarm_verifier {
        let has_isolated_worker = tracking
            .workers
            .iter()
            .any(|w| !is_helper_worker_name(&w.name) && is_isolated_workspace(&w.workspace));
        if has_isolated_worker
            && !tracking.verifier_passed
            && !(allow_async_wait && tracking.has_in_flight_async())
        {
            reasons.push(
                "require_swarm_verifier: isolated swarm work requires @verifier VERDICT: PASS before stopping"
                    .to_string(),
            );
        }
    }
    reasons
}

/// Track repeated identical stop blockers and emit an escalation hint starting at repeat 2.
pub fn record_stop_blocker_progress(
    tracking: &mut SwarmTracking,
    reasons: &[String],
) -> Option<String> {
    if reasons.is_empty() {
        clear_stop_blocker_progress(tracking);
        return None;
    }
    let mut sorted: Vec<&str> = reasons.iter().map(|s| s.trim()).collect();
    sorted.sort_unstable();
    let joined = sorted.join("\n");
    let fp = fingerprint_turn_input(&joined);
    if tracking.last_blocker_fingerprint == fp {
        tracking.blocker_repeat_count = tracking.blocker_repeat_count.saturating_add(1);
    } else {
        tracking.last_blocker_fingerprint = fp;
        tracking.blocker_repeat_count = 1;
    }
    tracking.updated_at = now_secs();
    if tracking.blocker_repeat_count >= 2 {
        Some(format!(
            "[escalation: same blocker repeated {}x — inspect root cause directly, switch stuck worker model, or run 'agentwf pause' if externally blocked]",
            tracking.blocker_repeat_count
        ))
    } else {
        None
    }
}

/// Reset stop-blocker repetition tracking.
pub fn clear_stop_blocker_progress(tracking: &mut SwarmTracking) {
    tracking.last_blocker_fingerprint.clear();
    tracking.blocker_repeat_count = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn helper_worker_names_excluded() {
        assert!(is_helper_worker_name("monitor"));
        assert!(is_helper_worker_name("Monitor"));
        assert!(is_helper_worker_name("narrator"));
        assert!(is_helper_worker_name("monitor-1"));
        assert!(is_helper_worker_name("narrator-ui"));
        assert!(!is_helper_worker_name("verifier"));
        assert!(!is_helper_worker_name("monitoring"));
        assert!(!is_helper_worker_name("swarm-core"));
    }

    #[test]
    fn swarm_add_single_n_and_tasks() {
        let single = detect_swarm_tool_call(
            "swarm",
            Some(&json!({
                "action": "add",
                "name": "core",
                "workspace": "share",
                "brief": "ONLY touch: src/swarm.rs, plugin/rules/AGENTS.md.\nDo NOT touch: src/hooks.rs, Cargo.toml."
            })),
            None,
            false,
        );
        match single {
            Some(SwarmToolEvent::WorkersAdded { workers }) => {
                assert_eq!(workers.len(), 1);
                assert_eq!(workers[0].name, "core");
                assert_eq!(workers[0].workspace, "share");
                assert_eq!(workers[0].status, "active");
                assert!(!workers[0].landed);
                assert!(!workers[0].is_verifier);
                assert_eq!(
                    workers[0].owned_paths,
                    vec!["src/swarm.rs", "plugin/rules/AGENTS.md"]
                );
            }
            other => panic!("unexpected event: {:?}", other),
        }

        let fan_n = detect_swarm_tool_call(
            "swarm",
            Some(&json!({
                "action": "add",
                "name": "audit",
                "n": 3,
                "brief": "Read-only audit of src/hooks.rs"
            })),
            None,
            false,
        );
        match fan_n {
            Some(SwarmToolEvent::WorkersAdded { workers }) => {
                let names: Vec<&str> = workers.iter().map(|w| w.name.as_str()).collect();
                assert_eq!(names, vec!["audit-1", "audit-2", "audit-3"]);
                assert!(workers.iter().all(|w| w.workspace == "inherit"));
                assert!(workers.iter().all(|w| w.is_verifier));
            }
            other => panic!("unexpected event: {:?}", other),
        }

        let fan_tasks = detect_swarm_tool_call(
            "swarm",
            Some(&json!({
                "action": "add",
                "name": "fix",
                "workspace": "branch",
                "brief": "Fix assigned file only.",
                "tasks": ["Fix src/a.rs", "Fix src/b.rs"]
            })),
            None,
            false,
        );
        match fan_tasks {
            Some(SwarmToolEvent::WorkersAdded { workers }) => {
                assert_eq!(workers.len(), 2);
                assert_eq!(workers[0].name, "fix-1");
                assert_eq!(workers[0].owned_paths, vec!["src/a.rs"]);
                assert_eq!(workers[1].name, "fix-2");
                assert_eq!(workers[1].owned_paths, vec!["src/b.rs"]);
                assert_eq!(workers[0].workspace, "branch");
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[test]
    fn error_calls_and_helper_workers_do_not_block() {
        assert_eq!(
            detect_swarm_tool_call(
                "swarm",
                Some(&json!({"action": "title", "title": "ignored"})),
                None,
                true,
            ),
            None
        );

        let mut tracking = SwarmTracking::default();
        let monitor = detect_swarm_tool_call(
            "swarm",
            Some(&json!({
                "action": "add",
                "name": "monitor",
                "workspace": "share",
                "brief": "Stall monitor"
            })),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, monitor);
        assert!(!tracking.has_in_flight_async());
        assert!(tracking.unlanded_done_workers().is_empty());

        // Helper [done] and VERDICT are ignored.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(None, "monitor".into(), "[done] VERDICT: FAIL".into())],
            },
        );
        assert_eq!(tracking.workers[0].status, "active");
        assert!(!tracking.verifier_failed);
        assert!(!tracking.verifier_passed);
    }

    #[test]
    fn read_board_direct_and_string_wrapped_output_and_landing_lifecycle() {
        let mut tracking = SwarmTracking::default();
        let add_title = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "title", "title": "플랫폼 개편"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, add_title);
        assert_eq!(tracking.title, "플랫폼 개편");

        let add_workers = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "add", "name": "core", "workspace": "share", "brief": "Own src/swarm.rs"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, add_workers);
        let add_worker2 = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "add", "name": "docs", "workspace": "branch", "brief": "Own plugin/rules/AGENTS.md"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, add_worker2);

        // String-wrapped `output` JSON response from read_board.
        let wrapped_resp = json!({
            "output": serde_json::to_string(&json!({
                "messages": [
                    {"seq": 1, "agent": "core", "text": "@coordinator [done] `aaaa111` implemented ledger"},
                    {"seq": 2, "agent": "coordinator", "text": "Wait for @verifier to post VERDICT: PASS"}
                ]
            })).unwrap()
        });
        let board_ev =
            detect_swarm_tool_call("read_board", None, Some(&wrapped_resp), false)
                .unwrap();
        apply_swarm_event(&mut tracking, board_ev);

        assert_eq!(tracking.last_board_seq, 2);
        assert_eq!(tracking.unlanded_done_workers().len(), 1);
        assert_eq!(tracking.unlanded_done_workers()[0].name, "core");
        assert_eq!(tracking.workers[0].commit_refs, vec!["aaaa111"]);
        assert!(tracking.workers[0].was_done);
        assert!(!tracking.verifier_passed, "coordinator template must not self-approve");
        assert_eq!(
            tracking.format_summary_part().as_deref(),
            Some("swarm=1 active, 1 unlanded")
        );

        let gate_unlanded = evaluate_swarm_gate(&tracking, false, false);
        assert_eq!(gate_unlanded.len(), 1);
        assert!(gate_unlanded[0].contains("core (share)"));

        // Direct JSON read_board with VERDICT: FAIL from authorized verifier.
        let direct_resp = json!({
            "messages": [
                {"seq": 3, "agent": "verifier", "text": "@core VERDICT: FAIL missing edge case"}
            ]
        });
        let board_ev2 =
            detect_swarm_tool_call("read_board", Some(&json!({"since": 2})), Some(&direct_resp), false)
                .unwrap();
        apply_swarm_event(&mut tracking, board_ev2);
        assert!(tracking.verifier_failed);
        assert!(!tracking.verifier_passed);

        // Git landing with matching commit SHA marks core landed (not active docs).
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["aaaa111".into()],
                is_continue: false,
            },
        );
        assert!(tracking.workers.iter().find(|w| w.name == "core").unwrap().landed);
        assert!(!tracking.workers.iter().find(|w| w.name == "docs").unwrap().landed);

        // Killing active (never-done) docs marks it killed without setting landed.
        let kill_ev = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "kill", "name": "docs"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, kill_ev);
        let docs = tracking.workers.iter().find(|w| w.name == "docs").unwrap();
        assert_eq!(docs.status, "killed");
        assert!(!docs.landed);
        assert!(tracking.unlanded_done_workers().is_empty());

        // Fresh PASS clears FAIL.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(Some(10), "verifier".into(), "@coordinator [done] VERDICT: PASS".into())],
            },
        );
        assert!(tracking.verifier_passed);
        assert!(!tracking.verifier_failed);
        assert_eq!(tracking.last_board_seq, 10);
        assert!(evaluate_swarm_gate(&tracking, true, false).is_empty());

        // Adding a new isolated writer increments generation & resets stale verifier flags.
        let prev_gen = tracking.generation;
        let new_writer = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "add", "name": "polish", "workspace": "share", "brief": "Own src/polish.rs"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, new_writer);
        assert_eq!(tracking.generation, prev_gen + 1);
        assert!(!tracking.verifier_passed);
        assert!(!tracking.verifier_failed);

        // Re-reading old seq 10 VERDICT: PASS must NOT restore verifier_passed.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(Some(10), "verifier".into(), "@coordinator [done] VERDICT: PASS".into())],
            },
        );
        assert!(!tracking.verifier_passed);
    }

    #[test]
    fn post_message_emits_coordinator_board_event() {
        let ev = detect_swarm_tool_call(
            "post_message",
            Some(&json!({"text": "[done] finished"})),
            None,
            false,
        );
        assert_eq!(
            ev,
            Some(SwarmToolEvent::BoardObserved {
                messages: vec![(None, "coordinator".into(), "[done] finished".into())]
            })
        );
    }

    #[test]
    fn delegate_lifecycle_with_mcp_prefix_tool_call_and_envelopes() {
        let start_ev = detect_swarm_tool_call(
            "mcp__t3_code__tool_call",
            Some(&json!({
                "name": "delegate_task",
                "arguments": serde_json::to_string(&json!({
                    "title": "Add auth",
                    "role": "implement",
                    "isolation": "worktree",
                    "mode": "async",
                    "task": "Edit src/auth/login.rs and tests/auth.rs",
                    "target": { "providerInstanceId": "codex" }
                })).unwrap()
            })),
            Some(&json!({
                "structuredContent": { "taskId": "task-123" }
            })),
            false,
        )
        .unwrap();

        let mut tracking = SwarmTracking::default();
        apply_swarm_event(&mut tracking, start_ev);
        assert!(tracking.has_in_flight_async());
        assert_eq!(tracking.delegates.len(), 1);
        assert_eq!(tracking.delegates[0].task_id, "task-123");
        assert_eq!(tracking.delegates[0].isolation, "worktree");
        assert_eq!(tracking.delegates[0].provider, "codex");
        assert_eq!(tracking.delegates[0].status, "running");
        assert_eq!(
            tracking.delegates[0].owned_paths,
            vec!["src/auth/login.rs", "tests/auth.rs"]
        );

        // Nested tool_call rejected.
        assert_eq!(
            detect_swarm_tool_call(
                "tool_call",
                Some(&json!({"name": "tool_call", "arguments": {}})),
                None,
                false,
            ),
            None
        );

        // MCP content[].text response for task_status -> completed.
        let status_ev = detect_swarm_tool_call(
            "mcp_t3-code_task_status",
            Some(&json!({"taskId": "task-123"})),
            Some(&json!({
                "content": [{
                    "type": "text",
                    "text": "{\"taskId\":\"task-123\",\"workState\":\"result_available\"}"
                }]
            })),
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, status_ev);
        assert_eq!(tracking.delegates[0].status, "completed");
        assert!(!tracking.has_in_flight_async());

        // Synchronous wait mode completes immediately when result_available.
        let sync_ev = detect_swarm_tool_call(
            "delegate_task",
            Some(&json!({
                "title": "Sync review",
                "role": "review",
                "mode": "wait",
                "provider": "antigravity"
            })),
            Some(&json!({"taskId": "task-456", "workState": "result_available"})),
            false,
        )
        .unwrap();
        match sync_ev {
            SwarmToolEvent::DelegateStarted { child } => {
                assert_eq!(child.status, "completed");
                assert_eq!(child.isolation, "shared");
                assert_eq!(child.provider, "antigravity");
            }
            other => panic!("unexpected event: {:?}", other),
        }

        // task_cancel marks delegate cancelled.
        let add2 = detect_swarm_tool_call(
            "delegate_task",
            Some(&json!({"title": "Slow job", "isolation": "worktree"})),
            Some(&json!({"taskId": "task-789"})),
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, add2);
        let cancel_ev = detect_swarm_tool_call(
            "mcp__t3_code__task_cancel",
            Some(&json!({"taskId": "task-789"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, cancel_ev);
        assert_eq!(
            tracking
                .delegates
                .iter()
                .find(|d| d.task_id == "task-789")
                .unwrap()
                .status,
            "cancelled"
        );
    }

    #[test]
    fn shell_git_landing_strict_parsing() {
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "git cherry-pick abc1234 && echo ok"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["abc1234".into()],
                is_continue: false,
            })
        );
        assert_eq!(
            detect_swarm_tool_call(
                "bash",
                Some(&json!({"command": "git -C /repo merge --no-ff -m \"merge swarm\" feat/swarm"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: Some("/repo".into()),
                refs: vec!["feat/swarm".into()],
                is_continue: false,
            })
        );
        // Reject --abort, --quit, --skip, --help, empty refs, and masked failures.
        for rejected in [
            "git cherry-pick --abort",
            "git cherry-pick --skip",
            "git merge --quit",
            "git merge --help",
            "git cherry-pick",
            "git cherry-pick abc1234 || true",
            "git cherry-pick abc1234; echo done",
            "git merge-base main HEAD",
        ] {
            assert_eq!(
                detect_swarm_tool_call(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                ),
                None,
                "expected None for: {}",
                rejected
            );
        }
    }

    #[test]
    fn ownership_overlap_detection_skips_verifiers_reviewers_and_helpers() {
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![
                    SwarmWorker {
                        name: "a".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        owned_paths: extract_owned_paths("Own src/core/ and https://example.com/src/core/x.rs"),
                        ..Default::default()
                    },
                    SwarmWorker {
                        name: "b".into(),
                        workspace: "branch".into(),
                        status: "active".into(),
                        owned_paths: extract_owned_paths("Own src/core/engine.rs and /abs/path/ignored.rs"),
                        ..Default::default()
                    },
                    SwarmWorker {
                        name: "verifier".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        is_verifier: true,
                        owned_paths: vec!["src/core/engine.rs".into()],
                        ..Default::default()
                    },
                    SwarmWorker {
                        name: "monitor".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        owned_paths: vec!["src/core/engine.rs".into()],
                        ..Default::default()
                    },
                ],
            },
        );
        assert_eq!(tracking.overlap_warnings.len(), 1);
        assert!(tracking.overlap_warnings[0].contains("a <-> b"));
        assert!(tracking.overlap_warnings[0].contains("src/core/engine.rs"));
        assert!(tracking
            .format_summary_part()
            .unwrap()
            .contains("overlaps=1"));

        // Worktree non-review delegate overlaps with active writer; review delegate does not.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::DelegateStarted {
                child: DelegatedChild {
                    task_id: "rev-1".into(),
                    role: "review".into(),
                    isolation: "worktree".into(),
                    status: "running".into(),
                    owned_paths: vec!["src/core/engine.rs".into()],
                    ..Default::default()
                },
            },
        );
        assert_eq!(tracking.overlap_warnings.len(), 1);

        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::DelegateStarted {
                child: DelegatedChild {
                    task_id: "impl-1".into(),
                    role: "implement".into(),
                    isolation: "worktree".into(),
                    status: "running".into(),
                    owned_paths: vec!["src/core/engine.rs".into()],
                    ..Default::default()
                },
            },
        );
        assert!(tracking.overlap_warnings.len() >= 2);
    }

    #[test]
    fn require_swarm_verifier_gate_behavior() {
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![SwarmWorker {
                    name: "core".into(),
                    workspace: "share".into(),
                    status: "active".into(),
                    ..Default::default()
                }],
            },
        );
        // Turn 1 async wait (allow_async_wait=true) permits parking while worker is active.
        assert!(evaluate_swarm_gate(&tracking, true, true).is_empty());
        // Final Stop (allow_async_wait=false) blocks until @verifier posts VERDICT: PASS.
        let final_blocked = evaluate_swarm_gate(&tracking, true, false);
        assert_eq!(final_blocked.len(), 1);
        assert!(final_blocked[0].contains("require_swarm_verifier"));

        // Worker finishes & lands, no verdict yet.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(None, "core".into(), "[done] ready".into())],
            },
        );
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["core".into()],
                is_continue: false,
            },
        );
        assert!(evaluate_swarm_gate(&tracking, false, false).is_empty());
        let gated = evaluate_swarm_gate(&tracking, true, false);
        assert_eq!(gated.len(), 1);
        assert!(gated[0].contains("require_swarm_verifier"));

        // Verifier passes -> unblocked.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(None, "verifier".into(), "VERDICT: PASS".into())],
            },
        );
        assert!(evaluate_swarm_gate(&tracking, true, false).is_empty());
    }

    #[test]
    fn per_worker_landing_kill_does_not_bypass_and_target_repo_checked() {
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![
                    SwarmWorker {
                        name: "a".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        ..Default::default()
                    },
                    SwarmWorker {
                        name: "b".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        ..Default::default()
                    },
                ],
            },
        );
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![
                    (Some(1), "a".into(), "@coordinator [done] aaaa111".into()),
                    (Some(2), "b".into(), "@coordinator [done] bbbb222".into()),
                ],
            },
        );

        let ws = vec!["/repo/main".to_string()];
        // Unmatched refs or short-name suffixes inside another repo must NOT land workspace workers.
        apply_swarm_event_with_workspaces(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: Some("/other/repo".into()),
                refs: vec!["feat/a".into(), "cccc333".into()],
                is_continue: false,
            },
            &ws,
            Some("/repo/main"),
        );
        assert_eq!(tracking.unlanded_done_workers().len(), 2);

        // Cherry-picking aaaa111 (even in a sibling PR worktree) lands ONLY worker a.
        apply_swarm_event_with_workspaces(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: Some("/tmp/sibling-pr-wt".into()),
                refs: vec!["aaaa111".into()],
                is_continue: false,
            },
            &ws,
            Some("/repo/main"),
        );
        let unlanded: Vec<&str> = tracking
            .unlanded_done_workers()
            .iter()
            .map(|w| w.name.as_str())
            .collect();
        assert_eq!(unlanded, vec!["b"]);

        // Killing b without landing MUST keep b unlanded (was_done == true).
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkerKilled { name: "b".into() },
        );
        assert_eq!(
            tracking.unlanded_done_workers().iter().map(|w| w.name.as_str()).collect::<Vec<_>>(),
            vec!["b"]
        );

        // Cherry-picking bbbb222 lands b.
        apply_swarm_event_with_workspaces(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: Some("/repo/main".into()),
                refs: vec!["bbbb222".into()],
                is_continue: false,
            },
            &ws,
            Some("/repo/main"),
        );
        assert!(tracking.unlanded_done_workers().is_empty());
    }

    #[test]
    fn strict_verifier_identity_and_verdict_syntax() {
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![
                    SwarmWorker {
                        name: "api".into(),
                        workspace: "share".into(),
                        status: "active".into(),
                        is_verifier: false,
                        ..Default::default()
                    },
                    SwarmWorker {
                        name: "verifier".into(),
                        workspace: "inherit".into(),
                        status: "active".into(),
                        is_verifier: true,
                        ..Default::default()
                    },
                ],
            },
        );

        // Non-verifier worker cannot flip verdict.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(Some(1), "api".into(), "VERDICT: PASS".into())],
            },
        );
        assert!(!tracking.verifier_passed);

        // Quoted instructions, code blocks, inline backticks, blockquotes ignored even from verifier.
        for fake in [
            "Do not post VERDICT: PASS",
            "Post `VERDICT: PASS`",
            "> VERDICT: PASS",
            "\"VERDICT: PASS\"",
            "```\nVERDICT: PASS\n```",
            "If VERDICT: PASS then done",
        ] {
            apply_swarm_event(
                &mut tracking,
                SwarmToolEvent::BoardObserved {
                    messages: vec![(None, "verifier".into(), fake.into())],
                },
            );
            assert!(!tracking.verifier_passed, "should ignore: {}", fake);
        }

        // Korean / multibyte UTF-8 text must never panic during prefix matching.
        for ko in [
            "VERDICT: 한글",
            "@coordinator ab한글입니다",
            "@coordinator 가나다라",
        ] {
            apply_swarm_event(
                &mut tracking,
                SwarmToolEvent::BoardObserved {
                    messages: vec![(None, "verifier".into(), ko.into())],
                },
            );
            assert!(!tracking.verifier_passed, "should ignore: {}", ko);
        }
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(Some(50), "verifier".into(), "VERDICT: PASS\nVERDICT: 한글".into())],
            },
        );
        assert!(tracking.verifier_passed);
        assert_eq!(tracking.last_board_seq, 50);

        // Real standalone verdicts accepted.
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(None, "verifier".into(), "@coordinator [done] VERDICT: PASS — ok".into())],
            },
        );
        assert!(tracking.verifier_passed);
        assert!(!tracking.verifier_failed);

        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::BoardObserved {
                messages: vec![(None, "verifier".into(), "**VERDICT: FAIL**".into())],
            },
        );
        assert!(tracking.verifier_failed);
        assert!(!tracking.verifier_passed);
    }

    #[test]
    fn eviction_preserves_unlanded_done_workers() {
        let mut tracking = SwarmTracking::default();
        tracking.workers.push(SwarmWorker {
            name: "critical-unlanded".into(),
            workspace: "share".into(),
            status: "done".into(),
            was_done: true,
            landed: false,
            updated_at: 1.0,
            ..Default::default()
        });
        for i in 0..40 {
            tracking.workers.push(SwarmWorker {
                name: format!("done-{}", i),
                workspace: "inherit".into(),
                status: "done".into(),
                was_done: true,
                landed: true,
                updated_at: (i + 2) as f64,
                ..Default::default()
            });
        }
        evict_workers_if_needed(&mut tracking.workers);
        assert_eq!(tracking.workers.len(), MAX_WORKERS);
        assert!(tracking.workers.iter().any(|w| w.name == "critical-unlanded"));
    }

    #[test]
    fn negative_ownership_section_persists_across_plain_lines() {
        let brief = "Do NOT touch:\nsrc/a.rs\nsrc/b.rs\n\nOnly touch:\nsrc/c.rs";
        assert_eq!(extract_owned_paths(brief), vec!["src/c.rs"]);
    }

    #[test]
    fn progressive_stall_escalation_and_clear() {
        let mut tracking = SwarmTracking::default();
        let r1 = vec!["unlanded worker b".to_string(), "unlanded worker a".to_string()];
        let r1_reordered = vec!["unlanded worker a".to_string(), "unlanded worker b".to_string()];
        assert_eq!(record_stop_blocker_progress(&mut tracking, &r1), None);
        assert_eq!(tracking.blocker_repeat_count, 1);

        let esc2 = record_stop_blocker_progress(&mut tracking, &r1_reordered).unwrap();
        assert!(esc2.contains("repeated 2x"));
        assert!(esc2.contains("agentwf pause"));

        let esc3 = record_stop_blocker_progress(&mut tracking, &r1).unwrap();
        assert!(esc3.contains("repeated 3x"));

        // Different blocker resets repeat count.
        assert_eq!(
            record_stop_blocker_progress(&mut tracking, &["other blocker".to_string()]),
            None
        );
        assert_eq!(tracking.blocker_repeat_count, 1);

        clear_stop_blocker_progress(&mut tracking);
        assert_eq!(tracking.blocker_repeat_count, 0);
        assert!(tracking.last_blocker_fingerprint.is_empty());
    }

    #[test]
    fn utf8_korean_truncation_safety() {
        let long_korean = "한글제목테스트".repeat(40);
        let ev = detect_swarm_tool_call(
            "swarm",
            Some(&json!({"action": "title", "title": long_korean})),
            None,
            false,
        )
        .unwrap();
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(&mut tracking, ev);
        assert!(tracking.title.chars().count() <= MAX_TITLE_CHARS);
        let summary = tracking.format_summary_part().unwrap();
        assert!(summary.starts_with("swarm="));
    }

    #[test]
    fn extract_owned_paths_filters_prose_urls_and_negations() {
        let brief = "\
Ownership: `src/swarm.rs`, `plugin/rules/`, Cargo.toml
Do NOT touch:
- src/hooks.rs
- Cargo.lock

Also update tests/integration.rs; never modify src/state.rs.
Ignore https://github.com/jclee941/agentworkflow and /etc/hosts and share/branch and CI/CD.
";
        let paths = extract_owned_paths(brief);
        assert_eq!(
            paths,
            vec![
                "src/swarm.rs",
                "plugin/rules/",
                "Cargo.toml",
                "tests/integration.rs"
            ]
        );
    }

    #[test]
    fn delegate_task_captures_driver_kind_and_model() {
        let ev = detect_swarm_tool_call(
            "mcp_t3-code_delegate_task",
            Some(&json!({
                "role": "implementation",
                "isolation": "worktree",
                "target": {
                    "driverKind": "opencode",
                    "model": "opencode-go/deepseek-v4-pro"
                },
                "task": "Own src/routing.rs"
            })),
            Some(&json!({"taskId": "ds-impl-1"})),
            false,
        )
        .unwrap();
        match ev {
            SwarmToolEvent::DelegateStarted { child } => {
                assert_eq!(child.task_id, "ds-impl-1");
                assert_eq!(child.provider, "opencode");
                assert_eq!(child.model, "opencode-go/deepseek-v4-pro");
                assert_eq!(child.isolation, "worktree");
            }
            other => panic!("expected DelegateStarted, got {:?}", other),
        }

        // Empty providerInstanceId must NOT shadow driverKind or response model.
        let ev2 = detect_swarm_tool_call(
            "delegate_task",
            Some(&json!({
                "role": "implementation",
                "target": {
                    "providerInstanceId": "  ",
                    "driverKind": "opencode",
                    "model": ""
                },
                "task": "Own src/cli.rs"
            })),
            Some(&json!({"taskId": "ds-impl-2", "model": "opencode-go/deepseek-v4.1-flash"})),
            false,
        )
        .unwrap();
        match ev2 {
            SwarmToolEvent::DelegateStarted { child } => {
                assert_eq!(child.provider, "opencode");
                assert_eq!(child.model, "opencode-go/deepseek-v4.1-flash");
            }
            other => panic!("expected DelegateStarted, got {:?}", other),
        }
    }

    #[test]
    fn extract_commit_refs_rejects_pure_decimal_ids_and_timestamps() {
        let text = "@coordinator [done] run 51726539014 ts 2147483647 id 33000000000000 commit 28ef324b branch swarm-core-28ef324b";
        let refs = extract_commit_and_branch_refs(text);
        assert_eq!(refs, vec!["28ef324b", "swarm-core-28ef324b"]);
        assert!(extract_commit_and_branch_refs("51726539014 2147483647 33000000000000 1234567").is_empty());
    }

    #[test]
    fn has_valid_path_segment_rejects_git_ranges() {
        assert!(!has_valid_path_segment("master...HEAD"));
        assert!(!has_valid_path_segment("a..b"));
        assert!(has_valid_path_segment("foo.test.rs"));
        let brief = "Diff origin/master...HEAD and a..b/file.rs, edit src/swarm.rs";
        assert_eq!(extract_owned_paths(brief), vec!["src/swarm.rs"]);
    }

    #[test]
    fn extract_owned_paths_skips_readonly_meta_and_prefers_positive_sections() {
        // Explicit positive ownership section ignores later unrelated headings and read-only lines.
        let structured = "\
## Ownership
- `src/swarm.rs`
- `src/pr.rs`

## Hygiene & Rules
- Read `AGENTS.md` and `CLAUDE.md`
- Follow `.github/PULL_REQUEST_TEMPLATE.md`
- See `src/hooks.rs` for parser invariants
- Reference `src/state.rs`
- Refer to `src/config.rs`
- Per `docs/spec.md`, keep MSRV 1.75
- Run `git diff src/cli.rs`

## Verification
- Check `tests/integration.rs`
";
        assert_eq!(
            extract_owned_paths(structured),
            vec!["src/swarm.rs", "src/pr.rs"]
        );

        // Explicit positive ownership marker allows meta files when explicitly assigned.
        let explicit_meta = "ONLY touch: `AGENTS.md`, `.github/PULL_REQUEST_TEMPLATE.md`\nDo NOT touch: `src/swarm.rs`";
        assert_eq!(
            extract_owned_paths(explicit_meta),
            vec!["AGENTS.md", ".github/PULL_REQUEST_TEMPLATE.md"]
        );

        // Fallback without positive ownership markers still excludes read-only lines & meta files,
        // while preserving normal words like `helper` / `thread` (no false word-boundary match).
        let fallback = "\
Update helper src/helper.rs and thread src/thread.rs
Check AGENTS.md and CLAUDE.md and .github/PULL_REQUEST_TEMPLATE.md
Read src/hooks.rs
See src/config.rs
Run git diff src/pr.rs
";
        assert_eq!(
            extract_owned_paths(fallback),
            vec!["src/helper.rs", "src/thread.rs"]
        );
    }

    #[test]
    fn git_push_and_errexit_multi_clause_landing() {
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "git push -u origin +abc1234:refs/heads/feat/pr"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["abc1234:refs/heads/feat/pr".into()],
                is_continue: false,
            })
        );

        // `-C <worktree/swarm-name>` extracts synthetic swarm-<name> ref alongside push refspec.
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "git -C /worktrees/swarm-core-28ef324b push origin HEAD:feat/pr"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: Some("/worktrees/swarm-core-28ef324b".into()),
                refs: vec!["swarm-core-28ef324b".into(), "HEAD:feat/pr".into()],
                is_continue: false,
            })
        );

        // Rejected push flags and deletion refspecs.
        for rejected in [
            "git push --dry-run origin swarm-core",
            "git push -n origin swarm-core",
            "git push --delete origin swarm-core",
            "git push -d origin swarm-core",
            "git push --help",
            "git push -h",
            "git push origin :old-branch",
        ] {
            assert_eq!(
                detect_swarm_tool_call(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                ),
                None,
                "expected None for push: {}",
                rejected
            );
        }

        // Unconditional `set -euo pipefail` accumulates all landed refs across clauses.
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "set -euo pipefail\ngit cherry-pick aaaa111\ngit cherry-pick bbbb222\necho done"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["aaaa111".into(), "bbbb222".into()],
                is_continue: false,
            })
        );

        // `set +e` and `set +o errexit` stop accumulating subsequent non-final clauses.
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "set -e\ngit cherry-pick aaaa111\nset +e\ngit cherry-pick bbbb222\necho done"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["aaaa111".into()],
                is_continue: false,
            })
        );
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "set -o errexit\ngit cherry-pick aaaa111\nset +o errexit\ngit cherry-pick bbbb222\necho done"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["aaaa111".into()],
                is_continue: false,
            })
        );

        // Masked/conditional clauses under `set -e` are rejected.
        for rejected in [
            "set -e\ngit cherry-pick aaaa111 || true",
            "set -e\ngit cherry-pick aaaa111 | cat",
            "set -e\n! git cherry-pick aaaa111",
            "set -e\ngit cherry-pick aaaa111 &",
            "if false; then\n  set -e\nfi\ngit cherry-pick aaaa111\necho done",
            "set -e\nif false; then\n  git cherry-pick aaaa111\nfi\necho done",
            "set -e\ncd repo && if [ -f x ]; then\n  git cherry-pick abc1234\nfi\necho done",
            "set -e\ncd repo || if [ -f x ]; then\n  git cherry-pick abc1234\nfi\necho done",
            "set -e\necho ok | while read line; do\n  git cherry-pick abc1234\ndone\necho done",
            "set -e\nif true; then cd repo && if [ -f x ]; then git cherry-pick abc1234; fi\n  git cherry-pick def5678\nfi\necho done",
        ] {
            assert_eq!(
                detect_swarm_tool_call(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                ),
                None,
                "expected None for errexit script: {}",
                rejected
            );
        }

        let chained_if = "set -e\ncd repo && if [ -f x ]; then\n  git cherry-pick abc1234\nfi\necho done";
        let segs = errexit_safe_and_segments(chained_if).expect("final echo done clause should remain");
        assert_eq!(segs, vec!["echo done".to_string()]);
        assert!(!segs.iter().any(|s| s.contains("cherry-pick")));

        // Quoted or commented keywords must NOT falsely enter control-flow depth.
        let quoted_kw = "set -e\necho \"if && fi\" # && while\ngit cherry-pick abc1234\necho done";
        let quoted_segs = errexit_safe_and_segments(quoted_kw).unwrap();
        assert!(quoted_segs.iter().any(|s| s == "git cherry-pick abc1234"));
    }

    #[test]
    fn worker_matches_ranges_refspecs_and_sibling_worktree_vs_anonymous_fallback() {
        let w = SwarmWorker {
            name: "core".into(),
            workspace: "share".into(),
            status: "done".into(),
            was_done: true,
            commit_refs: vec!["aaaa111".into()],
            ..Default::default()
        };
        assert!(worker_matches_land_ref(&w, "aaaa111^..bbbb222"));
        assert!(worker_matches_land_ref(&w, "base000...aaaa111~2"));
        assert!(worker_matches_land_ref(&w, "+aaaa111:refs/heads/feat/pr"));
        assert!(worker_matches_land_ref(&w, "HEAD:refs/heads/swarm-core-28ef324b"));
        assert!(worker_matches_land_ref(&w, "refs/remotes/origin/swarm-core-28ef324b"));
        assert!(!worker_matches_land_ref(&w, "base000..cccc333"));

        // Anonymous single-worker fallback (empty commit_refs) strictly enforces target_dir_in_workspaces.
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![SwarmWorker {
                    name: "anon".into(),
                    workspace: "share".into(),
                    status: "done".into(),
                    was_done: true,
                    commit_refs: Vec::new(),
                    ..Default::default()
                }],
            },
        );
        let ws = vec!["/repo/main".to_string()];
        apply_swarm_event_with_workspaces(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: Some("/other/repo".into()),
                refs: vec!["HEAD".into()],
                is_continue: false,
            },
            &ws,
            Some("/repo/main"),
        );
        assert_eq!(tracking.unlanded_done_workers().len(), 1);

        // Explicit swarm-<name> branch in sibling worktree DOES land even without commit_refs.
        apply_swarm_event_with_workspaces(
            &mut tracking,
            SwarmToolEvent::GitLanded {
                target_dir: Some("/tmp/sibling-pr-wt".into()),
                refs: vec!["HEAD:refs/heads/swarm-anon-1234abcd".into()],
                is_continue: false,
            },
            &ws,
            Some("/repo/main"),
        );
        assert!(tracking.unlanded_done_workers().is_empty());
    }

    #[test]
    fn swarm_wait_all_payload_shapes_update_done_refs_and_verdict() {
        assert!(SWARM_TOOL_NAMES.contains(&"swarm_wait"));

        let mut tracking = SwarmTracking::default();
        for (name, ws, brief) in [
            ("w-core", "share", "Own src/swarm.rs"),
            ("w-pr", "branch", "Own src/pr.rs"),
            ("w-cli", "share", "Own src/cli.rs"),
            ("verifier", "inherit", "Read-only verifier"),
        ] {
            let add_ev = detect_swarm_tool_call(
                "swarm",
                Some(&json!({"action": "add", "name": name, "workspace": ws, "brief": brief})),
                None,
                false,
            )
            .unwrap();
            apply_swarm_event(&mut tracking, add_ev);
        }

        // 1. {"messages": [...]}
        let ev1 = detect_swarm_tool_call(
            "swarm_wait",
            Some(&json!({"since": 0})),
            Some(&json!({
                "messages": [
                    {"seq": 1, "agent": "w-core", "text": "@coordinator [done] a1b2c3d landed core"}
                ]
            })),
            false,
        )
        .expect("messages payload");
        apply_swarm_event(&mut tracking, ev1);
        let core = tracking.workers.iter().find(|w| w.name == "w-core").unwrap();
        assert_eq!(core.status, "done");
        assert!(core.was_done);
        assert_eq!(core.commit_refs, vec!["a1b2c3d".to_string()]);

        // 2. {"events": [...]} with from + message
        let ev2 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!({
                "events": [
                    {"seq": 2, "from": "w-pr", "message": "@coordinator [done] `def4567` pr done"}
                ]
            })),
            false,
        )
        .expect("events payload");
        apply_swarm_event(&mut tracking, ev2);
        let pr_w = tracking.workers.iter().find(|w| w.name == "w-pr").unwrap();
        assert_eq!(pr_w.status, "done");
        assert_eq!(pr_w.commit_refs, vec!["def4567".to_string()]);

        // 3. {"posts": [...]} inside structuredContent with sender + body
        let ev3 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!({
                "structuredContent": {
                    "posts": [
                        {"seq": 3, "sender": "verifier", "body": "@coordinator VERDICT: FAIL found issue"}
                    ]
                }
            })),
            false,
        )
        .expect("posts in structuredContent payload");
        apply_swarm_event(&mut tracking, ev3);
        assert!(tracking.verifier_failed);
        assert!(!tracking.verifier_passed);

        // 4. Top-level JSON array [...]
        let ev4 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!([
                {"seq": 4, "agent": "w-cli", "text": "@coordinator [done] swarm-w-cli-99aabbcc done"}
            ])),
            false,
        )
        .expect("top-level array payload");
        apply_swarm_event(&mut tracking, ev4);
        let cli_w = tracking.workers.iter().find(|w| w.name == "w-cli").unwrap();
        assert_eq!(cli_w.status, "done");
        assert_eq!(cli_w.commit_refs, vec!["swarm-w-cli-99aabbcc".to_string()]);

        // 5. Stringified JSON array inside MCP content[i].text
        let arr_str = serde_json::to_string(&json!([
            {"seq": 5, "agent": "verifier", "text": "@coordinator VERDICT: PASS all checks green"}
        ]))
        .unwrap();
        let ev5 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!({
                "content": [{"type": "text", "text": arr_str}]
            })),
            false,
        )
        .expect("MCP content[i].text stringified array payload");
        apply_swarm_event(&mut tracking, ev5);
        assert!(tracking.verifier_passed);
        assert!(!tracking.verifier_failed);

        // 6. Stringified single message object inside output
        let single_str = serde_json::to_string(&json!({
            "seq": 6,
            "sender": "verifier",
            "body": "VERDICT: FAIL regression detected"
        }))
        .unwrap();
        let ev6 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!({"output": single_str})),
            false,
        )
        .expect("stringified single message in output");
        apply_swarm_event(&mut tracking, ev6);
        assert!(tracking.verifier_failed);
        assert!(!tracking.verifier_passed);

        // 7. Direct single message object with agent/from/sender + text/message/body
        let ev7 = detect_swarm_tool_call(
            "swarm_wait",
            None,
            Some(&json!({
                "seq": 7,
                "from": "verifier",
                "message": "VERDICT: PASS fixed"
            })),
            false,
        )
        .expect("direct single message object");
        apply_swarm_event(&mut tracking, ev7);
        assert!(tracking.verifier_passed);
        assert!(!tracking.verifier_failed);

        // 8. Arbitrary object without agent/from/sender/author must NOT produce a board message.
        assert_eq!(
            detect_swarm_tool_call(
                "swarm_wait",
                None,
                Some(&json!({"text": "VERDICT: FAIL"})),
                false,
            ),
            None
        );
    }

    #[test]
    fn git_rebase_landing_flags_continue_rejects_and_applies() {
        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "git rebase a1b2c3d"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["a1b2c3d".into()],
                is_continue: false,
            })
        );

        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({
                    "CommandLine": "git -C /repo/main rebase -i --autostash --rebase-merges --onto origin/main -X theirs -m swarm-core-1234abcd"
                })),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: Some("/repo/main".into()),
                refs: vec!["swarm-core-1234abcd".into()],
                is_continue: false,
            })
        );

        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({
                    "CommandLine": "git rebase --onto=main -x \"cargo test\" --strategy ort swarm-pr"
                })),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec!["swarm-pr".into()],
                is_continue: false,
            })
        );

        assert_eq!(
            detect_swarm_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "git rebase --continue"})),
                None,
                false,
            ),
            Some(SwarmToolEvent::GitLanded {
                target_dir: None,
                refs: vec![],
                is_continue: true,
            })
        );

        for rejected in [
            "git rebase",
            "git rebase --abort",
            "git rebase --skip",
            "git rebase --quit",
            "git rebase --help",
            "git rebase -h",
            "git rebase --show-current-patch",
            "git rebase --edit-todo",
        ] {
            assert_eq!(
                detect_swarm_tool_call(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                ),
                None,
                "expected None for {}",
                rejected
            );
        }

        // End-to-end landing clears unlanded worker via `git rebase <sha>`.
        let mut tracking = SwarmTracking::default();
        apply_swarm_event(
            &mut tracking,
            SwarmToolEvent::WorkersAdded {
                workers: vec![SwarmWorker {
                    name: "core".into(),
                    workspace: "share".into(),
                    status: "done".into(),
                    was_done: true,
                    commit_refs: vec!["a1b2c3d".into()],
                    ..Default::default()
                }],
            },
        );
        assert_eq!(tracking.unlanded_done_workers().len(), 1);
        let ev = detect_swarm_tool_call(
            "run_command",
            Some(&json!({"CommandLine": "git rebase --autostash a1b2c3d"})),
            None,
            false,
        )
        .unwrap();
        apply_swarm_event(&mut tracking, ev);
        assert!(tracking.unlanded_done_workers().is_empty());
    }

    #[test]
    fn find_unlanded_worker_for_kill_and_detect_swarm_kill_target_rules() {
        let mut tracking = SwarmTracking::default();
        tracking.workers = vec![
            SwarmWorker {
                name: "w-done".into(),
                workspace: "share".into(),
                status: "done".into(),
                was_done: true,
                landed: false,
                ..Default::default()
            },
            SwarmWorker {
                name: "w-was-done".into(),
                workspace: "branch".into(),
                status: "active".into(),
                was_done: true,
                landed: false,
                ..Default::default()
            },
            SwarmWorker {
                name: "w-commits".into(),
                workspace: "share".into(),
                status: "active".into(),
                was_done: false,
                commit_refs: vec!["deadbee".into()],
                landed: false,
                ..Default::default()
            },
            SwarmWorker {
                name: "w-landed".into(),
                workspace: "share".into(),
                status: "done".into(),
                was_done: true,
                landed: true,
                ..Default::default()
            },
            SwarmWorker {
                name: "w-active-clean".into(),
                workspace: "share".into(),
                status: "active".into(),
                was_done: false,
                landed: false,
                ..Default::default()
            },
            SwarmWorker {
                name: "w-inherit".into(),
                workspace: "inherit".into(),
                status: "done".into(),
                was_done: true,
                landed: false,
                ..Default::default()
            },
            SwarmWorker {
                name: "monitor".into(),
                workspace: "share".into(),
                status: "done".into(),
                was_done: true,
                landed: false,
                ..Default::default()
            },
        ];

        assert_eq!(
            find_unlanded_worker_for_kill(&tracking, " w-done ").map(|w| w.name.as_str()),
            Some("w-done")
        );
        assert_eq!(
            find_unlanded_worker_for_kill(&tracking, "w-was-done").map(|w| w.name.as_str()),
            Some("w-was-done")
        );
        assert_eq!(
            find_unlanded_worker_for_kill(&tracking, "w-commits").map(|w| w.name.as_str()),
            Some("w-commits")
        );
        assert!(find_unlanded_worker_for_kill(&tracking, "w-landed").is_none());
        assert!(find_unlanded_worker_for_kill(&tracking, "w-active-clean").is_none());
        assert!(find_unlanded_worker_for_kill(&tracking, "w-inherit").is_none());
        assert!(find_unlanded_worker_for_kill(&tracking, "monitor").is_none());
        assert!(find_unlanded_worker_for_kill(&tracking, "unknown").is_none());
        assert!(find_unlanded_worker_for_kill(&tracking, "   ").is_none());

        assert_eq!(
            detect_swarm_kill_target(
                "swarm",
                Some(&json!({"action": "kill", "name": " w-done "}))
            ),
            Some("w-done".to_string())
        );
        assert_eq!(
            detect_swarm_kill_target(
                "CORTEX_STEP_TYPE_SWARM",
                Some(&json!({"action": "KILL", "name": "w-commits"}))
            ),
            Some("w-commits".to_string())
        );
        assert_eq!(
            detect_swarm_kill_target("swarm", Some(&json!({"action": "add", "name": "w-done"}))),
            None
        );
        assert_eq!(
            detect_swarm_kill_target("swarm", Some(&json!({"action": "kill", "name": "   "}))),
            None
        );
        assert_eq!(detect_swarm_kill_target("swarm", None), None);
        assert_eq!(
            detect_swarm_kill_target(
                "run_command",
                Some(&json!({"action": "kill", "name": "w-done"}))
            ),
            None
        );
    }
}
