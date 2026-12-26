//! Rich PR lifecycle and cross-provider peer-review gate tracking.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::github::{
    extract_closes_refs, extract_json_value_from_text, extract_milestone_from_obj,
    merge_milestone_pair, parse_milestone_value,
};
use crate::hooks::final_clause_safe_and_segments;
use crate::state::{now_secs, truncate_chars};

const MAX_URL_CHARS: usize = 512;
const MAX_PROVIDER_CHARS: usize = 64;
const MAX_MODEL_CHARS: usize = 128;
const MAX_REPO_CHARS: usize = 160;
const MAX_TASK_ID_CHARS: usize = 128;
const MAX_MILESTONE_CHARS: usize = 128;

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
    "invoke_subagent",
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
    #[serde(default)]
    pub milestone: String,
    #[serde(default)]
    pub milestone_number: Option<u64>,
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
    PrLinked {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PrObserved {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
        state: Option<String>,
        milestone_number: Option<u64>,
        milestone_title: Option<String>,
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
    PrClosed {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PrMilestoneSet {
        number: Option<u64>,
        repo: Option<String>,
        milestone_number: Option<u64>,
        milestone_title: Option<String>,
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

fn extract_pr_number_field(obj: &Value) -> Option<u64> {
    for key in ["number", "pr_number", "prNumber"] {
        if let Some(val) = obj.get(key) {
            if let Some(n) = val.as_u64().filter(|&n| n >= 1) {
                return Some(n);
            }
            if let Some(s) = val.as_str() {
                if let Ok(n) = s.trim().parse::<u64>() {
                    if n >= 1 {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn extract_repo_field(obj: &Value) -> Option<String> {
    for key in ["repo", "repository", "full_name", "nameWithOwner", "name_with_owner"] {
        if let Some(val) = obj.get(key) {
            if let Some(s) = val.as_str() {
                if let Some(norm) = normalize_repo(s) {
                    return Some(norm);
                }
            } else if let Some(sub) = val.as_object() {
                for sub_key in ["full_name", "nameWithOwner", "name_with_owner"] {
                    if let Some(s) = sub.get(sub_key).and_then(|v| v.as_str()) {
                        if let Some(norm) = normalize_repo(s) {
                            return Some(norm);
                        }
                    }
                }
            }
        }
    }
    if let (Some(owner), Some(repo)) = (
        obj.get("owner").and_then(|v| v.as_str()),
        obj.get("repo").and_then(|v| v.as_str()),
    ) {
        if !owner.trim().is_empty() && !repo.trim().is_empty() && !repo.contains('/') {
            return normalize_repo(&format!("{}/{}", owner.trim(), repo.trim()));
        }
    }
    None
}

fn extract_link_pr_url(obj: &Value) -> Option<String> {
    for key in [
        "url",
        "pullRequestUrl",
        "pull_request_url",
        "prUrl",
        "pr_url",
        "html_url",
        "htmlUrl",
    ] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if is_pr_url(trimmed) {
                return Some(truncate_chars(trimmed, MAX_URL_CHARS));
            }
        }
    }
    if let Some(arr) = obj.get("urls").and_then(|v| v.as_array()) {
        for item in arr.iter().rev() {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if is_pr_url(trimmed) {
                    return Some(truncate_chars(trimmed, MAX_URL_CHARS));
                }
            } else if item.is_object() {
                if let Some(u) = extract_link_pr_url(item) {
                    return Some(u);
                }
            }
        }
    }
    None
}

fn looks_like_shell_wrapper(map: &serde_json::Map<String, Value>) -> bool {
    map.contains_key("exit_code")
        || map.contains_key("returncode")
        || map.contains_key("exitCode")
        || map.contains_key("output")
        || map.contains_key("stdout")
        || map.contains_key("content")
        || map.contains_key("structuredContent")
        || map.contains_key("structured_content")
}

fn extract_json_object_from_response_inner(val: &Value, depth: u8) -> Option<Value> {
    if depth > 3 {
        return None;
    }
    match val {
        Value::String(text) => extract_json_value_from_text(text).filter(|v| v.is_object()),
        Value::Object(map) => {
            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = map.get(key) {
                    if let Some(obj) = extract_json_object_from_response_inner(child, depth + 1) {
                        return Some(obj);
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(obj) =
                            extract_json_object_from_response_inner(text_val, depth + 1)
                        {
                            return Some(obj);
                        }
                    }
                }
            }
            for key in ["output", "stdout", "result", "text", "message"] {
                if let Some(child) = map.get(key) {
                    if let Some(obj) = extract_json_object_from_response_inner(child, depth + 1) {
                        return Some(obj);
                    }
                }
            }
            if !looks_like_shell_wrapper(map) {
                return Some(val.clone());
            }
            None
        }
        _ => None,
    }
}

fn parse_gh_pr_view(
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
) -> Vec<PrToolEvent> {
    let mut arg_number: Option<u64> = None;
    let mut arg_url: Option<String> = None;
    let mut saw_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return Vec::new();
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
        if matches!(t, "--json" | "--jq" | "-q" | "--template" | "-t") {
            i += 2;
            continue;
        }
        if !saw_positional && !t.starts_with('-') {
            saw_positional = true;
            if t.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = t.parse::<u64>() {
                    if n >= 1 {
                        arg_number = Some(n);
                    }
                }
            } else if is_pr_url(t) {
                let clean = truncate_chars(t, MAX_URL_CHARS);
                arg_number = parse_pr_number(&clean);
                if repo.is_none() {
                    repo = parse_pr_repo(&clean);
                }
                arg_url = Some(clean);
            }
        }
        i += 1;
    }

    let Some(obj) = response.and_then(|r| extract_json_object_from_response_inner(r, 0)) else {
        return Vec::new();
    };
    let url = extract_optional_url(&obj)
        .filter(|u| is_pr_url(u))
        .or(arg_url);
    let number = extract_pr_number_field(&obj)
        .or_else(|| url.as_deref().and_then(parse_pr_number))
        .or(arg_number);
    let eff_repo = url
        .as_deref()
        .and_then(parse_pr_repo)
        .or_else(|| extract_repo_field(&obj))
        .or(repo);
    let state = obj
        .get("state")
        .and_then(|v| v.as_str())
        .and_then(parse_pr_state)
        .map(str::to_string);
    let (milestone_number, milestone_title) = extract_milestone_from_obj(&obj);

    if number.is_none()
        && url.is_none()
        && state.is_none()
        && milestone_number.is_none()
        && milestone_title.is_none()
    {
        return Vec::new();
    }

    vec![PrToolEvent::PrObserved {
        number,
        url,
        repo: eff_repo,
        state,
        milestone_number,
        milestone_title,
    }]
}

fn unwrap_command_subst_assignment(segment: &str) -> Option<String> {
    let trimmed = segment.trim();
    let eq_pos = trimmed.find('=')?;
    let var_name = &trimmed[..eq_pos];
    if var_name.is_empty()
        || !var_name
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()))
    {
        return None;
    }
    let mut rhs = trimmed[eq_pos + 1..].trim();
    if rhs.starts_with("\"$(") && rhs.ends_with(")\"") && rhs.len() >= 5 {
        rhs = &rhs[1..rhs.len() - 1];
    }
    if !rhs.starts_with("$(") {
        return None;
    }

    let chars: Vec<char> = rhs.chars().collect();
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut close_char_idx: Option<usize> = None;
    let mut i = 2usize;

    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            i += 1;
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
        if !in_single && !in_double {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    close_char_idx = Some(i);
                    break;
                }
            }
        }
        i += 1;
    }

    let close_idx = close_char_idx?;
    let trailing: String = chars[close_idx + 1..].iter().collect();
    if !trailing.trim().is_empty() {
        return None;
    }
    let inner: String = chars[2..close_idx].iter().collect();
    let inner_trimmed = inner.trim();
    if inner_trimmed.is_empty() {
        return None;
    }
    Some(inner_trimmed.to_string())
}

fn detect_gh_pr_segment(segment: &str, response: Option<&Value>) -> Vec<PrToolEvent> {
    if let Some(inner) = unwrap_command_subst_assignment(segment) {
        let Some(inner_segs) = final_clause_safe_and_segments(&inner) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for inner_seg in inner_segs {
            let evs = detect_gh_pr_segment_direct(&inner_seg, response, true);
            out.extend(evs);
        }
        return out;
    }
    detect_gh_pr_segment_direct(segment, response, false)
}

fn detect_gh_pr_segment_direct(
    segment: &str,
    response: Option<&Value>,
    create_only: bool,
) -> Vec<PrToolEvent> {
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
        return Vec::new();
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
        return Vec::new();
    }
    let Some(subcmd) = raw_tokens.get(idx + 1).map(|t| t.text.as_str()) else {
        return Vec::new();
    };
    let args = &raw_tokens[idx + 2..];

    if create_only && subcmd != "create" {
        return Vec::new();
    }

    match subcmd {
        "create" => parse_gh_pr_create(args, global_repo, response),
        "merge" => parse_gh_pr_merge(args, global_repo).into_iter().collect(),
        "edit" => parse_gh_pr_edit(args, global_repo),
        "close" => parse_gh_pr_close(args, global_repo).into_iter().collect(),
        "view" => parse_gh_pr_view(args, global_repo, response),
        _ => Vec::new(),
    }
}

fn parse_gh_pr_create(
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
) -> Vec<PrToolEvent> {
    let mut url: Option<String> = None;
    let mut milestone_number: Option<u64> = None;
    let mut milestone_title: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return Vec::new();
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
        if t == "--milestone" || t == "-m" {
            if let Some(val) = args.get(i + 1) {
                let (m_num, m_title) = parse_milestone_value(&val.text);
                if m_num.is_some() || m_title.is_some() {
                    milestone_number = m_num;
                    milestone_title = m_title;
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--milestone=") {
            let (m_num, m_title) = parse_milestone_value(val);
            if m_num.is_some() || m_title.is_some() {
                milestone_number = m_num;
                milestone_title = m_title;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-m").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            let (m_num, m_title) = parse_milestone_value(val);
            if m_num.is_some() || m_title.is_some() {
                milestone_number = m_num;
                milestone_title = m_title;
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
                | "--project"
                | "-p"
                | "--template"
                | "-T"
        ) {
            i += 2;
            continue;
        }
        if !t.starts_with('-') && url.is_none() && is_pr_url(t) {
            url = Some(truncate_chars(t, MAX_URL_CHARS));
        }
        i += 1;
    }
    if url.is_none() {
        url = extract_pr_url_from_response(response);
    }
    let mut events = vec![PrToolEvent::PrCreated { url: url.clone() }];
    if milestone_number.is_some() || milestone_title.is_some() {
        let number = url.as_deref().and_then(parse_pr_number);
        let eff_repo = repo.or_else(|| url.as_deref().and_then(parse_pr_repo));
        events.push(PrToolEvent::PrMilestoneSet {
            number,
            repo: eff_repo,
            milestone_number,
            milestone_title,
        });
    }
    events
}

fn parse_gh_pr_edit(args: &[ShellToken], mut repo: Option<String>) -> Vec<PrToolEvent> {
    let mut number: Option<u64> = None;
    let mut milestone_number: Option<u64> = None;
    let mut milestone_title: Option<String> = None;
    let mut saw_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return Vec::new();
        }
        if t == "--milestone" || t == "-m" {
            if let Some(val) = args.get(i + 1) {
                let (m_num, m_title) = parse_milestone_value(&val.text);
                if m_num.is_some() || m_title.is_some() {
                    milestone_number = m_num;
                    milestone_title = m_title;
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--milestone=") {
            let (m_num, m_title) = parse_milestone_value(val);
            if m_num.is_some() || m_title.is_some() {
                milestone_number = m_num;
                milestone_title = m_title;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-m").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            let (m_num, m_title) = parse_milestone_value(val);
            if m_num.is_some() || m_title.is_some() {
                milestone_number = m_num;
                milestone_title = m_title;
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
            "--title"
                | "-t"
                | "--body"
                | "-b"
                | "--body-file"
                | "-F"
                | "--base"
                | "-B"
                | "--add-assignee"
                | "--remove-assignee"
                | "--add-label"
                | "--remove-label"
                | "--add-project"
                | "--remove-project"
                | "--add-reviewer"
                | "--remove-reviewer"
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
            }
        }
        i += 1;
    }
    if milestone_number.is_some() || milestone_title.is_some() {
        vec![PrToolEvent::PrMilestoneSet {
            number,
            repo,
            milestone_number,
            milestone_title,
        }]
    } else {
        Vec::new()
    }
}

fn parse_gh_pr_close(args: &[ShellToken], mut repo: Option<String>) -> Option<PrToolEvent> {
    let mut number: Option<u64> = None;
    let mut url: Option<String> = None;
    let mut saw_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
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
        if matches!(t, "--comment" | "-c") {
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
    Some(PrToolEvent::PrClosed { number, url, repo })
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

fn extract_pr_url_from_response_inner(val: &Value, depth: u8) -> Option<String> {
    if depth > 3 {
        return None;
    }
    match val {
        Value::String(text) => {
            if let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(text) {
                if let Some(u) = extract_pr_url_from_response_inner(&obj, depth + 1) {
                    return Some(u);
                }
            }
            extract_first_pr_url_from_text(text)
        }
        Value::Object(_) => {
            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = val.get(key) {
                    if let Some(u) = extract_pr_url_from_response_inner(child, depth + 1) {
                        return Some(u);
                    }
                }
            }
            if let Some(items) = val.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(u) = extract_pr_url_from_response_inner(text_val, depth + 1) {
                            return Some(u);
                        }
                    }
                }
            }
            if let Some(u) = extract_optional_url(val) {
                return Some(u);
            }
            for key in ["output", "stdout", "result", "text", "message"] {
                if let Some(child) = val.get(key) {
                    if let Some(u) = extract_pr_url_from_response_inner(child, depth + 1) {
                        return Some(u);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_pr_url_from_response(response: Option<&Value>) -> Option<String> {
    extract_pr_url_from_response_inner(response?, 0)
}

fn extract_verdict_from_value(val: &Value, depth: u8) -> Option<bool> {
    if depth > 3 {
        return None;
    }
    match val {
        Value::String(s) => {
            if let Ok(nested @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                if let Some(v) = extract_verdict_from_value(&nested, depth + 1) {
                    return Some(v);
                }
            }
            crate::swarm::find_last_verdict(s)
        }
        Value::Object(map) => {
            for key in ["structuredContent", "structured_content"] {
                if let Some(child) = map.get(key) {
                    if let Some(v) = extract_verdict_from_value(child, depth + 1) {
                        return Some(v);
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(v) = extract_verdict_from_value(text_val, depth + 1) {
                            return Some(v);
                        }
                    }
                }
            }
            for key in [
                "summary",
                "output",
                "result",
                "response",
                "reply",
                "finalResponse",
                "final_response",
                "text",
                "message",
            ] {
                if let Some(child) = map.get(key) {
                    if let Some(v) = extract_verdict_from_value(child, depth + 1) {
                        return Some(v);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn contains_ascii_prefix_word(lower: &str, keyword: &str) -> bool {
    let bytes = lower.as_bytes();
    let kbytes = keyword.as_bytes();
    if kbytes.is_empty() || bytes.len() < kbytes.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(keyword) {
        let idx = start + rel;
        let left_ok =
            idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        if left_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn contains_review_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["review", "verif", "audit"]
        .iter()
        .any(|kw| contains_ascii_prefix_word(&lower, kw))
        || ["리뷰", "검증", "감사"].iter().any(|kw| text.contains(kw))
}

fn prompt_starts_with_impl_verb(prompt_lower: &str, prompt_raw: &str) -> bool {
    let stripped_l = prompt_lower
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '_' | '-' | '>' | ' ' | '\t'))
        .trim_start();
    let ascii_impl = [
        "implement ",
        "add ",
        "fix ",
        "update ",
        "refactor ",
        "create ",
        "write ",
        "build ",
        "edit ",
        "modify ",
        "delete ",
        "remove ",
        "migrate ",
        "port ",
        "wire ",
    ];
    if ascii_impl.iter().any(|p| stripped_l.starts_with(p)) {
        return true;
    }
    let stripped_raw = prompt_raw
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '_' | '-' | '>' | ' ' | '\t'))
        .trim_start();
    ["구현", "수정", "추가", "작성", "리팩터", "리팩토", "생성"]
        .iter()
        .any(|p| stripped_raw.starts_with(p))
}

fn is_explicit_non_review_role(role: &str) -> bool {
    let lower = role.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|w| {
            matches!(
                w,
                "implementation"
                    | "impl"
                    | "coder"
                    | "developer"
                    | "author"
                    | "writer"
                    | "builder"
                    | "test"
                    | "tester"
                    | "fix"
                    | "fixer"
                    | "refactor"
                    | "general"
                    | "ops"
            )
        })
}

fn is_subagent_review_invocation(args: &Value) -> bool {
    let role = ["Role", "role"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .unwrap_or("");
    if !role.is_empty() {
        if contains_review_keyword(role) {
            return true;
        }
        if is_explicit_non_review_role(role) {
            return false;
        }
    }

    let prompt = ["Prompt", "prompt"]
        .iter()
        .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return false;
    }
    let prompt_lower = prompt.to_ascii_lowercase();

    let first_line_raw = prompt
        .lines()
        .next()
        .unwrap_or("")
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '_' | '-' | '>' | ' ' | '\t'))
        .trim_start();
    let mut opening_l = prompt_lower
        .lines()
        .next()
        .unwrap_or("")
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '_' | '-' | '>' | ' ' | '\t'))
        .trim_start();

    if first_line_raw.starts_with('[') {
        if let Some(close) = first_line_raw.find(']') {
            let tag = &first_line_raw[1..close];
            if contains_review_keyword(tag) {
                return true;
            }
        }
    }
    if opening_l.starts_with('[') {
        if let Some(close) = opening_l.find(']') {
            opening_l = opening_l[close + 1..].trim_start();
        }
    }
    for prefix in [
        "please ",
        "you are a ",
        "you are the ",
        "you are an ",
        "act as a ",
        "act as the ",
        "act as an ",
        "perform a ",
        "perform an ",
        "run a ",
        "run an ",
        "do a ",
        "conduct a ",
        "conduct an ",
    ] {
        if let Some(rest) = opening_l.strip_prefix(prefix) {
            opening_l = rest.trim_start();
            break;
        }
    }

    let starts_with_review_ascii = [
        "review",
        "code review",
        "peer review",
        "pr review",
        "diff review",
        "audit",
        "security audit",
        "verif",
        "read-only review",
        "readonly review",
        "read-only verif",
        "readonly verif",
        "read-only audit",
        "readonly audit",
    ]
    .iter()
    .any(|kw| opening_l.starts_with(kw));
    if starts_with_review_ascii {
        return true;
    }

    let starts_with_review_ko = [
        "리뷰",
        "코드 리뷰",
        "코드리뷰",
        "pr 리뷰",
        "diff 리뷰",
        "검증",
        "감사",
        "보안 감사",
        "읽기 전용 리뷰",
        "읽기 전용 검증",
        "읽기 전용 감사",
    ]
    .iter()
    .any(|kw| first_line_raw.starts_with(kw) || opening_l.starts_with(kw));
    if starts_with_review_ko {
        return true;
    }

    let has_readonly = [
        "read-only",
        "readonly",
        "read only",
        "do not edit",
        "do not modify",
        "don't edit",
        "don't modify",
    ]
    .iter()
    .any(|m| prompt_lower.contains(m))
        || ["읽기 전용", "읽기전용", "수정하지 말", "수정 금지"]
            .iter()
            .any(|m| prompt.contains(m));

    let has_verdict_req = contains_ascii_prefix_word(&prompt_lower, "verdict:");
    let has_review_kw = contains_review_keyword(prompt);

    let impl_lead = prompt_starts_with_impl_verb(&prompt_lower, prompt);
    if has_readonly && (has_review_kw || has_verdict_req) && !impl_lead {
        return true;
    }
    if has_verdict_req && has_review_kw && !impl_lead {
        return true;
    }
    false
}

fn extract_subagent_task_id_from_obj(val: &Value) -> Option<String> {
    ["conversationId", "conversation_id", "taskId", "task_id", "id"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_TASK_ID_CHARS))
        .or_else(|| {
            val.get("output")
                .and_then(parse_json_object_value)
                .and_then(|obj| extract_subagent_task_id_from_obj(&obj))
        })
}

fn parse_gh_pr_create_preflight(
    args: &[ShellToken],
    mut repo: Option<String>,
) -> Option<(Option<String>, Vec<u64>)> {
    let mut body: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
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
        if t == "--body" || t == "-b" {
            if let Some(val) = args.get(i + 1) {
                body = Some(val.text.clone());
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--body=") {
            body = Some(val.to_string());
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-b").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            body = Some(val.to_string());
            i += 1;
            continue;
        }
        if matches!(
            t,
            "--title"
                | "-t"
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
                | "--project"
                | "-p"
                | "--milestone"
                | "-m"
                | "--template"
                | "-T"
                | "--url"
        ) {
            i += 2;
            continue;
        }
        i += 1;
    }
    let closes = body
        .as_deref()
        .map(extract_closes_refs)
        .unwrap_or_default();
    Some((repo, closes))
}

fn detect_gh_pr_create_segment_direct(segment: &str) -> Option<(Option<String>, Vec<u64>)> {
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
    if raw_tokens.get(idx + 1).map(|t| t.text.as_str()) != Some("create") {
        return None;
    }
    parse_gh_pr_create_preflight(&raw_tokens[idx + 2..], global_repo)
}

fn detect_gh_pr_create_segment(segment: &str) -> Option<(Option<String>, Vec<u64>)> {
    if let Some(inner) = unwrap_command_subst_assignment(segment) {
        let inner_segs = final_clause_safe_and_segments(&inner)?;
        for inner_seg in inner_segs {
            if let Some(found) = detect_gh_pr_create_segment_direct(&inner_seg) {
                return Some(found);
            }
        }
        return None;
    }
    detect_gh_pr_create_segment_direct(segment)
}

/// Detect an upcoming PR creation call (`pull_request_create`, `tool_call(pull_request_create)`,
/// or `gh pr create` shell command) before execution, returning `(repo_opt, closes_issue_refs)`.
pub fn detect_pr_create_call(tool_name: &str, args: &Value) -> Option<(Option<String>, Vec<u64>)> {
    let norm = normalize_tool_name(tool_name);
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
        return detect_pr_create_call(inner_name, &parsed_inner_args);
    }

    if norm == "pull_request_create" {
        let repo = extract_repo_field(args)
            .or_else(|| extract_optional_url(args).as_deref().and_then(parse_pr_repo));
        let body = ["body", "description", "pr_body", "prBody"]
            .iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()));
        let closes = body.map(extract_closes_refs).unwrap_or_default();
        return Some((repo, closes));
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
        for clause in crate::hooks::split_top_level_clauses(cmd) {
            for seg in crate::hooks::split_clause_subcommands(&clause) {
                if let Some(found) = detect_gh_pr_create_segment(&seg) {
                    return Some(found);
                }
            }
        }
    }

    None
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

/// Detect all PR lifecycle, milestone, or cross-provider peer-review events from a completed tool call.
/// Returns an empty vector on failed tool calls (`has_error == true`), malformed args, or unrelated commands.
pub fn detect_pr_or_review_tool_events(
    tool_name: &str,
    args: &Value,
    response: Option<&Value>,
    has_error: bool,
) -> Vec<PrToolEvent> {
    if has_error {
        return Vec::new();
    }
    let norm = normalize_tool_name(tool_name);

    // Unwrap Antigravity deferred MCP wrapper (`mcp_t3-code_tool_call` / `tool_call`).
    if norm == "tool_call" {
        let Some(inner_name) = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Vec::new();
        };
        if normalize_tool_name(inner_name) == "tool_call" {
            return Vec::new();
        }
        let parsed_inner_args = match args.get("arguments") {
            Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
                Ok(v) => v,
                Err(_) => return Vec::new(),
            },
            Some(v @ Value::Object(_)) => v.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        return detect_pr_or_review_tool_events(inner_name, &parsed_inner_args, response, false);
    }

    if is_shell_tool(&norm) {
        let cmd = ["CommandLine", "command", "cmd"]
            .iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty() {
            return Vec::new();
        }
        let Some(segments) = crate::swarm::errexit_safe_and_segments(cmd) else {
            return Vec::new();
        };
        let mut events: Vec<PrToolEvent> = Vec::new();
        for seg in segments {
            events.extend(detect_gh_pr_segment(&seg, response));
        }
        return events;
    }

    let resp_obj = parse_response_obj(response);

    match norm.as_str() {
        "pull_request_create" => {
            let url = resp_obj
                .as_ref()
                .and_then(extract_optional_url)
                .or_else(|| extract_pr_url_from_response(response))
                .or_else(|| extract_optional_url(args));
            let mut events = vec![PrToolEvent::PrCreated { url: url.clone() }];
            let r_ms = resp_obj
                .as_ref()
                .map(extract_milestone_from_obj)
                .unwrap_or((None, None));
            let a_ms = extract_milestone_from_obj(args);
            let (ms_num, ms_title) = merge_milestone_pair(r_ms, a_ms);
            if ms_num.is_some() || ms_title.is_some() {
                let number = url
                    .as_deref()
                    .and_then(parse_pr_number)
                    .or_else(|| resp_obj.as_ref().and_then(extract_pr_number_field))
                    .or_else(|| extract_pr_number_field(args));
                let repo = url
                    .as_deref()
                    .and_then(parse_pr_repo)
                    .or_else(|| resp_obj.as_ref().and_then(extract_repo_field))
                    .or_else(|| extract_repo_field(args));
                events.push(PrToolEvent::PrMilestoneSet {
                    number,
                    repo,
                    milestone_number: ms_num,
                    milestone_title: ms_title,
                });
            }
            events
        }
        "link_pull_request" | "link_pull_requests" | "watch_pull_request" => {
            let url = resp_obj
                .as_ref()
                .and_then(extract_link_pr_url)
                .or_else(|| extract_link_pr_url(args))
                .or_else(|| extract_pr_url_from_response(response));
            let number = url
                .as_deref()
                .and_then(parse_pr_number)
                .or_else(|| resp_obj.as_ref().and_then(extract_pr_number_field))
                .or_else(|| extract_pr_number_field(args));
            let repo = url
                .as_deref()
                .and_then(parse_pr_repo)
                .or_else(|| resp_obj.as_ref().and_then(extract_repo_field))
                .or_else(|| extract_repo_field(args));
            if url.is_none() && number.is_none() {
                return Vec::new();
            }
            vec![PrToolEvent::PrLinked { number, url, repo }]
        }
        "delegate_task" => {
            let role = args
                .get("role")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !role.eq_ignore_ascii_case("review") {
                return Vec::new();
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
            vec![PrToolEvent::PeerReviewStarted {
                provider,
                model: (!model.is_empty()).then_some(model),
                task_id,
            }]
        }
        "invoke_subagent" => {
            if !is_subagent_review_invocation(args) {
                return Vec::new();
            }
            let model = ["Model", "model"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"))
                .map(|s| truncate_chars(s, MAX_MODEL_CHARS));
            let task_id = resp_obj
                .as_ref()
                .and_then(extract_subagent_task_id_from_obj)
                .or_else(|| response.and_then(extract_subagent_task_id_from_obj));
            let mut events = vec![PrToolEvent::PeerReviewStarted {
                provider: "gemini".to_string(),
                model: model.clone(),
                task_id: task_id.clone(),
            }];
            if let Some(passed) = response.and_then(|r| extract_verdict_from_value(r, 0)) {
                let status = if passed {
                    "approved"
                } else {
                    "changes_requested"
                };
                events.push(PrToolEvent::PeerReviewCompleted {
                    provider: "gemini".to_string(),
                    model,
                    task_id,
                    status: status.to_string(),
                });
            }
            events
        }
        "task_status" => {
            let role = args
                .get("role")
                .and_then(|v| v.as_str())
                .or_else(|| resp_obj.as_ref().and_then(|r| r.get("role")).and_then(|v| v.as_str()));
            if let Some(role_str) = role {
                let trimmed = role_str.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("review") {
                    return Vec::new();
                }
            }
            let status_keys = ["reviewStatus", "review_status", "verdict", "status"];
            let direct_status = resp_obj
                .as_ref()
                .and_then(|r| {
                    status_keys
                        .iter()
                        .filter_map(|k| r.get(*k).and_then(|v| v.as_str()))
                        .filter_map(parse_review_status)
                        .find(|s| matches!(*s, "approved" | "changes_requested"))
                })
                .or_else(|| {
                    status_keys
                        .iter()
                        .filter_map(|k| args.get(*k).and_then(|v| v.as_str()))
                        .filter_map(parse_review_status)
                        .find(|s| matches!(*s, "approved" | "changes_requested"))
                });

            let status = if let Some(s) = direct_status {
                s
            } else {
                let is_finished = resp_obj.as_ref().map_or(false, |r| {
                    let ws_done = r
                        .get("workState")
                        .or_else(|| r.get("work_state"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().eq_ignore_ascii_case("result_available"))
                        .unwrap_or(false);
                    let st_done = r
                        .get("status")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().eq_ignore_ascii_case("completed"))
                        .unwrap_or(false);
                    ws_done || st_done
                });
                if !is_finished {
                    return Vec::new();
                }
                let verdict = resp_obj.as_ref().and_then(|r| {
                    ["summary", "output", "result"]
                        .iter()
                        .filter_map(|k| r.get(*k))
                        .find_map(|v| extract_verdict_from_value(v, 0))
                });
                match verdict {
                    Some(true) => "approved",
                    Some(false) => "changes_requested",
                    None => return Vec::new(),
                }
            };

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
            vec![PrToolEvent::PeerReviewCompleted {
                provider,
                model: (!model.is_empty()).then_some(model),
                task_id,
                status: status.to_string(),
            }]
        }
        _ => Vec::new(),
    }
}

/// Detect a PR lifecycle or cross-provider peer-review event from a completed tool call.
/// Delegates to `detect_pr_or_review_tool_events`, preferring primary lifecycle/review events
/// over trailing `PrMilestoneSet` when both occur in one command.
pub fn detect_pr_or_review_tool_call(
    tool_name: &str,
    args: &Value,
    response: Option<&Value>,
    has_error: bool,
) -> Option<PrToolEvent> {
    let events = detect_pr_or_review_tool_events(tool_name, args, response, has_error);
    if events.is_empty() {
        return None;
    }
    if let Some(primary) = events
        .iter()
        .rev()
        .find(|ev| !matches!(ev, PrToolEvent::PrMilestoneSet { .. }))
    {
        return Some(primary.clone());
    }
    events.into_iter().last()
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
            pr.milestone.clear();
            pr.milestone_number = None;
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
        PrToolEvent::PrLinked { number, url, repo } => {
            if target_conflicts(pr, *number, url.as_deref(), repo.as_deref()) {
                pr.url.clear();
                pr.number = None;
                pr.repo.clear();
                pr.state = "OPEN".to_string();
                pr.auto_merge_enabled = false;
                pr.review_status.clear();
                pr.review_provider.clear();
                pr.review_model.clear();
                pr.review_task_id.clear();
                pr.milestone.clear();
                pr.milestone_number = None;
                backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
            } else {
                backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
                if pr.state.trim().is_empty() {
                    pr.state = "OPEN".to_string();
                }
            }
            pr.updated_at = now_secs();
        }
        PrToolEvent::PrObserved {
            number,
            url,
            repo,
            state,
            milestone_number,
            milestone_title,
        } => {
            if (pr.state.trim().is_empty() && pr.number.is_none())
                || target_conflicts(pr, *number, url.as_deref(), repo.as_deref())
            {
                return;
            }
            backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
            let clean_title = milestone_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_chars(s, MAX_MILESTONE_CHARS));
            match (*milestone_number, clean_title) {
                (Some(num), Some(title)) => {
                    pr.milestone_number = Some(num);
                    pr.milestone = title;
                }
                (Some(num), None) => {
                    if pr.milestone_number != Some(num) {
                        pr.milestone.clear();
                    }
                    pr.milestone_number = Some(num);
                }
                (None, Some(title)) => {
                    if pr.milestone != title {
                        pr.milestone_number = None;
                    }
                    pr.milestone = title;
                }
                (None, None) => {}
            }
            if let Some(norm_state) = state.as_deref().and_then(parse_pr_state) {
                match norm_state {
                    "MERGED" | "CLOSED" => pr.state = norm_state.to_string(),
                    "OPEN" => {
                        if pr.state.trim().is_empty() {
                            pr.state = "OPEN".to_string();
                        }
                    }
                    _ => {}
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
        PrToolEvent::PrClosed { number, url, repo } => {
            if target_conflicts(pr, *number, url.as_deref(), repo.as_deref()) {
                return;
            }
            backfill_pr_target(pr, *number, url.as_deref(), repo.as_deref());
            pr.state = "CLOSED".to_string();
            pr.updated_at = now_secs();
        }
        PrToolEvent::PrMilestoneSet {
            number,
            repo,
            milestone_number,
            milestone_title,
        } => {
            if target_conflicts(pr, *number, None, repo.as_deref()) {
                return;
            }
            backfill_pr_target(pr, *number, None, repo.as_deref());
            let clean_title = milestone_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_chars(s, MAX_MILESTONE_CHARS));
            match (*milestone_number, clean_title) {
                (Some(num), Some(title)) => {
                    pr.milestone_number = Some(num);
                    pr.milestone = title;
                }
                (Some(num), None) => {
                    if pr.milestone_number != Some(num) {
                        pr.milestone.clear();
                    }
                    pr.milestone_number = Some(num);
                }
                (None, Some(title)) => {
                    if pr.milestone != title {
                        pr.milestone_number = None;
                    }
                    pr.milestone = title;
                }
                (None, None) => return,
            }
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

/// Apply a swarm `@verifier` PASS/FAIL verdict directly to `PrTracking`.
pub fn apply_swarm_verdict_to_pr(pr: &mut PrTracking, passed: bool, verifier_model: &str) {
    pr.review_status = if passed {
        "approved".to_string()
    } else {
        "changes_requested".to_string()
    };
    pr.review_provider = "gemini".to_string();
    let clean_model = truncate_chars(verifier_model.trim(), MAX_MODEL_CHARS);
    if !clean_model.is_empty() {
        pr.review_model = clean_model;
    }
    pr.updated_at = now_secs();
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
            ..PrTracking::default()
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
    }

    #[test]
    fn detect_gh_pr_create_response_url_milestone_and_var_assignment() {
        // Plain string response extracts PR URL when `--url` is omitted.
        let ev = detect_pr_or_review_tool_call(
            "run_command",
            &json!({"CommandLine": "gh pr create --title \"feat: test\" --body \"ok\""}),
            Some(&json!("https://github.com/owner/repo/pull/42\n")),
            false,
        );
        assert_eq!(
            ev,
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/42".to_string())
            })
        );

        // JSON object `output` response + `--milestone 3` emits both PrCreated and PrMilestoneSet,
        // while `detect_pr_or_review_tool_call` prefers PrCreated over trailing PrMilestoneSet.
        let resp = json!({"output": "Creating PR...\nhttps://github.com/owner/repo/pull/43\n"});
        let events = detect_pr_or_review_tool_events(
            "run_command",
            &json!({"CommandLine": "gh pr create --title \"feat\" --milestone 3"}),
            Some(&resp),
            false,
        );
        assert_eq!(
            events,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/43".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(43),
                    repo: Some("owner/repo".to_string()),
                    milestone_number: Some(3),
                    milestone_title: None,
                },
            ]
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr create --title \"feat\" --milestone 3"}),
                Some(&resp),
                false,
            ),
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/43".to_string()),
            })
        );

        // `VAR=$(gh pr create ...)` and quoted `VAR="$(gh pr create ...)"` unwrap cleanly,
        // including quoted parentheses inside `--title`.
        let var_events = detect_pr_or_review_tool_events(
            "bash",
            &json!({"command": "PR_URL=$(gh pr create --title \"feat(pr): (demo)\" -m \"v1.2\")"}),
            Some(&json!("https://github.com/owner/repo/pull/44\n")),
            false,
        );
        assert_eq!(
            var_events,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/44".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(44),
                    repo: Some("owner/repo".to_string()),
                    milestone_number: None,
                    milestone_title: Some("v1.2".to_string()),
                },
            ]
        );

        let quoted_var = detect_pr_or_review_tool_call(
            "bash",
            &json!({"command": "PR_URL=\"$(gh pr create --fill)\""}),
            Some(&json!("https://github.com/owner/repo/pull/45")),
            false,
        );
        assert_eq!(
            quoted_var,
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/45".to_string()),
            })
        );

        // Suppressed or masked command substitutions are rejected.
        for bad in [
            "PR_URL=$(gh pr create --fill || echo fallback)",
            "PR_URL=$(gh pr create --fill | tail -n 1)",
            "PR_URL=$(gh pr create --fill) || true",
            "local PR_URL=$(gh pr create --fill)",
        ] {
            assert!(
                detect_pr_or_review_tool_events(
                    "run_command",
                    &json!({"CommandLine": bad}),
                    Some(&json!("https://github.com/owner/repo/pull/46")),
                    false,
                )
                .is_empty(),
                "expected empty for: {}",
                bad
            );
        }
    }

    #[test]
    fn detect_gh_pr_edit_milestone_close_and_errexit_multi_clause() {
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr edit 42 --milestone 5"}),
                None,
                false,
            ),
            Some(PrToolEvent::PrMilestoneSet {
                number: Some(42),
                repo: None,
                milestone_number: Some(5),
                milestone_title: None,
            })
        );

        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr edit https://github.com/owner/repo/pull/42 -m \"Release 1.0\""}),
                None,
                false,
            ),
            Some(PrToolEvent::PrMilestoneSet {
                number: Some(42),
                repo: Some("owner/repo".to_string()),
                milestone_number: None,
                milestone_title: Some("Release 1.0".to_string()),
            })
        );

        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr edit 42 --title \"new title\""}),
                None,
                false,
            ),
            None
        );

        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr close https://github.com/owner/repo/pull/42 --comment \"superseded\""}),
                None,
                false,
            ),
            Some(PrToolEvent::PrClosed {
                number: Some(42),
                url: Some("https://github.com/owner/repo/pull/42".to_string()),
                repo: Some("owner/repo".to_string()),
            })
        );

        // `set -euo pipefail` multi-clause script with `VAR=$(gh pr create ...)` + `gh pr merge --auto`.
        let multi = detect_pr_or_review_tool_events(
            "run_command",
            &json!({
                "CommandLine": "set -euo pipefail\nPR_URL=$(gh pr create --title \"feat\" --milestone=2)\ngh pr merge \"$PR_URL\" --auto --squash"
            }),
            Some(&json!("https://github.com/owner/repo/pull/50\n")),
            false,
        );
        assert_eq!(
            multi,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/50".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(50),
                    repo: Some("owner/repo".to_string()),
                    milestone_number: Some(2),
                    milestone_title: None,
                },
                PrToolEvent::PrAutoMergeEnabled {
                    number: None,
                    url: None,
                    repo: None,
                },
            ]
        );

        // `set -e` followed by `gh pr edit --milestone` emits both events.
        let create_and_edit = detect_pr_or_review_tool_events(
            "run_command",
            &json!({"CommandLine": "set -e\ngh pr create --fill\ngh pr edit 50 --milestone 4"}),
            Some(&json!("https://github.com/owner/repo/pull/50")),
            false,
        );
        assert_eq!(
            create_and_edit,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/50".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(50),
                    repo: None,
                    milestone_number: Some(4),
                    milestone_title: None,
                },
            ]
        );
    }

    #[test]
    fn detect_task_status_verdict_from_result_text() {
        // workState == result_available + VERDICT: PASS in summary -> approved.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({"taskId": "rev-1"}),
                Some(&json!({
                    "taskId": "rev-1",
                    "workState": "result_available",
                    "provider": "antigravity",
                    "summary": "All checks look clean.\nVERDICT: PASS"
                })),
                false,
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: "antigravity".to_string(),
                model: None,
                task_id: Some("rev-1".to_string()),
                status: "approved".to_string(),
            })
        );

        // status == completed + VERDICT: FAIL in output -> changes_requested.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({"taskId": "rev-2"}),
                Some(&json!({
                    "taskId": "rev-2",
                    "status": "completed",
                    "output": "**VERDICT: FAIL**\nMissing edge case test"
                })),
                false,
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: String::new(),
                model: None,
                task_id: Some("rev-2".to_string()),
                status: "changes_requested".to_string(),
            })
        );

        // Nested JSON string in `result`.
        let nested_res = serde_json::to_string(&json!({
            "summary": "@coordinator [done] VERDICT: PASS"
        }))
        .unwrap();
        assert_eq!(
            detect_pr_or_review_tool_call(
                "task_status",
                &json!({"taskId": "rev-3"}),
                Some(&json!({
                    "workState": "result_available",
                    "result": nested_res
                })),
                false,
            ),
            Some(PrToolEvent::PeerReviewCompleted {
                provider: String::new(),
                model: None,
                task_id: Some("rev-3".to_string()),
                status: "approved".to_string(),
            })
        );

        // Never approve raw completed / result_available without an explicit standalone verdict.
        for no_verdict in [
            json!({"status": "completed", "summary": "Looks good to me!"}),
            json!({"workState": "result_available", "output": "```\nVERDICT: PASS\n```"}),
            json!({"workState": "running", "summary": "VERDICT: PASS"}),
        ] {
            assert_eq!(
                detect_pr_or_review_tool_call(
                    "task_status",
                    &json!({"taskId": "rev-x"}),
                    Some(&no_verdict),
                    false,
                ),
                None,
                "expected None for: {}",
                no_verdict
            );
        }
    }

    #[test]
    fn apply_pr_event_closed_and_milestone_transitions() {
        let mut pr = PrTracking::default();
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/20".to_string()),
            },
        );

        // Set milestone by title, then switch by number -> old title cleared.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMilestoneSet {
                number: Some(20),
                repo: Some("owner/repo".to_string()),
                milestone_number: None,
                milestone_title: Some("마일스톤 1".to_string()),
            },
        );
        assert_eq!(pr.milestone, "마일스톤 1");
        assert_eq!(pr.milestone_number, None);

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMilestoneSet {
                number: Some(20),
                repo: None,
                milestone_number: Some(7),
                milestone_title: None,
            },
        );
        assert_eq!(pr.milestone, "");
        assert_eq!(pr.milestone_number, Some(7));

        // Conflicting PR number is ignored for both milestone and close.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMilestoneSet {
                number: Some(99),
                repo: None,
                milestone_number: Some(9),
                milestone_title: Some("Other".to_string()),
            },
        );
        assert_eq!(pr.milestone_number, Some(7));
        assert_eq!(pr.milestone, "");

        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrClosed {
                number: Some(99),
                url: None,
                repo: None,
            },
        );
        assert_eq!(pr.state, "OPEN");

        // Matching close sets state to CLOSED.
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrClosed {
                number: Some(20),
                url: None,
                repo: Some("owner/repo".to_string()),
            },
        );
        assert_eq!(pr.state, "CLOSED");

        // Creating a new PR clears stale milestone fields.
        apply_pr_event(&mut pr, &PrToolEvent::PrCreated { url: None });
        assert_eq!(pr.state, "OPEN");
        assert_eq!(pr.milestone, "");
        assert_eq!(pr.milestone_number, None);

        // Long Korean milestone title truncates cleanly on char boundary.
        let long_ko = "릴리즈".repeat(60);
        apply_pr_event(
            &mut pr,
            &PrToolEvent::PrMilestoneSet {
                number: None,
                repo: None,
                milestone_number: None,
                milestone_title: Some(long_ko),
            },
        );
        assert_eq!(pr.milestone.chars().count(), MAX_MILESTONE_CHARS);
    }

    #[test]
    fn milestone_none_null_rejection_and_short_m_forms() {
        for rejected in [
            "gh pr edit 42 --milestone none",
            "gh pr edit 42 --milestone=NONE",
            "gh pr edit 42 -m null",
            "gh pr edit 42 -m=Null",
            "gh pr edit 42 -mnone",
            "gh pr edit 42 -m0",
        ] {
            assert!(
                detect_pr_or_review_tool_events(
                    "run_command",
                    &json!({"CommandLine": rejected}),
                    None,
                    false,
                )
                .is_empty(),
                "must reject empty/sentinel milestone: {}",
                rejected
            );
        }

        // `gh pr create` with `-m=none` still emits PrCreated, NOT PrMilestoneSet.
        let create_none = detect_pr_or_review_tool_events(
            "run_command",
            &json!({"CommandLine": "gh pr create --fill -m=none"}),
            Some(&json!("https://github.com/owner/repo/pull/60")),
            false,
        );
        assert_eq!(
            create_none,
            vec![PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/60".to_string()),
            }]
        );

        // `-m=1` and `-m1` attached forms work on both create and edit.
        let create_attached = detect_pr_or_review_tool_events(
            "run_command",
            &json!({"CommandLine": "gh pr create --fill -m1"}),
            Some(&json!("https://github.com/owner/repo/pull/61")),
            false,
        );
        assert_eq!(
            create_attached,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/61".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(61),
                    repo: Some("owner/repo".to_string()),
                    milestone_number: Some(1),
                    milestone_title: None,
                },
            ]
        );

        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr edit 61 -m=2"}),
                None,
                false,
            ),
            Some(PrToolEvent::PrMilestoneSet {
                number: Some(61),
                repo: None,
                milestone_number: Some(2),
                milestone_title: None,
            })
        );
        assert_eq!(
            detect_pr_or_review_tool_call(
                "run_command",
                &json!({"CommandLine": "gh pr edit 61 -m3"}),
                None,
                false,
            ),
            Some(PrToolEvent::PrMilestoneSet {
                number: Some(61),
                repo: None,
                milestone_number: Some(3),
                milestone_title: None,
            })
        );
    }

    #[test]
    fn pull_request_create_emits_milestone_set_alongside_pr_created() {
        let events = detect_pr_or_review_tool_events(
            "pull_request_create",
            &json!({"title": "feat", "milestone": 4}),
            Some(&json!({
                "url": "https://github.com/owner/repo/pull/70",
                "milestone": {"number": 4, "title": "v1.4"}
            })),
            false,
        );
        assert_eq!(
            events,
            vec![
                PrToolEvent::PrCreated {
                    url: Some("https://github.com/owner/repo/pull/70".to_string()),
                },
                PrToolEvent::PrMilestoneSet {
                    number: Some(70),
                    repo: Some("owner/repo".to_string()),
                    milestone_number: Some(4),
                    milestone_title: Some("v1.4".to_string()),
                },
            ]
        );
        // Primary event helper still returns PrCreated.
        assert_eq!(
            detect_pr_or_review_tool_call(
                "pull_request_create",
                &json!({"title": "feat", "milestone": 4}),
                Some(&json!({"url": "https://github.com/owner/repo/pull/70"})),
                false,
            ),
            Some(PrToolEvent::PrCreated {
                url: Some("https://github.com/owner/repo/pull/70".to_string()),
            })
        );
    }

    #[test]
    fn link_pull_request_backfill_and_switching_via_tool_call() {
        let ev = detect_pr_or_review_tool_call(
            "mcp_t3-code_tool_call",
            &json!({
                "name": "link_pull_request",
                "arguments": "{\"pullRequestUrl\": \"https://github.com/owner/repo/pull/88\"}"
            }),
            Some(&json!({"ok": true})),
            false,
        );
        assert_eq!(
            ev,
            Some(PrToolEvent::PrLinked {
                number: Some(88),
                url: Some("https://github.com/owner/repo/pull/88".to_string()),
                repo: Some("owner/repo".to_string()),
            })
        );

        // `link_pull_requests` picks last valid PR URL in `urls` array.
        let ev_multi = detect_pr_or_review_tool_call(
            "tool_call",
            &json!({
                "name": "link_pull_requests",
                "arguments": {
                    "urls": [
                        "https://github.com/owner/repo/pull/81",
                        "https://github.com/owner/repo/pull/82",
                        "not-a-pr-url"
                    ]
                }
            }),
            None,
            false,
        );
        assert_eq!(
            ev_multi,
            Some(PrToolEvent::PrLinked {
                number: Some(82),
                url: Some("https://github.com/owner/repo/pull/82".to_string()),
                repo: Some("owner/repo".to_string()),
            })
        );

        // Backfills missing number/url/repo on an existing unnumbered OPEN PR while preserving milestone & review.
        let mut pr = PrTracking {
            state: "OPEN".to_string(),
            milestone_number: Some(3),
            review_status: "approved".to_string(),
            auto_merge_enabled: true,
            ..PrTracking::default()
        };
        apply_pr_event(&mut pr, &ev.clone().unwrap());
        assert_eq!(pr.number, Some(88));
        assert_eq!(pr.repo, "owner/repo");
        assert_eq!(pr.url, "https://github.com/owner/repo/pull/88");
        assert_eq!(pr.milestone_number, Some(3));
        assert_eq!(pr.review_status, "approved");
        assert!(pr.auto_merge_enabled);

        // Linking a DIFFERENT PR resets stale review/auto-merge/milestone and binds the new PR.
        apply_pr_event(&mut pr, &ev_multi.unwrap());
        assert_eq!(pr.number, Some(82));
        assert_eq!(pr.url, "https://github.com/owner/repo/pull/82");
        assert_eq!(pr.state, "OPEN");
        assert_eq!(pr.milestone_number, None);
        assert_eq!(pr.review_status, "");
        assert!(!pr.auto_merge_enabled);
    }

    #[test]
    fn gh_pr_view_passive_observation_backfills_active_pr_and_ignores_browsing() {
        let resp = json!({
            "exit_code": 0,
            "output": "Command output:\n{\"number\": 95, \"url\": \"https://github.com/owner/repo/pull/95\", \"state\": \"OPEN\", \"milestone\": {\"number\": 6, \"title\": \"M6\"}}"
        });
        let ev = detect_pr_or_review_tool_call(
            "run_command",
            &json!({"CommandLine": "gh pr view 95 --json number,url,state,milestone"}),
            Some(&resp),
            false,
        );
        assert_eq!(
            ev,
            Some(PrToolEvent::PrObserved {
                number: Some(95),
                url: Some("https://github.com/owner/repo/pull/95".to_string()),
                repo: Some("owner/repo".to_string()),
                state: Some("OPEN".to_string()),
                milestone_number: Some(6),
                milestone_title: Some("M6".to_string()),
            })
        );

        // Read-only browsing when no active PR is tracked MUST NOT create a tracked PR.
        let mut empty_pr = PrTracking::default();
        apply_pr_event(&mut empty_pr, &ev.clone().unwrap());
        assert_eq!(empty_pr, PrTracking::default());

        // Matching active unnumbered PR gets backfilled with number/url/repo/milestone.
        let mut active_pr = PrTracking {
            state: "OPEN".to_string(),
            ..PrTracking::default()
        };
        apply_pr_event(&mut active_pr, &ev.unwrap());
        assert_eq!(active_pr.number, Some(95));
        assert_eq!(active_pr.repo, "owner/repo");
        assert_eq!(active_pr.milestone_number, Some(6));
        assert_eq!(active_pr.milestone, "M6");
        assert_eq!(active_pr.state, "OPEN");

        // Observing MERGED updates state, and a later stale OPEN observation does NOT revert it.
        apply_pr_event(
            &mut active_pr,
            &PrToolEvent::PrObserved {
                number: Some(95),
                url: None,
                repo: Some("owner/repo".to_string()),
                state: Some("MERGED".to_string()),
                milestone_number: None,
                milestone_title: None,
            },
        );
        assert_eq!(active_pr.state, "MERGED");
        assert_eq!(active_pr.milestone_number, Some(6));

        apply_pr_event(
            &mut active_pr,
            &PrToolEvent::PrObserved {
                number: Some(95),
                url: None,
                repo: Some("owner/repo".to_string()),
                state: Some("OPEN".to_string()),
                milestone_number: None,
                milestone_title: None,
            },
        );
        assert_eq!(active_pr.state, "MERGED");
    }

    #[test]
    fn invoke_subagent_review_detection_verdict_and_non_review_filtering() {
        assert!(PR_TOOL_NAMES.contains(&"invoke_subagent"));

        // 1. Role-based verifier with explicit model & PASS verdict in response.
        let evs_pass = detect_pr_or_review_tool_events(
            "invoke_subagent",
            &json!({
                "Role": "read-only verifier",
                "Model": "gemini-4-neon-xhigh",
                "Prompt": "Inspect PR #12 diff."
            }),
            Some(&json!({
                "conversationId": "conv-verif-1",
                "output": "Checked all files.\nVERDICT: PASS"
            })),
            false,
        );
        assert_eq!(
            evs_pass,
            vec![
                PrToolEvent::PeerReviewStarted {
                    provider: "gemini".to_string(),
                    model: Some("gemini-4-neon-xhigh".to_string()),
                    task_id: Some("conv-verif-1".to_string()),
                },
                PrToolEvent::PeerReviewCompleted {
                    provider: "gemini".to_string(),
                    model: Some("gemini-4-neon-xhigh".to_string()),
                    task_id: Some("conv-verif-1".to_string()),
                    status: "approved".to_string(),
                },
            ]
        );

        let mut pr = PrTracking::default();
        for ev in &evs_pass {
            apply_pr_event(&mut pr, ev);
        }
        assert_eq!(pr.review_status, "approved");
        assert_eq!(pr.review_provider, "gemini");
        assert_eq!(pr.review_model, "gemini-4-neon-xhigh");
        assert_eq!(pr.review_task_id, "conv-verif-1");

        // 2. Model == "inherit" maps to None; FAIL verdict via MCP content[i].text.
        let evs_fail = detect_pr_or_review_tool_events(
            "invoke_subagent",
            &json!({
                "role": "security-audit",
                "model": "inherit",
                "prompt": "Check auth boundaries"
            }),
            Some(&json!({
                "conversation_id": "conv-audit-2",
                "content": [{"type": "text", "text": "Found bypass.\nVERDICT: FAIL"}]
            })),
            false,
        );
        assert_eq!(
            evs_fail,
            vec![
                PrToolEvent::PeerReviewStarted {
                    provider: "gemini".to_string(),
                    model: None,
                    task_id: Some("conv-audit-2".to_string()),
                },
                PrToolEvent::PeerReviewCompleted {
                    provider: "gemini".to_string(),
                    model: None,
                    task_id: Some("conv-audit-2".to_string()),
                    status: "changes_requested".to_string(),
                },
            ]
        );

        // 3. Prompt-only Korean & English review requests without verdict emit PeerReviewStarted only.
        let evs_ko = detect_pr_or_review_tool_events(
            "invoke_subagent",
            &json!({
                "Prompt": "코드 리뷰: PR #20 변경사항을 읽기 전용으로 점검하고 VERDICT: PASS 또는 FAIL로 판정해줘."
            }),
            Some(&json!({"id": "conv-ko-3", "output": "Reviewing changes..."})),
            false,
        );
        assert_eq!(
            evs_ko,
            vec![PrToolEvent::PeerReviewStarted {
                provider: "gemini".to_string(),
                model: None,
                task_id: Some("conv-ko-3".to_string()),
            }]
        );

        let evs_prompt_en = detect_pr_or_review_tool_events(
            "invoke_subagent",
            &json!({
                "Prompt": "You are a read-only verifier. Audit src/swarm.rs and end with VERDICT: PASS or VERDICT: FAIL."
            }),
            None,
            false,
        );
        assert_eq!(
            evs_prompt_en,
            vec![PrToolEvent::PeerReviewStarted {
                provider: "gemini".to_string(),
                model: None,
                task_id: None,
            }]
        );

        // 4. Ordinary implementation / exploration prompts and false-substring roles MUST NOT trigger.
        for non_review in [
            json!({
                "Role": "coder",
                "Prompt": "Implement src/pr.rs and verify all unit tests pass."
            }),
            json!({
                "Prompt": "Fix the bug reported in code review and run cargo test."
            }),
            json!({
                "Prompt": "Add audit logging table to the Postgres schema."
            }),
            json!({
                "Prompt": "Implement VERDICT: PASS parsing in src/pr.rs and add unit tests."
            }),
            json!({
                "Prompt": "구현 후 테스트로 검증해줘."
            }),
            json!({
                "Role": "preview-builder",
                "Prompt": "Build UI preview bundle."
            }),
        ] {
            assert!(
                detect_pr_or_review_tool_events("invoke_subagent", &non_review, None, false)
                    .is_empty(),
                "unexpected review trigger for {:?}",
                non_review
            );
        }

        // Failed tool call must be ignored.
        assert!(
            detect_pr_or_review_tool_events(
                "invoke_subagent",
                &json!({"Role": "verifier", "Prompt": "Review PR"}),
                Some(&json!({"output": "VERDICT: PASS"})),
                true,
            )
            .is_empty()
        );
    }

    #[test]
    fn apply_swarm_verdict_to_pr_updates_status_provider_model_and_timestamp() {
        let mut pr = PrTracking::default();
        apply_swarm_verdict_to_pr(&mut pr, true, "gemini-4-neon-xhigh");
        assert_eq!(pr.review_status, "approved");
        assert_eq!(pr.review_provider, "gemini");
        assert_eq!(pr.review_model, "gemini-4-neon-xhigh");
        assert!(pr.updated_at > 0.0);

        // Empty verifier_model preserves previous review_model while updating verdict to changes_requested.
        apply_swarm_verdict_to_pr(&mut pr, false, "   ");
        assert_eq!(pr.review_status, "changes_requested");
        assert_eq!(pr.review_provider, "gemini");
        assert_eq!(pr.review_model, "gemini-4-neon-xhigh");
    }

    #[test]
    fn detect_pr_create_call_covers_mcp_tool_call_and_gh_shell() {
        // 1. Direct pull_request_create (native & prefixed)
        assert_eq!(
            detect_pr_create_call(
                "pull_request_create",
                &json!({
                    "repo": "Jclee941/AgentWorkflow",
                    "title": "feat: add guard",
                    "body": "## 요약\nCloses #12\nFixes #7"
                }),
            ),
            Some((Some("jclee941/agentworkflow".to_string()), vec![7, 12]))
        );
        assert_eq!(
            detect_pr_create_call(
                "mcp_t3-code_pull_request_create",
                &json!({
                    "owner": "jclee941",
                    "repo": "agentworkflow",
                    "body": "Resolves #42"
                }),
            ),
            Some((Some("jclee941/agentworkflow".to_string()), vec![42]))
        );

        // 2. Wrapped tool_call(pull_request_create) with JSON string & object arguments
        assert_eq!(
            detect_pr_create_call(
                "mcp_t3-code_tool_call",
                &json!({
                    "name": "pull_request_create",
                    "arguments": "{\"repo\": \"o/r\", \"body\": \"Closes #3 and Closes #9\"}"
                }),
            ),
            Some((Some("o/r".to_string()), vec![3, 9]))
        );
        assert_eq!(
            detect_pr_create_call(
                "tool_call",
                &json!({
                    "name": "pull_request_create",
                    "arguments": {"body": "no closes ref"}
                }),
            ),
            Some((None, vec![]))
        );

        // 3. Shell `gh pr create` variants
        assert_eq!(
            detect_pr_create_call(
                "run_command",
                &json!({
                    "CommandLine": "git push -u origin feat && gh -R Owner/Repo pr create --title \"feat: x\" --body \"Closes #15, Fixes #2\""
                }),
            ),
            Some((Some("owner/repo".to_string()), vec![2, 15]))
        );
        assert_eq!(
            detect_pr_create_call(
                "bash",
                &json!({
                    "command": "PR_URL=$(gh pr create --repo=o/r -b \"Resolves #88\")"
                }),
            ),
            Some((Some("o/r".to_string()), vec![88]))
        );
        assert_eq!(
            detect_pr_create_call(
                "exec_command",
                &json!({"cmd": "gh pr create --fill"}),
            ),
            Some((None, vec![]))
        );

        // 4. Non-create / dry-run / help / prose commands return None.
        for (tool, args) in [
            ("run_command", json!({"CommandLine": "gh pr create --dry-run --body \"Closes #1\""})),
            ("run_command", json!({"CommandLine": "gh pr create --help"})),
            ("run_command", json!({"CommandLine": "echo \"gh pr create --body 'Closes #1'\""})),
            ("run_command", json!({"CommandLine": "gh pr merge 12 --auto --squash"})),
            ("run_command", json!({"CommandLine": "gh pr view 12"})),
            ("delegate_task", json!({"role": "review"})),
            ("tool_call", json!({"name": "tool_call", "arguments": {}})),
        ] {
            assert_eq!(
                detect_pr_create_call(tool, &args),
                None,
                "expected None for {} {:?}",
                tool,
                args
            );
        }
    }
}
