//! Rich PR lifecycle and cross-provider peer-review gate tracking.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hooks::final_clause_safe_and_segments;
use crate::state::{now_secs, truncate_chars};

const MAX_URL_CHARS: usize = 512;
const MAX_PROVIDER_CHARS: usize = 64;
const MAX_MODEL_CHARS: usize = 128;
const MAX_REPO_CHARS: usize = 160;
const MAX_TASK_ID_CHARS: usize = 128;

pub const PR_TOOL_NAMES: &[&str] = &[
    "pull_request_create",
    "mcp_t3-code_pull_request_create",
    "mcp__t3_code__pull_request_create",
    "delegate_task",
    "mcp_t3-code_delegate_task",
    "mcp__t3_code__delegate_task",
    "task_status",
    "mcp_t3-code_task_status",
    "mcp__t3_code__task_status",
    "tool_call",
    "mcp_t3-code_tool_call",
    "mcp__t3_code__tool_call",
];

/// Persistent PR lifecycle and cross-provider review state (backward-compatible with `{url, state}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PrTracking {
    pub url: String,
    pub number: Option<u64>,
    pub repo: String,
    /// `"" | "OPEN" | "MERGED" | "CLOSED"`
    pub state: String,
    /// `"" | "pending" | "approved" | "changes_requested"`
    pub review_status: String,
    pub review_provider: String,
    pub review_model: String,
    pub review_task_id: String,
    pub auto_merge_enabled: bool,
    pub updated_at: f64,
}

/// Gate policy controlling which PR / peer-review conditions block stopping.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PrGateConfig {
    pub require_peer_review: bool,
    pub require_pr_merged: bool,
}

/// Normalized PR or cross-provider review event extracted from a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrToolEvent {
    PrCreated {
        url: Option<String>,
    },
    PrAutoMergeEnabled {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PrMerged {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PeerReviewStarted {
        provider: String,
        model: Option<String>,
        task_id: Option<String>,
    },
    PeerReviewCompleted {
        provider: String,
        model: Option<String>,
        task_id: Option<String>,
        status: String,
    },
}

/// Normalize PR lifecycle state (`OPEN` | `MERGED` | `CLOSED`, case-insensitive).
pub fn parse_pr_state(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "open" => Some("OPEN"),
        "merged" => Some("MERGED"),
        "closed" => Some("CLOSED"),
        _ => None,
    }
}

/// Normalize peer-review status (`none` | `pending` | `approved` | `changes_requested`, case-insensitive).
pub fn parse_review_status(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => Some("none"),
        "pending" => Some("pending"),
        "approved" => Some("approved"),
        "changes_requested" => Some("changes_requested"),
        _ => None,
    }
}

/// Extract a positive PR number from a URL containing a `/pull/<n>` path segment.
pub fn parse_pr_number(url: &str) -> Option<u64> {
    let trimmed = url.trim();
    let mut rest = trimmed;
    while let Some(pos) = rest.find("/pull/") {
        let after = &rest[pos + "/pull/".len()..];
        let digits_len = after
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_len > 0 {
            let boundary = after.as_bytes().get(digits_len).copied();
            let valid_boundary = matches!(boundary, None | Some(b'/') | Some(b'?') | Some(b'#'));
            if valid_boundary {
                if let Ok(num) = after[..digits_len].parse::<u64>() {
                    if num >= 1 {
                        return Some(num);
                    }
                }
            }
        }
        rest = after;
    }
    None
}

/// Extract normalized lowercase `owner/repo` from a GitHub-style PR URL (`/<owner>/<repo>/pull/<n>`).
pub fn parse_pr_repo(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let after_host = without_scheme.split_once('/')?.1;
    let parts: Vec<&str> = after_host.split('/').collect();
    if parts.len() >= 4 && parts[2] == "pull" {
        let owner = parts[0].trim();
        let repo = parts[1].trim();
        let num_part = parts[3].split(['?', '#']).next().unwrap_or("");
        if !owner.is_empty()
            && !repo.is_empty()
            && !num_part.is_empty()
            && num_part.bytes().all(|b| b.is_ascii_digit())
            && num_part.parse::<u64>().map(|n| n >= 1).unwrap_or(false)
        {
            return Some(truncate_chars(
                &format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
                MAX_REPO_CHARS,
            ));
        }
    }
    None
}

fn normalize_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        if let Some(r) = parse_pr_repo(trimmed) {
            return Some(r);
        }
        let after_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))?;
        let after_host = after_scheme.split_once('/')?.1.trim_end_matches('/');
        let mut it = after_host.split('/');
        let owner = it.next()?.trim();
        let repo = it.next()?.trim().trim_end_matches(".git");
        if it.next().is_some() || owner.is_empty() || repo.is_empty() {
            return None;
        }
        return Some(truncate_chars(
            &format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
            MAX_REPO_CHARS,
        ));
    }
    let mut it = trimmed.split('/');
    let owner = it.next()?.trim();
    let repo = it.next()?.trim();
    if it.next().is_some()
        || owner.is_empty()
        || repo.is_empty()
        || owner.contains(char::is_whitespace)
        || repo.contains(char::is_whitespace)
    {
        return None;
    }
    Some(truncate_chars(
        &format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
        MAX_REPO_CHARS,
    ))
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

fn is_pr_url(s: &str) -> bool {
    (s.starts_with("https://") || s.starts_with("http://")) && parse_pr_number(s).is_some()
}

fn detect_gh_pr_segment(segment: &str) -> Option<PrToolEvent> {
    let raw_tokens = strip_redirections(tokenize_shell_segment(segment));
    let mut idx = 0usize;
    while idx < raw_tokens.len() {
        let tok = &raw_tokens[idx];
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
    if idx >= raw_tokens.len() || cmd_basename(&raw_tokens[idx].text) != "gh" {
        return None;
    }
    idx += 1;

    // Capture global `gh` flags such as `-R owner/repo` / `--repo=owner/repo` before `pr`.
    let mut global_repo: Option<String> = None;
    while idx < raw_tokens.len() {
        let t = raw_tokens[idx].text.as_str();
        if t == "-R" || t == "--repo" {
            if let Some(val) = raw_tokens.get(idx + 1) {
                global_repo = normalize_repo(&val.text);
            }
            idx += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--repo=") {
            global_repo = normalize_repo(val);
            idx += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("-R").filter(|v| !v.is_empty()) {
            global_repo = normalize_repo(val);
            idx += 1;
            continue;
        }
        break;
    }

    if raw_tokens.get(idx).map(|t| t.text.as_str()) != Some("pr") {
        return None;
    }
    let subcmd = raw_tokens.get(idx + 1).map(|t| t.text.as_str())?;
    let args = &raw_tokens[idx + 2..];

    match subcmd {
        "create" => parse_gh_pr_create(args),
        "merge" => parse_gh_pr_merge(args, global_repo),
        _ => None,
    }
}

fn parse_gh_pr_create(args: &[ShellToken]) -> Option<PrToolEvent> {
    let mut url: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
        }
        if t == "--url" {
            if let Some(val) = args.get(i + 1).map(|tok| tok.text.trim()) {
                if !val.is_empty() {
                    url = Some(truncate_chars(val, MAX_URL_CHARS));
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--url=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                url = Some(truncate_chars(trimmed, MAX_URL_CHARS));
            }
            i += 1;
            continue;
        }
        if matches!(
            t,
            "--title"
                | "-t"
                | "--body"
                | "-b"
                | "--body-file"
                | "-F"
                | "--head"
                | "-H"
                | "--base"
                | "-B"
                | "--label"
                | "-l"
                | "--assignee"
                | "-a"
                | "--reviewer"
                | "-r"
                | "--milestone"
                | "-m"
                | "--project"
                | "-p"
                | "--template"
                | "-T"
                | "--repo"
                | "-R"
        ) {
            i += 2;
            continue;
        }
        if !t.starts_with('-') && url.is_none() && is_pr_url(t) {
            url = Some(truncate_chars(t, MAX_URL_CHARS));
        }
        i += 1;
    }
    Some(PrToolEvent::PrCreated { url })
}

fn parse_gh_pr_merge(args: &[ShellToken], mut repo: Option<String>) -> Option<PrToolEvent> {
    let mut auto_enabled = false;
    let mut number: Option<u64> = None;
    let mut url: Option<String> = None;
    let mut saw_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" || t == "--disable-auto" {
            return None;
        }
        if t == "--auto" {
            auto_enabled = true;
            i += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("--auto=") {
            let lower = val.trim().to_ascii_lowercase();
            if lower == "true" || lower == "1" {
                auto_enabled = true;
            } else if lower == "false" || lower == "0" {
                auto_enabled = false;
            }
            i += 1;
            continue;
        }
        if t == "--repo" || t == "-R" {
            if let Some(val) = args.get(i + 1) {
                repo = normalize_repo(&val.text);
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--repo=") {
            repo = normalize_repo(val);
            i += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("-R").filter(|v| !v.is_empty()) {
            repo = normalize_repo(val);
            i += 1;
            continue;
        }
        if matches!(
            t,
            "--body"
                | "-b"
                | "--body-file"
                | "-F"
                | "--subject"
                | "-t"
                | "--match-head-commit"
                | "--author-email"
        ) {
            i += 2;
            continue;
        }
        if !saw_positional && !t.starts_with('-') {
            saw_positional = true;
            if t.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = t.parse::<u64>() {
                    if n >= 1 {
                        number = Some(n);
                    }
                }
            } else if is_pr_url(t) {
                let clean = truncate_chars(t, MAX_URL_CHARS);
                number = parse_pr_number(&clean);
                if repo.is_none() {
                    repo = parse_pr_repo(&clean);
                }
                url = Some(clean);
            }
        }
        i += 1;
    }
    if auto_enabled {
        Some(PrToolEvent::PrAutoMergeEnabled { number, url, repo })
    } else {
        Some(PrToolEvent::PrMerged { number, url, repo })
    }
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

fn parse_response_obj(response: Option<&Value>) -> Option<Value> {
    let root = parse_json_object_value(response?)?;
    for key in ["structuredContent", "structured_content"] {
        if let Some(obj) = root.get(key).and_then(parse_json_object_value) {
            return Some(obj);
        }
    }
    if let Some(items) = root.get("content").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(text_val) = item.get("text") {
                if let Some(obj) = parse_json_object_value(text_val) {
                    return Some(obj);
                }
            }
        }
    }
    Some(root)
}

fn extract_first_pr_url_from_text(text: &str) -> Option<String> {
    for scheme in ["https://", "http://"] {
        let mut rest = text;
        while let Some(pos) = rest.find(scheme) {
            let start = &rest[pos..];
            let end = start
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '"' | '\'' | '>' | '<' | ')' | ']' | ',' | ';')
                })
                .unwrap_or(start.len());
            let candidate = start[..end].trim_end_matches('.');
            if parse_pr_number(candidate).is_some() && parse_pr_repo(candidate).is_some() {
                return Some(truncate_chars(candidate, MAX_URL_CHARS));
            }
            rest = &start[scheme.len()..];
        }
    }
    None
}

fn extract_pr_url_from_response(response: Option<&Value>) -> Option<String> {
    let root = parse_json_object_value(response?)?;
    for key in ["structuredContent", "structured_content"] {
        if let Some(obj) = root.get(key).and_then(parse_json_object_value) {
            if let Some(u) = extract_optional_url(&obj) {
                return Some(u);
            }
        }
    }
    if let Some(items) = root.get("content").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                if let Some(obj) = serde_json::from_str::<Value>(text)
                    .ok()
                    .filter(|v| v.is_object())
                {
                    if let Some(u) = extract_optional_url(&obj) {
                        return Some(u);
                    }
                }
                if let Some(u) = extract_first_pr_url_from_text(text) {
                    return Some(u);
                }
            }
        }
    }
    extract_optional_url(&root)
}

fn extract_task_id(val: &Value) -> Option<String> {
    ["taskId", "task_id", "id"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_TASK_ID_CHARS))
}

fn extract_optional_url(args: &Value) -> Option<String> {
    ["url", "html_url", "htmlUrl", "pr_url", "prUrl"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_URL_CHARS))
}

fn extract_model(args: &Value) -> String {
    let from_target = args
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
            args.get("model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    truncate_chars(raw, MAX_MODEL_CHARS)
}

fn infer_provider_from_model(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("opencode-go/")
        || lower.starts_with("opencode/")
        || lower.starts_with("web2api/")
    {
        "opencode"
    } else if lower.starts_with("deepseek/") {
        "deepseek"
    } else if lower.starts_with("gemini-") {
        "antigravity"
    } else {
        ""
    }
}

fn extract_provider(args: &Value) -> String {
    let keys = [
        "providerInstanceId",
        "provider_instance_id",
        "driverKind",
        "driver_kind",
        "provider",
    ];
    let from_target = args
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
                args.get(*k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
        .unwrap_or("");
    if !raw.is_empty() {
        return truncate_chars(raw, MAX_PROVIDER_CHARS);
    }
    let model = extract_model(args);
    let inferred = infer_provider_from_model(&model);
    truncate_chars(inferred, MAX_PROVIDER_CHARS)
}

/// Detect a PR lifecycle or cross-provider peer-review event from a completed tool call.
/// Returns `None` on failed tool calls (`has_error == true`), malformed args, or unrelated commands.
pub fn detect_pr_or_review_tool_call(
    tool_name: &str,
    args: &Value,
    response: Option<&Value>,
    has_error: bool,
) -> Option<PrToolEvent> {
    if has_error {
        return None;
    }
    let norm = normalize_tool_name(tool_name);

    // Unwrap Antigravity deferred MCP wrapper (`mcp_t3-code_tool_call` / `tool_call`).
    if norm == "tool_call" {
        let inner_name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if normalize_tool_name(inner_name) == "tool_call" {
            return None;
        }
        let parsed_inner_args = match args.get("arguments") {
            Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok()?,
            Some(v @ Value::Object(_)) => v.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        return detect_pr_or_review_tool_call(inner_name, &parsed_inner_args, response, false);
    }

    if is_shell_tool(&norm) {
        let cmd = ["CommandLine", "command", "cmd"]
            .iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty() {
            return None;
        }
        let segments = final_clause_safe_and_segments(cmd)?;
        let mut last_event: Option<PrToolEvent> = None;
        for seg in segments {
            if let Some(ev) = detect_gh_pr_segment(&seg) {
                last_event = Some(ev);
            }
        }
        return last_event;
    }

    let resp_obj = parse_response_obj(response);

    match norm.as_str() {
        "pull_request_create" => {
            let url = resp_obj
                .as_ref()
                .and_then(extract_optional_url)
                .or_else(|| extract_pr_url_from_response(response))
                .or_else(|| extract_optional_url(args));
            Some(PrToolEvent::PrCreated { url })
        }
        "delegate_task" => {
            let role = args
                .get("role")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !role.eq_ignore_ascii_case("review") {
                return None;
            }
            let mut provider = extract_provider(args);
            if provider.is_empty() {
                if let Some(ref r) = resp_obj {
                    provider = extract_provider(r);
                }
            }
            let mut model = extract_model(args);
            if model.is_empty() {
                if let Some(ref r) = resp_obj {
                    model = extract_model(r);
                }
            }
            let task_id = resp_obj
                .as_ref()
                .and_then(extract_task_id)
                .or_else(|| extract_task_id(args));
            Some(PrToolEvent::PeerReviewStarted {
                provider,
                model: (!model.is_empty()).then_some(model),
                task_id,
            })
        }
        "task_status" => {
            let role = args
                .get("role")
                .and_then(|v| v.as_str())
                .or_else(|| resp_obj.as_ref().and_then(|r| r.get("role")).and_then(|v| v.as_str()));
            if let Some(role_str) = role {
                let trimmed = role_str.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("review") {
                    return None;
                }
            }
            let status_keys = ["reviewStatus", "review_status", "verdict", "status"];
            let raw_status = resp_obj
                .as_ref()
                .and_then(|r| status_keys.iter().find_map(|k| r.get(*k).and_then(|v| v.as_str())))
                .or_else(|| status_keys.iter().find_map(|k| args.get(*k).and_then(|v| v.as_str())))?;
            let status = parse_review_status(raw_status)?;
            if !matches!(status, "approved" | "changes_requested") {
                return None;
            }
            let mut provider = resp_obj
                .as_ref()
                .map(extract_provider)
                .unwrap_or_default();
            if provider.is_empty() {
                provider = extract_provider(args);
            }
            let mut model = resp_obj
                .as_ref()
                .map(extract_model)
                .unwrap_or_default();
            if model.is_empty() {
                model = extract_model(args);
            }
            let task_id = extract_task_id(args)
                .or_else(|| resp_obj.as_ref().and_then(extract_task_id));
            Some(PrToolEvent::PeerReviewCompleted {
                provider,
                model: (!model.is_empty()).then_some(model),
                task_id,
                status: status.to_string(),
            })
        }
        _ => None,
    }
}

fn target_conflicts(
    pr: &PrTracking,
    number: Option<u64>,
    url: Option<&str>,
    repo: Option<&str>,
) -> bool {
    let tracked_repo = if !pr.repo.trim().is_empty() {
        normalize_repo(&pr.repo)
    } else {
        parse_pr_repo(&pr.url)
    };
    let tracked_num = pr.number.or_else(|| parse_pr_number(&pr.url));
    let ev_url_trimmed = url.map(str::trim).filter(|s| !s.is_empty());
    let ev_repo = repo
        .and_then(normalize_repo)
        .or_else(|| ev_url_trimmed.and_then(parse_pr_repo));
    let ev_num = number.or_else(|| ev_url_trimmed.and_then(parse_pr_number));

    if let (Some(tr), Some(er)) = (&tracked_repo, &ev_repo) {
        if !tr.eq_ignore_ascii_case(er) {
            return true;
        }
    }
    if let (Some(tn), Some(en)) = (tracked_num, ev_num) {
        if tn != en {
            return true;
        }
    }
    if !pr.url.is_empty() {
        if let Some(ev_url) = ev_url_trimmed {
            if (tracked_repo.is_none()
                || ev_repo.is_none()
                || tracked_num.is_none()
                || ev_num.is_none())
                && pr.url != ev_url
            {
                return true;
            }
        }
    }
    false
}

fn backfill_pr_target(
    pr: &mut PrTracking,
    number: Option<u64>,
    url: Option<&str>,
    repo: Option<&str>,
) {
    if pr.url.is_empty() {
        if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
            pr.url = truncate_chars(u, MAX_URL_CHARS);
        }
    }
    if pr.number.is_none() {
        pr.number = number.or_else(|| url.and_then(parse_pr_number));
    }
    if pr.repo.is_empty() {
        if let Some(r) = repo
            .and_then(normalize_repo)
            .or_else(|| url.and_then(parse_pr_repo))
        {
            pr.repo = r;
        }
    }
}

/// Apply a normalized `PrToolEvent` to `PrTracking`.
pub fn apply_pr_event(pr: &mut PrTracking, event: &PrToolEvent) {
    match event {
        PrToolEvent::PrCreated { url } => {
            // Always clear previous PR metadata so switching PRs (even without URL)
            // never leaks stale review approval, task IDs, repo, or auto-merge state.
            pr.url.clear();
            pr.number = None;
            pr.repo.clear();
            pr.state = "OPEN".to_string();
            pr.auto_merge_enabled = false;
            pr.review_status.clear();
            pr.review_provider.clear();
            pr.review_model.clear();
            pr.review_task_id.clear();
            if let Some(raw_url) = url {
                let trimmed = raw_url.trim();
                if !trimmed.is_empty() {
                    pr.url = truncate_chars(trimmed, MAX_URL_CHARS);
                    pr.number = parse_pr_number(trimmed);
                    pr.repo = parse_pr_repo(trimmed).unwrap_or_default();
                }
            }
            pr.updated_at = now_secs();
        }
        PrToolEvent::PrAutoMergeEnabled { number, url, repo } => {
            if target_conflicts(pr, *number, url.as_deref(), repo.as_deref()) {
                return;
            }
            backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
            pr.auto_merge_enabled = true;
            if pr.state.trim().is_empty() {
                pr.state = "OPEN".to_string();
            }
            pr.updated_at = now_secs();
        }
        PrToolEvent::PrMerged { number, url, repo } => {
            if target_conflicts(pr, *number, url.as_deref(), repo.as_deref()) {
                return;
            }
            backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
            pr.state = "MERGED".to_string();
            pr.updated_at = now_secs();
        }
        PrToolEvent::PeerReviewStarted {
            provider,
            model,
            task_id,
        } => {
            pr.review_status = "pending".to_string();
            let clean_provider = truncate_chars(provider.trim(), MAX_PROVIDER_CHARS);
            if !clean_provider.is_empty() {
                pr.review_provider = clean_provider;
            }
            pr.review_model = model
                .as_deref()
                .map(|s| truncate_chars(s.trim(), MAX_MODEL_CHARS))
                .unwrap_or_default();
            pr.review_task_id = task_id
                .as_deref()
                .map(|s| truncate_chars(s.trim(), MAX_TASK_ID_CHARS))
                .unwrap_or_default();
            pr.updated_at = now_secs();
        }
        PrToolEvent::PeerReviewCompleted {
            provider,
            model,
            task_id,
            status,
        } => {
            let Some(norm_status) = parse_review_status(status) else {
                return;
            };
            if !pr.review_task_id.is_empty() {
                let incoming_id = task_id.as_deref().map(str::trim).unwrap_or("");
                if incoming_id != pr.review_task_id {
                    return;
                }
            } else if let Some(tid) = task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                pr.review_task_id = truncate_chars(tid, MAX_TASK_ID_CHARS);
            }
            pr.review_status = if norm_status == "none" {
                String::new()
            } else {
                norm_status.to_string()
            };
            let clean_provider = truncate_chars(provider.trim(), MAX_PROVIDER_CHARS);
            let provider_changed = !clean_provider.is_empty()
                && !pr.review_provider.is_empty()
                && !pr.review_provider.eq_ignore_ascii_case(&clean_provider);
            if !clean_provider.is_empty() {
                pr.review_provider = clean_provider;
            }
            let incoming_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_chars(s, MAX_MODEL_CHARS));
            if norm_status == "none" {
                pr.review_model.clear();
            } else if let Some(clean_model) = incoming_model {
                pr.review_model = clean_model;
            } else if provider_changed {
                pr.review_model.clear();
            }
            pr.updated_at = now_secs();
        }
    }
}

/// Evaluate PR / peer-review completion gates.
/// Returns an empty vector when all enabled gates are satisfied or both flags are false.
pub fn evaluate_pr_gate(pr: &PrTracking, cfg: &PrGateConfig) -> Vec<String> {
    let mut reasons = Vec::new();

    if cfg.require_peer_review {
        let status = parse_review_status(&pr.review_status);
        if status != Some("approved") {
            let provider = truncate_chars(pr.review_provider.trim(), MAX_PROVIDER_CHARS);
            let by = if provider.is_empty() {
                String::new()
            } else {
                format!(" ({})", provider)
            };
            match status {
                Some("changes_requested") => reasons.push(format!(
                    "peer review requested changes{} — resolve findings and obtain approval",
                    by
                )),
                Some("pending") => reasons.push(format!(
                    "peer review is still pending{} — wait for approved result before stopping",
                    by
                )),
                _ => reasons.push(
                    "peer review approval required before stopping (run cross-provider review)"
                        .to_string(),
                ),
            }
        }
    }

    if cfg.require_pr_merged {
        let state = parse_pr_state(&pr.state);
        if state != Some("MERGED") {
            let label = match pr.number {
                Some(n) => format!("PR #{}", n),
                None => {
                    let clean_url = truncate_chars(pr.url.trim(), 120);
                    if clean_url.is_empty() {
                        "PR".to_string()
                    } else {
                        format!("PR ({})", clean_url)
                    }
                }
            };
            match state {
                Some("CLOSED") => {
                    reasons.push(format!("{} is CLOSED (not MERGED)", label));
                }
                Some("OPEN") if pr.auto_merge_enabled => {
                    reasons.push(format!(
                        "{} is OPEN with auto-merge enabled — confirm MERGED state before stopping",
                        label
                    ));
                }
                Some("OPEN") => {
                    reasons.push(format!(
                        "{} is OPEN — enable auto-merge and confirm MERGED state before stopping",
                        label
                    ));
                }
                _ => {
                    reasons.push(format!(
                        "{} merge required before stopping (state is not MERGED)",
                        label
                    ));
                }
            }
        }
    }

    reasons
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_pr_state_case_insensitive() {
        assert_eq!(parse_pr_state("open"), Some("OPEN"));
        assert_eq!(parse_pr_state(" OPEN "), Some("OPEN"));
        assert_eq!(parse_pr_state("Merged"), Some("MERGED"));
        assert_eq!(parse_pr_state("closed"), Some("CLOSED"));
        assert_eq!(parse_pr_state(""), None);
        assert_eq!(parse_pr_state("draft"), None);
    }

    #[test]
    fn parse_review_status_case_insensitive() {
        assert_eq!(parse_review_status("none"), Some("none"));
        assert_eq!(parse_review_status(" PENDING "), Some("pending"));
        assert_eq!(parse_review_status("Approved"), Some("approved"));
        assert_eq!(
            parse_review_status("CHANGES_REQUESTED"),
            Some("changes_requested")
        );
        assert_eq!(parse_review_status(""), None);
        assert_eq!(parse_review_status("completed"), None);
        assert_eq!(parse_review_status("lgtm"), None);
    }

    #[test]
    fn parse_pr_number_variants() {
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42/"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42/files"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42?tab=checks"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42#discussion_r1"),
            Some(42)
        );
        assert_eq!(
            parse_pr_number("https://github.com/pull/repo/pull/108"),
            Some(108)
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/0"),
            None
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pull/42abc"),
            None
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/issues/42"),
            None
        );
        assert_eq!(
            parse_pr_number("https://github.com/jclee941/agentworkflow/pulls"),
            None
        );
    }

    #[test]
    fn detect_gh_pr_create_and_url_extraction() {
        let ev = detect_pr_or_review_tool_call(
            "run_command",
            &json!({
                "CommandLine": "gh pr create --title \"feat(pr): 한글 제목\" --body \"본문\" --url https://github.com/jclee941/agentworkflow/pull/17"
            }),
            None,
            false,
        );
        assert_eq!(
            ev,
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/jclee941/agentworkflow/pull/17".to_string())
            })
        );

        let ev_eq = detect_pr_or_review_tool_call(
            "bash",
            &json!({"command": "GH_TOKEN=tok /usr/bin/gh -R o/r pr create --url=https://github.com/o/r/pull/9"}),
            None,
            false,
        );
        assert_eq!(
            ev_eq,
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/o/r/pull/9".to_string())
            })
        );

        // Body containing a PR URL must not pollute extracted URL.
        let ev_body = detect_pr_or_review_tool_call(
            "shell_command",
            &json!({"cmd": "gh pr create --title \"fix\" --body \"see https://github.com/o/r/pull/99\""}),
            None,
            false,
        );
        assert_eq!(ev_body, Some(PrToolEvent::PrCreated { url: None }));

        // Dry-run and help are ignored.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --dry-run"}),
                None,
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --help"}),
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn detect_gh_pr_merge_modes_and_flags() {
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 12 --auto --squash"}),
                None,
                false
            ),
            Some(PrToolEvent::PrAutoMergeEnabled {
                number: Some(12),
                url: None,
                repo: None
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "cd /repo && gh -R Owner/Repo pr merge 12 --squash --auto=true 2>&1"}),
                None,
                false
            ),
            Some(PrToolEvent::PrAutoMergeEnabled {
                number: Some(12),
                url: None,
                repo: Some("owner/repo".to_string())
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge https://github.com/jclee941/agentworkflow/pull/12 --squash --delete-branch"}),
                None,
                false
            ),
            Some(PrToolEvent::PrMerged {
                number: Some(12),
                url: Some("https://github.com/jclee941/agentworkflow/pull/12".to_string()),
                repo: Some("jclee941/agentworkflow".to_string())
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 12 --squash --auto=false"}),
                None,
                false
            ),
            Some(PrToolEvent::PrMerged {
                number: Some(12),
                url: None,
                repo: None
            })
        );
        // `--auto` inside --subject value must not trigger PrAutoMergeEnabled.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 12 --subject \"fix --auto handling\""}),
                None,
                false
            ),
            Some(PrToolEvent::PrMerged {
                number: Some(12),
                url: None,
                repo: None
            })
        );
        // `--disable-auto` and `--help` must be ignored.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 12 --disable-auto"}),
                None,
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge --help"}),
                None,
                false
            ),
            None
        );
        // Create then auto-merge in one final clause reports latest lifecycle step.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --fill && gh pr merge --auto --squash"}),
                None,
                false
            ),
            Some(PrToolEvent::PrAutoMergeEnabled {
                number: None,
                url: None,
                repo: None
            })
        );
        // Redirect with &>/dev/null is allowed.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 12 --squash &>/dev/null"}),
                None,
                false
            ),
            Some(PrToolEvent::PrMerged {
                number: Some(12),
                url: None,
                repo: None
            })
        );
    }

    #[test]
    fn shell_segment_boundary_and_error_safety() {
        let non_matching_cmds = [
            "echo \"gh pr create\"",
            "echo 'gh pr merge --auto'",
            "echo gh pr merge",
            "printf \"gh pr merge --squash\"",
            "git commit -m \"gh pr create\"",
            "rg \"gh pr merge\" src/",
            "gh pr view 12",
            "gh pr list --state open",
            "gh pr checks 12",
            "gh pr status",
            "# gh pr create --fill",
            "true # ; gh pr merge 10",
            "gh pr merge 10 && # comment",
            "gh pr create --fill || echo fallback",
            "gh pr merge 12 --auto | cat",
            "gh pr merge 12 --auto &",
            "! gh pr merge 12",
            "gh pr create --fill; echo done",
        ];
        for cmd in non_matching_cmds {
            assert_eq!(
                detect_pr_or_review_tool_call("run_command", &json!({"CommandLine": cmd}), None, false),
                None,
                "unexpected trigger for command: {}",
                cmd
            );
        }

        // Earlier `;` clause ignored, final clause triggers.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "echo start; gh pr create --fill"}),
                None,
                false
            ),
            Some(PrToolEvent::PrCreated { url: None })
        );
        // Comment line followed by real final clause triggers.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "true # comment\ngh pr merge 10 --squash"}),
                None,
                false
            ),
            Some(PrToolEvent::PrMerged {
                number: Some(10),
                url: None,
                repo: None
            })
        );
        // Trailing comment line does not hide real final clause.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --fill\n# done"}),
                None,
                false
            ),
            Some(PrToolEvent::PrCreated { url: None })
        );

        // Failed calls must always be ignored.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --url https://github.com/o/r/pull/1"}),
                None,
                true
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 1 --auto"}),
                None,
                true
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr merge 1 --squash"}),
                None,
                true
            ),
            None
        );
    }

    #[test]
    fn detect_t3_pr_and_delegate_review_tools() {
        // URL extracted from response takes precedence over args.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "pull_request_create",
                &json!({"title": "test"}),
                Some(&json!({"url": "https://github.com/jclee941/agentworkflow/pull/55"})),
                false
            ),
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/jclee941/agentworkflow/pull/55".to_string())
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_pull_request_create",
                &json!({"title": "test"}),
                None,
                false
            ),
            Some(PrToolEvent::PrCreated { url: None })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "pull_request_create",
                &json!({"url": "https://github.com/o/r/pull/55"}),
                None,
                true
            ),
            None
        );

        // delegate_task filters strictly on role == "review" and captures taskId from response.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_delegate_task",
                &json!({
                    "role": "review",
                    "target": {"providerInstanceId": "codex"}
                }),
                Some(&json!({"taskId": "rev-42"})),
                false
            ),
            Some(PrToolEvent::PeerReviewStarted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("rev-42".to_string())
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "delegate_task",
                &json!({
                    "role": "REVIEW",
                    "target": {"providerInstanceId": "antigravity"}
                }),
                None,
                false
            ),
            Some(PrToolEvent::PeerReviewStarted {
                provider: "antigravity".to_string(),
                model: None,
                task_id: None
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_delegate_task",
                &json!({
                    "role": "implement",
                    "target": {"providerInstanceId": "codex"}
                }),
                None,
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_delegate_task",
                &json!({
                    "role": "review",
                    "target": {"providerInstanceId": "codex"}
                }),
                None,
                true
            ),
            None
        );

        // task_status parses verdict from response and correlates taskId.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_task_status",
                &json!({"taskId": "t1"}),
                None,
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({"taskId": "t1"}),
                Some(&json!({"status": "completed"})),
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({"taskId": "t1"}),
                Some(&json!({"reviewStatus": "pending"})),
                false
            ),
            None
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_task_status",
                &json!({"taskId": "t1"}),
                Some(&json!({
                    "reviewStatus": "approved",
                    "target": {"providerInstanceId": "codex"}
                })),
                false
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("t1".to_string()),
                status: "approved".to_string()
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({
                    "taskId": "t1",
                    "status": "CHANGES_REQUESTED",
                    "provider": "codex"
                }),
                None,
                false
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("t1".to_string()),
                status: "changes_requested".to_string()
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({
                    "taskId": "t1",
                    "role": "implement",
                    "reviewStatus": "approved"
                }),
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn apply_pr_event_lifecycle_transitions() {
        let mut pr = PrTracking::default();

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrCreated {
                url: Some("https://github.com/jclee941/agentworkflow/pull/10".to_string()),
            },
        );
        assert_eq!(pr.url, "https://github.com/jclee941/agentworkflow/pull/10");
        assert_eq!(pr.number, Some(10));
        assert_eq!(pr.repo, "jclee941/agentworkflow");
        assert_eq!(pr.state, "OPEN");
        assert!(pr.updated_at > 0.0);

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewStarted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("task-10".to_string()),
            },
        );
        assert_eq!(pr.review_status, "pending");
        assert_eq!(pr.review_provider, "codex");
        assert_eq!(pr.review_task_id, "task-10");

        // Mismatched or missing task_id MUST be ignored while task-10 is tracked.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("task-other".to_string()),
                status: "approved".to_string(),
            },
        );
        assert_eq!(pr.review_status, "pending");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: None,
                status: "approved".to_string(),
            },
        );
        assert_eq!(pr.review_status, "pending");

        // Matching task_id approves.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "".to_string(),
                model: None,
                task_id: Some("task-10".to_string()),
                status: "approved".to_string(),
            },
        );
        assert_eq!(pr.review_status, "approved");
        assert_eq!(pr.review_provider, "codex");

        // Merging a DIFFERENT PR number or repo MUST be ignored.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMerged {
                number: Some(11),
                url: None,
                repo: None,
            },
        );
        assert_eq!(pr.state, "OPEN");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMerged {
                number: Some(10),
                url: None,
                repo: Some("other/repo".to_string()),
            },
        );
        assert_eq!(pr.state, "OPEN");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrAutoMergeEnabled {
                number: Some(99),
                url: None,
                repo: None,
            },
        );
        assert!(!pr.auto_merge_enabled);

        // Matching target updates auto-merge and merge state.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrAutoMergeEnabled {
                number: Some(10),
                url: None,
                repo: Some("jclee941/agentworkflow".to_string()),
            },
        );
        assert!(pr.auto_merge_enabled);
        assert_eq!(pr.state, "OPEN");

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMerged {
                number: Some(10),
                url: None,
                repo: None,
            },
        );
        assert_eq!(pr.state, "MERGED");

        // Auto-merge event must not downgrade MERGED back to OPEN.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrAutoMergeEnabled {
                number: None,
                url: None,
                repo: None,
            },
        );
        assert_eq!(pr.state, "MERGED");

        // Legacy PR JSON (only url set, number/repo empty) still rejects mismatched merge.
        let mut legacy_pr = PrTracking {
            url: "https://github.com/jclee941/agentworkflow/pull/10".to_string(),
            state: "OPEN".to_string(),
            ..PrTracking::default()
        };
        apply_pr_event(
            &mut legacy_pr,
            &PrToolEvent::PrMerged {
                number: Some(11),
                url: None,
                repo: None,
            },
        );
        assert_eq!(legacy_pr.state, "OPEN");
        apply_pr_event(
            &mut legacy_pr,
            &PrToolEvent::PrMerged {
                number: Some(10),
                url: None,
                repo: Some("other/repo".to_string()),
            },
        );
        assert_eq!(legacy_pr.state, "OPEN");

        // Opening a new PR WITHOUT a URL still clears ALL previous PR state.
        apply_pr_event(&mut pr, &PrToolEvent::PrCreated { url: None });
        assert_eq!(pr.url, "");
        assert_eq!(pr.number, None);
        assert_eq!(pr.repo, "");
        assert_eq!(pr.state, "OPEN");
        assert_eq!(pr.review_status, "");
        assert_eq!(pr.review_provider, "");
        assert_eq!(pr.review_task_id, "");
        assert!(!pr.auto_merge_enabled);

        // `none` normalizes to empty string; invalid status is ignored.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: None,
                status: "pending".to_string(),
            },
        );
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: None,
                status: "bogus".to_string(),
            },
        );
        assert_eq!(pr.review_status, "pending");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: None,
                status: "none".to_string(),
            },
        );
        assert_eq!(pr.review_status, "");
    }

    #[test]
    fn evaluate_pr_gate_matrix() {
        let off = PrGateConfig::default();
        let review_only = PrGateConfig {
            require_peer_review: true,
            require_pr_merged: false,
        };
        let merge_only = PrGateConfig {
            require_peer_review: false,
            require_pr_merged: true,
        };
        let both = PrGateConfig {
            require_peer_review: true,
            require_pr_merged: true,
        };

        let empty = PrTracking::default();
        assert!(evaluate_pr_gate(&empty, &off).is_empty());
        assert_eq!(evaluate_pr_gate(&empty, &review_only).len(), 1);
        assert_eq!(evaluate_pr_gate(&empty, &merge_only).len(), 1);
        assert_eq!(evaluate_pr_gate(&empty, &both).len(), 2);

        let pending_open_auto = PrTracking {
            url: "https://github.com/o/r/pull/7".to_string(),
            number: Some(7),
            repo: "o/r".to_string(),
            state: "OPEN".to_string(),
            review_status: "pending".to_string(),
            review_provider: "codex".to_string(),
            review_model: String::new(),
            review_task_id: "t-7".to_string(),
            auto_merge_enabled: true,
            updated_at: 1.0,
        };
        let reasons = evaluate_pr_gate(&pending_open_auto, &both);
        assert_eq!(reasons.len(), 2);
        assert!(reasons[0].contains("pending"));
        assert!(reasons[0].contains("codex"));
        assert!(reasons[1].contains("PR #7"));
        assert!(reasons[1].contains("auto-merge enabled"));

        let changes_closed = PrTracking {
            number: Some(8),
            state: "CLOSED".to_string(),
            review_status: "changes_requested".to_string(),
            review_provider: "codex".to_string(),
            ..PrTracking::default()
        };
        let reasons = evaluate_pr_gate(&changes_closed, &both);
        assert_eq!(reasons.len(), 2);
        assert!(reasons[0].contains("requested changes"));
        assert!(reasons[1].contains("CLOSED"));

        let approved_open = PrTracking {
            state: "OPEN".to_string(),
            review_status: "approved".to_string(),
            ..PrTracking::default()
        };
        assert!(evaluate_pr_gate(&approved_open, &review_only).is_empty());
        assert_eq!(evaluate_pr_gate(&approved_open, &merge_only).len(), 1);

        let approved_merged = PrTracking {
            state: "MERGED".to_string(),
            review_status: "approved".to_string(),
            ..PrTracking::default()
        };
        assert!(evaluate_pr_gate(&approved_merged, &both).is_empty());
        assert!(evaluate_pr_gate(&approved_merged, &merge_only).is_empty());
    }

    #[test]
    fn backward_compatible_serde_defaults() {
        let legacy: PrTracking =
            serde_json::from_str(r#"{"url":"https://github.com/o/r/pull/3","state":"OPEN"}"#)
                .unwrap();
        assert_eq!(legacy.url, "https://github.com/o/r/pull/3");
        assert_eq!(legacy.state, "OPEN");
        assert_eq!(legacy.number, None);
        assert_eq!(legacy.repo, "");
        assert_eq!(legacy.review_status, "");
        assert_eq!(legacy.review_provider, "");
        assert_eq!(legacy.review_task_id, "");
        assert!(!legacy.auto_merge_enabled);
        assert_eq!(legacy.updated_at, 0.0);

        let empty: PrTracking = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, PrTracking::default());

        let cfg_empty: PrGateConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg_empty, PrGateConfig::default());

        let cfg_partial: PrGateConfig =
            serde_json::from_str(r#"{"require_peer_review":true}"#).unwrap();
        assert!(cfg_partial.require_peer_review);
        assert!(!cfg_partial.require_pr_merged);
    }

    #[test]
    fn unicode_truncation_safety() {
        let long_provider = "코덱스리뷰어".repeat(20);
        let mut pr = PrTracking::default();
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewStarted {
                provider: long_provider,
                model: None,
                task_id: None,
            },
        );
        assert_eq!(pr.review_provider.chars().count(), MAX_PROVIDER_CHARS);

        let long_url = format!("https://github.com/o/r/pull/42?note={}", "한글".repeat(300));
        let ev = detect_pr_or_review_tool_call(
            "pull_request_create",
            &json!({"url": long_url}),
            None,
            false,
        )
        .unwrap();
        if let PrToolEvent::PrCreated { url: Some(u) } = ev {
            assert_eq!(u.chars().count(), MAX_URL_CHARS);
            assert_eq!(parse_pr_number(&u), Some(42));
        } else {
            panic!("expected PrCreated with url");
        }
    }

    #[test]
    fn detect_mcp_aliases_tool_call_and_envelopes() {
        let structured = json!({
            "structuredContent": {
                "url": "https://github.com/jclee941/agentworkflow/pull/91"
            }
        });
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp__t3_code__pull_request_create",
                &json!({"title": "PR"}),
                Some(&structured),
                false,
            ),
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/jclee941/agentworkflow/pull/91".to_string()),
            })
        );

        let text_env = json!({
            "content": [{"type": "text", "text": "Opened https://github.com/jclee941/agentworkflow/pull/92"}]
        });
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_tool_call",
                &json!({"name": "pull_request_create", "arguments": "{\"title\":\"PR\"}"}),
                Some(&text_env),
                false,
            ),
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/jclee941/agentworkflow/pull/92".to_string()),
            })
        );

        let review_env = json!({
            "content": [{"type": "text", "text": "{\"taskId\":\"rev-9\",\"reviewStatus\":\"approved\",\"provider\":\"codex\"}"}]
        });
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp__t3_code__task_status",
                &json!({"taskId": "rev-9"}),
                Some(&review_env),
                false,
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: "codex".to_string(),
                model: None,
                task_id: Some("rev-9".to_string()),
                status: "approved".to_string(),
            })
        );

        // Nested tool_call -> tool_call rejected safely.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "mcp_t3-code_tool_call",
                &json!({"name": "mcp__t3_code__tool_call", "arguments": {}}),
                None,
                false,
            ),
            None
        );
    }

    #[test]
    fn detect_deepseek_driver_kind_and_model_tracking() {
        let started = detect_pr_or_review_tool_call(
            "mcp_t3-code_delegate_task",
            &json!({
                "role": "review",
                "target": {
                    "driverKind": "opencode",
                    "model": "opencode-go/deepseek-v4-pro"
                }
            }),
            Some(&json!({"taskId": "rev-ds-1"})),
            false,
        )
        .unwrap();
        assert_eq!(
            started,
            PrToolEvent::PeerReviewStarted {
                provider: "opencode".to_string(),
                model: Some("opencode-go/deepseek-v4-pro".to_string()),
                task_id: Some("rev-ds-1".to_string()),
            }
        );

        // Model-prefix inference when driverKind/providerInstanceId are omitted.
        let inferred = detect_pr_or_review_tool_call(
            "delegate_task",
            &json!({
                "role": "review",
                "target": {"model": "opencode/deepseek-v4.1-flash"}
            }),
            Some(&json!({"taskId": "rev-ds-2"})),
            false,
        )
        .unwrap();
        assert_eq!(
            inferred,
            PrToolEvent::PeerReviewStarted {
                provider: "opencode".to_string(),
                model: Some("opencode/deepseek-v4.1-flash".to_string()),
                task_id: Some("rev-ds-2".to_string()),
            }
        );

        let mut pr = PrTracking::default();
        apply_pr_event(&mut pr, &started);
        assert_eq!(pr.review_provider, "opencode");
        assert_eq!(pr.review_model, "opencode-go/deepseek-v4-pro");
        assert_eq!(pr.review_task_id, "rev-ds-1");

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: String::new(),
                model: None,
                task_id: Some("rev-ds-1".to_string()),
                status: "approved".to_string(),
            },
        );
        assert_eq!(pr.review_status, "approved");
        assert_eq!(pr.review_provider, "opencode");
        assert_eq!(pr.review_model, "opencode-go/deepseek-v4-pro");

        apply_pr_event(&mut pr, &PrToolEvent::PrCreated { url: None });
        assert_eq!(pr.review_model, "");

        // Empty providerInstanceId must NOT shadow driverKind or model inference.
        let non_shadowed = detect_pr_or_review_tool_call(
            "delegate_task",
            &json!({
                "role": "review",
                "target": {
                    "providerInstanceId": "",
                    "driverKind": "opencode",
                    "model": "   "
                }
            }),
            Some(&json!({"taskId": "rev-ds-3", "model": "opencode-go/deepseek-v4-pro"})),
            false,
        )
        .unwrap();
        assert_eq!(
            non_shadowed,
            PrToolEvent::PeerReviewStarted {
                provider: "opencode".to_string(),
                model: Some("opencode-go/deepseek-v4-pro".to_string()),
                task_id: Some("rev-ds-3".to_string()),
            }
        );

        // Provider switch without model or status=none clears stale review_model.
        apply_pr_event(&mut pr, &non_shadowed);
        assert_eq!(pr.review_model, "opencode-go/deepseek-v4-pro");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "antigravity".to_string(),
                model: None,
                task_id: Some("rev-ds-3".to_string()),
                status: "approved".to_string(),
            },
        );
        assert_eq!(pr.review_provider, "antigravity");
        assert_eq!(pr.review_model, "");

        apply_pr_event(&mut pr, &non_shadowed);
        assert_eq!(pr.review_model, "opencode-go/deepseek-v4-pro");
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PeerReviewCompleted {
                provider: "opencode".to_string(),
                model: None,
                task_id: Some("rev-ds-3".to_string()),
                status: "none".to_string(),
            },
        );
        assert_eq!(pr.review_model, "");

        // web2api/* prefix infers opencode provider for subagent PR reviews.
        let web2api_ev = detect_pr_or_review_tool_call(
            "delegate_task",
            &json!({
                "role": "review",
                "target": {"model": "web2api/gemini-4-neon"}
            }),
            Some(&json!({"taskId": "rev-w2a-1"})),
            false,
        )
        .unwrap();
        assert_eq!(
            web2api_ev,
            PrToolEvent::PeerReviewStarted {
                provider: "opencode".to_string(),
                model: Some("web2api/gemini-4-neon".to_string()),
                task_id: Some("rev-w2a-1".to_string()),
            }
        );
    }
}
