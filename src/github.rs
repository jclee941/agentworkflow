//! GitHub Issues, Milestones, Project board tracking, and `.github/` template discovery.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::hooks::final_clause_safe_and_segments;
use crate::state::{
    acquire_lock, atomic_write_json, now_secs, resolve_state_dir, truncate_chars, try_acquire_lock,
};

pub const MILESTONES_CACHE_FILE: &str = "_milestones_cache.json";
pub const MILESTONE_SCHEMA_VERSION: u32 = 1;

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_MILESTONE_CACHE_BYTES: u64 = 256 * 1024;
const MAX_GIT_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_URL_CHARS: usize = 512;
const MAX_REPO_CHARS: usize = 160;
const MAX_TITLE_CHARS: usize = 200;
const MAX_NAME_CHARS: usize = 80;
const MAX_ABOUT_CHARS: usize = 160;
const MAX_LABEL_CHARS: usize = 48;
const MAX_LABELS_PER_TEMPLATE: usize = 10;
const MAX_LABELS_PER_ISSUE: usize = 32;
const MAX_PR_HEADINGS: usize = 12;
const MAX_HEADING_CHARS: usize = 64;
const MAX_ISSUE_TEMPLATES: usize = 16;
const MAX_DIRECTIVE_CHARS: usize = 400;
const MAX_MILESTONE_TITLE_CHARS: usize = 120;
const MAX_MILESTONE_DESC_CHARS: usize = 240;
const MAX_DUE_ON_CHARS: usize = 32;
const MAX_MILESTONES_PER_REPO: usize = 100;
const MAX_CACHED_REPOS: usize = 64;

pub const ISSUE_TOOL_NAMES: &[&str] = &[
    "create_issue",
    "mcp_t3-code_create_issue",
    "mcp__t3_code__create_issue",
    "link_issue",
    "mcp_t3-code_link_issue",
    "mcp__t3_code__link_issue",
];

const PR_TEMPLATE_CANDIDATES: &[&str] = &[
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
];

/// Metadata parsed from a single `.github/ISSUE_TEMPLATE/*` file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueTemplateInfo {
    pub file: String,
    pub name: String,
    pub about: String,
    pub labels: Vec<String>,
}

/// Discovered `.github/` PR and issue template metadata for a workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct GithubTemplates {
    pub pr_template_path: String,
    pub pr_headings: Vec<String>,
    pub issue_templates: Vec<IssueTemplateInfo>,
}

impl GithubTemplates {
    pub fn is_empty(&self) -> bool {
        self.pr_template_path.is_empty()
            && self.pr_headings.is_empty()
            && self.issue_templates.is_empty()
    }

    /// Format a compact, single-line hook directive summarizing discovered templates.
    pub fn format_directive_hint(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if !self.pr_headings.is_empty() {
            let headings = self
                .pr_headings
                .iter()
                .take(6)
                .map(|h| collapse_single_line(h))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("PR: [{}]", headings));
        } else if !self.pr_template_path.is_empty() {
            parts.push(format!(
                "PR: {}",
                collapse_single_line(&self.pr_template_path)
            ));
        }
        if !self.issue_templates.is_empty() {
            let items = self
                .issue_templates
                .iter()
                .take(5)
                .map(|t| {
                    let file = collapse_single_line(&t.file);
                    if t.labels.is_empty() {
                        file
                    } else {
                        let labels = t
                            .labels
                            .iter()
                            .take(4)
                            .map(|l| collapse_single_line(l))
                            .collect::<Vec<_>>()
                            .join(",");
                        format!("{}[{}]", file, labels)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Issues: {}", items));
        }
        parts.push("PR body: Closes #<n>".to_string());
        let line = format!("[github] {}", parts.join(" | "));
        Some(truncate_chars(&line, MAX_DIRECTIVE_CHARS))
    }
}

/// A single GitHub issue linked to the current conversation state.
///
/// Uses `PartialEq` (without `Eq`) because `updated_at` is `f64`, matching
/// `crate::pr::PrTracking` and `crate::state::BoulderState`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LinkedIssue {
    pub number: u64,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub board_added: bool,
    #[serde(default)]
    pub milestone: String,
    #[serde(default)]
    pub milestone_number: Option<u64>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub updated_at: f64,
}

/// Persistent GitHub issue linkage state for a conversation.
///
/// Uses `PartialEq` (without `Eq`) because `last_updated_at` and `LinkedIssue::updated_at` are `f64`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct IssueTracking {
    #[serde(default)]
    pub linked: Vec<LinkedIssue>,
    #[serde(default)]
    pub pr_closes_refs: Vec<u64>,
    #[serde(default)]
    pub milestone: String,
    #[serde(default)]
    pub milestone_number: Option<u64>,
    #[serde(default)]
    pub last_updated_at: f64,
    #[serde(default)]
    pub acked_duplicate_numbers: Vec<u64>,
}

/// Normalized issue/board/PR-reference/milestone event extracted from a completed tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueToolEvent {
    IssueFiledOrLinked {
        number: Option<u64>,
        repo: Option<String>,
        url: Option<String>,
        title: Option<String>,
    },
    BoardItemAdded {
        number: Option<u64>,
        repo: Option<String>,
        url: Option<String>,
    },
    PrBodyReferences {
        refs: Vec<u64>,
    },
    MilestoneAssigned {
        target_number: Option<u64>,
        repo: Option<String>,
        url: Option<String>,
        milestone_number: Option<u64>,
        milestone_title: Option<String>,
    },
    IssueMetadataObserved {
        number: Option<u64>,
        repo: Option<String>,
        url: Option<String>,
        labels: Vec<String>,
        milestone_number: Option<u64>,
        milestone_title: Option<String>,
    },
}

fn collapse_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

fn is_valid_github_ident(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Extract normalized lowercase `(owner/repo, issue_number)` strictly from
/// `http(s)://[www.]github.com/<owner>/<repo>/issues/<n>`.
/// Rejects non-GitHub hosts, relative paths, `@`/ports, `.`/`..`, `/pull/`, issue `0`,
/// extra trailing segments, and trailing garbage.
pub fn parse_issue_url(url: &str) -> Option<(String, u64)> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let (host, path_and_rest) = rest.split_once('/')?;
    if host.is_empty()
        || host.contains('@')
        || host.contains(':')
        || host.chars().any(char::is_whitespace)
    {
        return None;
    }
    let lower_host = host.to_ascii_lowercase();
    if lower_host != "github.com" && lower_host != "www.github.com" {
        return None;
    }

    let path = path_and_rest.split(['?', '#']).next().unwrap_or("");
    let path = path.strip_suffix('/').unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() != 4 || parts[2] != "issues" {
        return None;
    }
    let owner = parts[0];
    let repo = parts[1];
    let num_str = parts[3];
    if !is_valid_github_ident(owner)
        || !is_valid_github_ident(repo)
        || num_str.is_empty()
        || !num_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number = num_str.parse::<u64>().ok().filter(|&n| n >= 1)?;
    let normalized_repo = truncate_chars(
        &format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
        MAX_REPO_CHARS,
    );
    Some((normalized_repo, number))
}

fn normalize_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((repo, _)) = parse_issue_url(trimmed) {
        return Some(repo);
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))?;
        let path = rest.split_once('/')?.1.split(['?', '#']).next().unwrap_or("");
        let path = path.trim_end_matches('/');
        let mut it = path.split('/');
        let owner = it.next()?.trim();
        let repo = it.next()?.trim().trim_end_matches(".git");
        if it.next().is_some()
            || owner.is_empty()
            || repo.is_empty()
            || owner.chars().any(char::is_whitespace)
            || repo.chars().any(char::is_whitespace)
        {
            return None;
        }
        return Some(truncate_chars(
            &format!(
                "{}/{}",
                owner.to_ascii_lowercase(),
                repo.to_ascii_lowercase()
            ),
            MAX_REPO_CHARS,
        ));
    }
    let mut it = trimmed.split('/');
    let owner = it.next()?.trim();
    let repo = it.next()?.trim().trim_end_matches(".git");
    if it.next().is_some()
        || owner.is_empty()
        || repo.is_empty()
        || owner.chars().any(char::is_whitespace)
        || repo.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(truncate_chars(
        &format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
        MAX_REPO_CHARS,
    ))
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_markdown_inactive_regions(text: &str) -> String {
    // Pass 1: drop CommonMark fenced code blocks (backtick / tilde, matching length >= opening).
    let mut without_fences = String::with_capacity(text.len());
    let mut fence: Option<(char, usize)> = None;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if let Some((open_ch, open_len)) = fence {
            let run = trimmed.chars().take_while(|&c| c == open_ch).count();
            if run >= open_len && trimmed[run * open_ch.len_utf8()..].trim().is_empty() {
                fence = None;
            }
            without_fences.push('\n');
            continue;
        }
        if let Some(ch) = trimmed.chars().next() {
            if ch == '`' || ch == '~' {
                let run = trimmed.chars().take_while(|&c| c == ch).count();
                let rest = &trimmed[run * ch.len_utf8()..];
                if run >= 3 && (ch == '~' || !rest.contains('`')) {
                    fence = Some((ch, run));
                    without_fences.push('\n');
                    continue;
                }
            }
        }
        without_fences.push_str(raw_line);
        without_fences.push('\n');
    }

    // Pass 2: drop HTML comments (`<!-- ... -->`, unclosed to EOF) and inline code spans.
    let bytes = without_fences.as_bytes();
    let mut out = String::with_capacity(without_fences.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            let search = &without_fences[i + 4..];
            if let Some(end_rel) = search.find("-->") {
                out.push(' ');
                i = i + 4 + end_rel + 3;
                continue;
            }
            break;
        }
        if bytes[i] == b'`' {
            let mut backslashes = 0usize;
            let mut k = i;
            while k > 0 && bytes[k - 1] == b'\\' {
                backslashes += 1;
                k -= 1;
            }
            let tick_run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if backslashes % 2 == 0 {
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
            }
            out.push_str(&without_fences[i..i + tick_run]);
            i += tick_run;
            continue;
        }
        let step = if bytes[i] < 0x80 {
            1
        } else {
            without_fences[i..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1)
        };
        out.push_str(&without_fences[i..i + step]);
        i += step;
    }
    out
}

/// Case-insensitive extraction of `Closes #<n>`, `Fixes #<n>`, `Resolves #<n>`
/// (and `Close`/`Fix`/`Resolve`), ignoring fenced code blocks, inline code spans,
/// and HTML comments. Returns sorted, deduped positive issue numbers.
pub fn extract_closes_refs(text: &str) -> Vec<u64> {
    const KEYWORDS: &[&[u8]] = &[
        b"closes",
        b"resolves",
        b"resolve",
        b"fixes",
        b"close",
        b"fix",
    ];
    let cleaned = strip_markdown_inactive_regions(text);
    let text = cleaned.as_str();
    let bytes = text.as_bytes();
    let mut refs: Vec<u64> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let prev_is_word = i > 0 && is_word_char(bytes[i - 1]);
        let mut matched_end: Option<usize> = None;

        if !prev_is_word {
            for kw in KEYWORDS {
                if i + kw.len() <= bytes.len()
                    && bytes[i..i + kw.len()].eq_ignore_ascii_case(kw)
                {
                    matched_end = Some(i + kw.len());
                    break;
                }
            }
        }

        if let Some(mut j) = matched_end {
            let mut saw_sep = false;
            if j < bytes.len() && bytes[j] == b':' {
                saw_sep = true;
                j += 1;
            }
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                saw_sep = true;
                j += 1;
            }
            if saw_sep && j < bytes.len() && bytes[j] == b'#' {
                let digits_start = j + 1;
                let mut k = digits_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                let next_is_word = k < bytes.len() && is_word_char(bytes[k]);
                if k > digits_start && !next_is_word {
                    if let Ok(num_str) = std::str::from_utf8(&bytes[digits_start..k]) {
                        if let Ok(num) = num_str.parse::<u64>() {
                            if num >= 1 {
                                refs.push(num);
                            }
                        }
                    }
                    i = k;
                    continue;
                }
            }
            i = j;
            continue;
        }
        // Advance one full UTF-8 character safely (keyword matching only triggers at ASCII bytes).
        i += if bytes[i] < 0x80 {
            1
        } else {
            text[i..].chars().next().map(char::len_utf8).unwrap_or(1)
        };
    }

    refs.sort_unstable();
    refs.dedup();
    refs
}

fn read_capped_utf8(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_pr_headings(content: &str) -> Vec<String> {
    let mut headings = Vec::new();
    let mut seen = HashSet::new();
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;

    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed_start = line.trim_start();
        if let Some(ch) = trimmed_start.chars().next() {
            if ch == '`' || ch == '~' {
                let run = trimmed_start.chars().take_while(|&c| c == ch).count();
                if run >= 3 {
                    if !in_fence {
                        in_fence = true;
                        fence_char = ch;
                        fence_len = run;
                        continue;
                    } else if ch == fence_char
                        && run >= fence_len
                        && trimmed_start[run * ch.len_utf8()..].trim().is_empty()
                    {
                        in_fence = false;
                        continue;
                    }
                }
            }
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = line.strip_prefix("## ") {
            let heading = truncate_chars(rest.trim(), MAX_HEADING_CHARS);
            if !heading.is_empty() && seen.insert(heading.to_ascii_lowercase()) {
                headings.push(heading);
                if headings.len() >= MAX_PR_HEADINGS {
                    break;
                }
            }
        }
    }
    headings
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws = true;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            prev_ws = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            prev_ws = false;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            prev_ws = false;
            continue;
        }
        if !in_single && !in_double && ch == '#' && prev_ws {
            return s[..idx].trim_end();
        }
        prev_ws = ch.is_whitespace();
    }
    s.trim_end()
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = strip_yaml_inline_comment(raw).trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                match ch {
                    'n' => out.push(' '),
                    't' => out.push(' '),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        return out.trim().to_string();
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner.replace("''", "'").trim().to_string();
    }
    trimmed.to_string()
}

fn split_yaml_list_items(raw: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            cur.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            cur.push(ch);
            continue;
        }
        if ch == ',' && !in_single && !in_double {
            let val = unquote_yaml_scalar(&cur);
            if !val.is_empty() {
                items.push(val);
            }
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    let val = unquote_yaml_scalar(&cur);
    if !val.is_empty() {
        items.push(val);
    }
    items
}

fn push_unique_label(labels: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    if labels.len() >= MAX_LABELS_PER_TEMPLATE {
        return;
    }
    let clean = truncate_chars(&collapse_single_line(raw), MAX_LABEL_CHARS);
    if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
        labels.push(clean);
    }
}

fn parse_yaml_metadata(lines: &[&str], file_name: &str, allow_bare_csv_labels: bool) -> IssueTemplateInfo {
    let mut name = String::new();
    let mut about = String::new();
    let mut labels = Vec::new();
    let mut seen_labels = HashSet::new();
    let mut in_labels_block = false;
    let mut started = false;

    for raw_line in lines {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !started && trimmed == "---" {
            started = true;
            continue;
        }
        started = true;
        if trimmed == "..." {
            break;
        }

        if in_labels_block {
            if let Some(after_dash) = trimmed.strip_prefix("- ").or_else(|| {
                if trimmed == "-" {
                    Some("")
                } else {
                    None
                }
            }) {
                let item = unquote_yaml_scalar(after_dash);
                push_unique_label(&mut labels, &mut seen_labels, &item);
                continue;
            }
            in_labels_block = false;
        }

        // Only inspect top-level keys (zero indentation) so `body[].attributes.description`
        // cannot overwrite top-level template metadata.
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val_stripped = strip_yaml_inline_comment(raw_val).trim();

        match key.as_str() {
            "name" => {
                if name.is_empty() && !matches!(val_stripped, "|" | ">" | "|-" | ">-") {
                    name = truncate_chars(&unquote_yaml_scalar(val_stripped), MAX_NAME_CHARS);
                }
            }
            "description" | "about" => {
                if about.is_empty() && !matches!(val_stripped, "|" | ">" | "|-" | ">-") {
                    about = truncate_chars(&unquote_yaml_scalar(val_stripped), MAX_ABOUT_CHARS);
                }
            }
            "labels" => {
                if val_stripped.is_empty() {
                    in_labels_block = true;
                } else if let Some(inner) = val_stripped
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                {
                    for item in split_yaml_list_items(inner) {
                        push_unique_label(&mut labels, &mut seen_labels, &item);
                    }
                } else if allow_bare_csv_labels
                    && !(val_stripped.starts_with('"') && val_stripped.ends_with('"'))
                    && !(val_stripped.starts_with('\'') && val_stripped.ends_with('\''))
                {
                    for item in split_yaml_list_items(val_stripped) {
                        push_unique_label(&mut labels, &mut seen_labels, &item);
                    }
                } else {
                    let single = unquote_yaml_scalar(val_stripped);
                    push_unique_label(&mut labels, &mut seen_labels, &single);
                }
            }
            _ => {}
        }
    }

    IssueTemplateInfo {
        file: file_name.to_string(),
        name,
        about,
        labels,
    }
}

fn parse_markdown_frontmatter<'a>(content: &'a str) -> Option<Vec<&'a str>> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = body.lines();
    let first = lines.next()?.trim_end_matches('\r').trim();
    if first != "---" {
        return None;
    }
    let mut frontmatter = Vec::new();
    for raw in lines {
        let trimmed = raw.trim_end_matches('\r').trim();
        if trimmed == "---" || trimmed == "..." {
            return Some(frontmatter);
        }
        frontmatter.push(raw);
    }
    None
}

fn discover_in_workspace(root: &Path) -> GithubTemplates {
    let mut out = GithubTemplates::default();
    let Ok(canon_root) = fs::canonicalize(root) else {
        return out;
    };

    for candidate in PR_TEMPLATE_CANDIDATES {
        let full = root.join(candidate);
        let Ok(canon_full) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_full.starts_with(&canon_root) {
            continue;
        }
        if let Some(content) = read_capped_utf8(&canon_full) {
            out.pr_template_path = (*candidate).to_string();
            out.pr_headings = parse_pr_headings(&content);
            break;
        }
    }

    let issue_dir = root.join(".github").join("ISSUE_TEMPLATE");
    let canon_issue_dir = match fs::canonicalize(&issue_dir) {
        Ok(d) if d.starts_with(&canon_root) => d,
        _ => return out,
    };
    if let Ok(read_dir) = fs::read_dir(&canon_issue_dir) {
        let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
        for entry in read_dir.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let lower = name_str.to_ascii_lowercase();
            if lower == "config.yml" || lower == "config.yaml" {
                continue;
            }
            let is_supported =
                lower.ends_with(".yml") || lower.ends_with(".yaml") || lower.ends_with(".md");
            if !is_supported {
                continue;
            }
            let path = entry.path();
            let Ok(canon_entry) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon_entry.starts_with(&canon_root) {
                continue;
            }
            if canon_entry.is_file() {
                entries.push((name_str.to_string(), canon_entry));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (file_name, path) in entries.into_iter().take(MAX_ISSUE_TEMPLATES) {
            let Some(content) = read_capped_utf8(&path) else {
                continue;
            };
            let lower = file_name.to_ascii_lowercase();
            let info = if lower.ends_with(".md") {
                match parse_markdown_frontmatter(&content) {
                    Some(fm) => parse_yaml_metadata(&fm, &file_name, true),
                    None => IssueTemplateInfo {
                        file: file_name,
                        name: String::new(),
                        about: String::new(),
                        labels: Vec::new(),
                    },
                }
            } else {
                let lines: Vec<&str> = content
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&content)
                    .lines()
                    .collect();
                parse_yaml_metadata(&lines, &file_name, false)
            };
            out.issue_templates.push(info);
        }
    }

    out
}

/// Discover `.github/` PR and issue templates across workspace roots (fail-open, 256 KiB cap/file).
/// Returns the first workspace containing any templates, or `GithubTemplates::default()`.
pub fn discover_github_templates(workspace_paths: &[String]) -> GithubTemplates {
    for raw in workspace_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let found = discover_in_workspace(Path::new(trimmed));
        if !found.is_empty() {
            return found;
        }
    }
    GithubTemplates::default()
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

const MAX_LEADING_NON_JSON_LINES: usize = 12;

fn parse_json_object_or_array(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        serde_json::from_str::<Value>(trimmed)
            .ok()
            .filter(|v| v.is_array() || v.is_object())
    } else {
        None
    }
}

fn parse_json_after_leading_lines(text: &str, max_skipped_lines: usize) -> Option<Value> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    if let Some(val) = parse_json_object_or_array(text) {
        return Some(val);
    }

    let mut offset = 0usize;
    let mut skipped = 0usize;
    for raw_line in text.split('\n') {
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = if line_end < text.len() {
            line_end + 1
        } else {
            line_end
        };

        let line_trimmed = raw_line.trim();
        if line_trimmed.starts_with('[') || line_trimmed.starts_with('{') {
            if let Some(val) = parse_json_object_or_array(&text[line_start..]) {
                return Some(val);
            }
        }
        if let Some(cr_pos) = raw_line.rfind('\r') {
            let after_cr = &raw_line[cr_pos + 1..];
            let after_cr_trimmed = after_cr.trim_start();
            if after_cr_trimmed.starts_with('[') || after_cr_trimmed.starts_with('{') {
                if let Some(val) = parse_json_object_or_array(&text[line_start + cr_pos + 1..]) {
                    return Some(val);
                }
            }
        }
        skipped += 1;
        if skipped > max_skipped_lines {
            break;
        }
    }
    None
}

pub(crate) fn extract_json_value_from_text(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(val) = parse_json_object_or_array(trimmed) {
        return Some(val);
    }

    let mut offset = 0usize;
    for raw_line in raw.split('\n') {
        let line_end = offset + raw_line.len();
        let after_line = if line_end < raw.len() {
            line_end + 1
        } else {
            line_end
        };
        let line_trimmed = raw_line.trim();
        let lower = line_trimmed.to_ascii_lowercase();

        if line_trimmed == "---" {
            if let Some(rem) = raw.get(after_line..) {
                if let Some(val) = parse_json_after_leading_lines(rem, MAX_LEADING_NON_JSON_LINES) {
                    return Some(val);
                }
            }
        } else {
            let prefix_len = if lower.starts_with("command output:") {
                Some("command output:".len())
            } else if lower.starts_with("output:") {
                Some("output:".len())
            } else {
                None
            };
            if let Some(plen) = prefix_len {
                let leading_ws = raw_line.len() - raw_line.trim_start().len();
                let after_prefix = offset + leading_ws + plen;
                if let Some(rem) = raw.get(after_prefix..) {
                    if let Some(val) =
                        parse_json_after_leading_lines(rem, MAX_LEADING_NON_JSON_LINES)
                    {
                        return Some(val);
                    }
                }
            }
        }
        offset = after_line;
    }

    parse_json_after_leading_lines(trimmed, MAX_LEADING_NON_JSON_LINES)
}

fn parse_json_object_value(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(raw) => extract_json_value_from_text(raw).filter(|v| v.is_object()),
        _ => None,
    }
}

fn extract_response_json_object(val: &Value) -> Option<Value> {
    match val {
        Value::String(raw) => extract_json_value_from_text(raw).filter(|v| v.is_object()),
        Value::Object(map) => {
            for key in [
                "structuredContent",
                "structured_content",
                "output",
                "stdout",
                "result",
                "data",
            ] {
                if let Some(inner) = map.get(key) {
                    if let Some(found) = extract_response_json_object(inner) {
                        return Some(found);
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(found) = extract_response_json_object(text_val) {
                            return Some(found);
                        }
                    }
                }
            }
            Some(val.clone())
        }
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

fn extract_first_issue_url_from_text(text: &str) -> Option<(String, String, u64)> {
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
            if let Some((repo, num)) = parse_issue_url(candidate) {
                return Some((truncate_chars(candidate, MAX_URL_CHARS), repo, num));
            }
            rest = &start[scheme.len()..];
        }
    }
    None
}

fn extract_first_issue_url_from_value(val: Option<&Value>) -> Option<(String, String, u64)> {
    let v = val?;
    match v {
        Value::String(s) => extract_first_issue_url_from_text(s),
        Value::Object(map) => {
            for key in ["url", "html_url", "htmlUrl", "issue_url", "issueUrl"] {
                if let Some(s) = map.get(key).and_then(|x| x.as_str()) {
                    if let Some((repo, num)) = parse_issue_url(s) {
                        return Some((truncate_chars(s.trim(), MAX_URL_CHARS), repo, num));
                    }
                }
            }
            for nested in [
                "structuredContent",
                "structured_content",
                "issue",
                "data",
                "result",
                "output",
                "stdout",
            ] {
                if let Some(found) = extract_first_issue_url_from_value(map.get(nested)) {
                    return Some(found);
                }
            }
            if let Some(items) = map.get("content").and_then(|x| x.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(parsed) = parse_json_object_value(text_val) {
                            if let Some(found) = extract_first_issue_url_from_value(Some(&parsed)) {
                                return Some(found);
                            }
                        }
                        if let Some(found) = extract_first_issue_url_from_value(Some(text_val)) {
                            return Some(found);
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_url_field(val: &Value) -> Option<String> {
    ["url", "html_url", "htmlUrl", "issue_url", "issueUrl"]
        .iter()
        .find_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_URL_CHARS))
}

fn extract_positive_u64(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => n.as_u64().filter(|&x| x >= 1),
        Value::String(s) => s.trim().parse::<u64>().ok().filter(|&x| x >= 1),
        _ => None,
    }
}

fn extract_number_field(val: &Value) -> Option<u64> {
    ["number", "issue_number", "issueNumber", "issue"]
        .iter()
        .find_map(|k| val.get(*k).and_then(extract_positive_u64))
}

fn extract_repo_field(val: &Value) -> Option<String> {
    for key in ["repo", "repository", "full_name", "fullName", "nameWithOwner"] {
        match val.get(key) {
            Some(Value::String(s)) => {
                if let Some(repo) = normalize_repo(s) {
                    return Some(repo);
                }
            }
            Some(Value::Object(obj)) => {
                for inner in ["full_name", "fullName", "nameWithOwner", "url"] {
                    if let Some(s) = obj.get(inner).and_then(|v| v.as_str()) {
                        if let Some(repo) = normalize_repo(s) {
                            return Some(repo);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_title_field(val: &Value) -> Option<String> {
    val.get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_TITLE_CHARS))
}

fn extract_issue_fields_from_obj(
    obj: &Value,
) -> (Option<u64>, Option<String>, Option<String>, Option<String>) {
    let nested = obj.get("issue").or_else(|| obj.get("data")).filter(|v| v.is_object());
    let url = extract_url_field(obj).or_else(|| nested.and_then(extract_url_field));
    let number = extract_number_field(obj).or_else(|| nested.and_then(extract_number_field));
    let repo = extract_repo_field(obj).or_else(|| nested.and_then(extract_repo_field));
    let title = extract_title_field(obj).or_else(|| nested.and_then(extract_title_field));
    (number, repo, url, title)
}

/// Parse a raw milestone string into `(milestone_number, milestone_title)`.
/// Positive pure ASCII digits -> `(Some(n), None)`;
/// empty / `"none"` / `"null"` (case-insensitive) / `"0"` -> `(None, None)`;
/// non-empty non-digits -> `(None, Some(truncated))`.
pub fn parse_milestone_value(raw: &str) -> (Option<u64>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("null")
    {
        return (None, None);
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return match trimmed.parse::<u64>().ok().filter(|&n| n >= 1) {
            Some(n) => (Some(n), None),
            None => (None, None),
        };
    }
    let clean = truncate_chars(&collapse_single_line(trimmed), MAX_MILESTONE_TITLE_CHARS);
    if clean.is_empty() {
        (None, None)
    } else {
        (None, Some(clean))
    }
}

fn extract_milestone_from_value(val: &Value) -> (Option<u64>, Option<String>) {
    match val {
        Value::Number(n) => (n.as_u64().filter(|&x| x >= 1), None),
        Value::String(s) => parse_milestone_value(s),
        Value::Object(obj) => {
            let num = obj.get("number").and_then(extract_positive_u64);
            let title = obj
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| truncate_chars(&collapse_single_line(s), MAX_MILESTONE_TITLE_CHARS))
                .filter(|s| {
                    !s.is_empty()
                        && !s.eq_ignore_ascii_case("none")
                        && !s.eq_ignore_ascii_case("null")
                });
            (num, title)
        }
        _ => (None, None),
    }
}

pub(crate) fn merge_milestone_pair(
    primary: (Option<u64>, Option<String>),
    fallback: (Option<u64>, Option<String>),
) -> (Option<u64>, Option<String>) {
    match primary {
        (Some(n), Some(t)) => (Some(n), Some(t)),
        (Some(n), None) => {
            let title = if fallback.0.is_none() || fallback.0 == Some(n) {
                fallback.1
            } else {
                None
            };
            (Some(n), title)
        }
        (None, Some(t)) => {
            let num = if fallback.1.is_none()
                || fallback
                    .1
                    .as_deref()
                    .map(|ft| ft.eq_ignore_ascii_case(&t))
                    .unwrap_or(false)
            {
                fallback.0
            } else {
                None
            };
            (num, Some(t))
        }
        (None, None) => fallback,
    }
}

pub(crate) fn extract_milestone_from_obj(obj: &Value) -> (Option<u64>, Option<String>) {
    let from_field = obj
        .get("milestone")
        .map(extract_milestone_from_value)
        .unwrap_or((None, None));
    let explicit_num = ["milestone_number", "milestoneNumber"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(extract_positive_u64));
    let explicit_title = ["milestone_title", "milestoneTitle"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
        .and_then(|s| parse_milestone_value(s).1);
    let direct = merge_milestone_pair(from_field, (explicit_num, explicit_title));

    let nested = obj
        .get("issue")
        .or_else(|| obj.get("pull_request"))
        .or_else(|| obj.get("pr"))
        .or_else(|| obj.get("data"))
        .filter(|v| v.is_object());
    if let Some(sub) = nested {
        let sub_ms = extract_milestone_from_obj(sub);
        merge_milestone_pair(direct, sub_ms)
    } else {
        direct
    }
}

pub(crate) fn parse_pr_url(url: &str) -> Option<(String, u64)> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let (host, path_and_rest) = rest.split_once('/')?;
    if host.is_empty()
        || host.contains('@')
        || host.contains(':')
        || host.chars().any(char::is_whitespace)
    {
        return None;
    }
    let lower_host = host.to_ascii_lowercase();
    if lower_host != "github.com" && lower_host != "www.github.com" {
        return None;
    }
    let path = path_and_rest.split(['?', '#']).next().unwrap_or("");
    let path = path.strip_suffix('/').unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() != 4 || parts[2] != "pull" {
        return None;
    }
    let owner = parts[0];
    let repo = parts[1];
    let num_str = parts[3];
    if !is_valid_github_ident(owner)
        || !is_valid_github_ident(repo)
        || num_str.is_empty()
        || !num_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number = num_str.parse::<u64>().ok().filter(|&n| n >= 1)?;
    let normalized_repo = truncate_chars(
        &format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
        MAX_REPO_CHARS,
    );
    Some((normalized_repo, number))
}

fn extract_first_pr_url_from_text(text: &str) -> Option<(String, String, u64)> {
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
            if let Some((repo, num)) = parse_pr_url(candidate) {
                return Some((truncate_chars(candidate, MAX_URL_CHARS), repo, num));
            }
            rest = &start[scheme.len()..];
        }
    }
    None
}

fn extract_first_pr_url_from_value(val: Option<&Value>) -> Option<(String, String, u64)> {
    let v = val?;
    match v {
        Value::String(s) => extract_first_pr_url_from_text(s),
        Value::Object(map) => {
            for key in ["url", "html_url", "htmlUrl", "pr_url", "prUrl"] {
                if let Some(s) = map.get(key).and_then(|x| x.as_str()) {
                    if let Some((repo, num)) = parse_pr_url(s) {
                        return Some((truncate_chars(s.trim(), MAX_URL_CHARS), repo, num));
                    }
                }
            }
            for nested in [
                "structuredContent",
                "structured_content",
                "pull_request",
                "pr",
                "data",
                "result",
                "output",
                "stdout",
            ] {
                if let Some(found) = extract_first_pr_url_from_value(map.get(nested)) {
                    return Some(found);
                }
            }
            if let Some(items) = map.get("content").and_then(|x| x.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(parsed) = parse_json_object_value(text_val) {
                            if let Some(found) = extract_first_pr_url_from_value(Some(&parsed)) {
                                return Some(found);
                            }
                        }
                        if let Some(found) = extract_first_pr_url_from_value(Some(text_val)) {
                            return Some(found);
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn ends_with_shell_continuation(buf: &str) -> bool {
    let trimmed = buf.trim_end();
    trimmed.ends_with("&&")
        || trimmed.ends_with("||")
        || (trimmed.ends_with('|') && !trimmed.ends_with("||"))
}

fn split_shell_clauses(cmd: &str) -> Vec<String> {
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
                if paren_depth > 0 || brace_depth > 0 || ends_with_shell_continuation(&buf) {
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
                && matches!(
                    chars.get(i + 1),
                    Some(c) if c.is_whitespace() || *c == ';' || *c == '\n'
                )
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
                && matches!(
                    chars.get(i + 1),
                    None | Some(';' | '\n' | ')' | '|' | '&' | ' ' | '\t')
                )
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
                if ch == '\n' && ends_with_shell_continuation(&buf) {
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

/// Strictly split a single shell clause on `&&` ONLY (rejects `|`, `||`, standalone `&`,
/// leading `!`, and empty/dangling `&&` operands). Redirections like `2>&1` and `&>` are allowed.
fn split_strict_and_segments(clause: &str) -> Option<Vec<String>> {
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

fn segment_has_compound_or_subst(segment: &str) -> bool {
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

/// Parse a standalone `set` builtin command for valid `errexit` (`-e` / `+e` / `-o errexit` / `+o errexit`) toggles.
fn parse_set_errexit_toggle(segment: &str) -> Option<bool> {
    if segment_has_compound_or_subst(segment) {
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
    let tokens = tokenize_shell_segment(segment);
    if tokens.first().map(|t| t.text.as_str()) != Some("set") {
        return None;
    }
    let mut result: Option<bool> = None;
    let mut i = 1usize;
    while i < tokens.len() {
        let tok = tokens[i].text.as_str();
        if tok == "--" {
            break;
        }
        if tok == "-o" || tok == "+o" {
            let enable = tok.starts_with('-');
            if let Some(opt) = tokens.get(i + 1) {
                if opt.text == "errexit" {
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
                    if opt.text == "errexit" {
                        result = Some(enable);
                    }
                    i += 2;
                    continue;
                }
                break;
            }
            if flags.contains('o') || !flags.bytes().all(|b| b.is_ascii_alphabetic()) {
                return None;
            }
            if flags.contains('e') {
                result = Some(enable);
            }
            i += 1;
            continue;
        }
        break;
    }
    result
}

fn clause_might_disable_errexit(clause: &str) -> bool {
    clause.contains("+e") || (clause.contains("+o") && clause.contains("errexit"))
}

/// Split a shell clause into top-level sub-command elements across unquoted
/// `&&`, `||`, `|`, `;`, and `\n` (respecting single/double quotes, escapes, and `#` comments).
fn split_clause_subcommands(clause: &str) -> Vec<String> {
    let chars: Vec<char> = clause.chars().collect();
    let mut subs = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut at_token_start = true;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    subs.push(trimmed.to_string());
                }
                buf.clear();
                at_token_start = true;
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
            at_token_start = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            at_token_start = false;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            at_token_start = false;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && at_token_start {
                in_comment = true;
                i += 1;
                continue;
            }
            if ch == ';' || ch == '\n' {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    subs.push(trimmed.to_string());
                }
                buf.clear();
                at_token_start = true;
                i += 1;
                continue;
            }
            if ch == '&' && chars.get(i + 1) == Some(&'&') {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    subs.push(trimmed.to_string());
                }
                buf.clear();
                at_token_start = true;
                i += 2;
                continue;
            }
            if ch == '|' {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    subs.push(trimmed.to_string());
                }
                buf.clear();
                at_token_start = true;
                i += if chars.get(i + 1) == Some(&'|') { 2 } else { 1 };
                continue;
            }
        }
        buf.push(ch);
        at_token_start = !in_single
            && !in_double
            && (ch.is_whitespace() || matches!(ch, '(' | '{' | ';' | '&' | '|'));
        i += 1;
    }

    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        subs.push(trimmed.to_string());
    }
    subs
}

/// Scan every top-level sub-command element of a clause for shell control-flow keywords,
/// updating `control_depth` for openers (`if`/`for`/`while`/`until`/`case`) and closers
/// (`fi`/`done`/`esac`), and returning `true` if any opener/closer/mid-keyword was seen.
fn update_control_flow_from_clause(clause: &str, control_depth: &mut usize) -> bool {
    let mut saw_control_kw = false;
    for sub in split_clause_subcommands(clause) {
        for raw_word in sub.split_whitespace() {
            let word = raw_word
                .trim_start_matches(|c| c == '(' || c == '{')
                .trim_end_matches(|c| c == ')' || c == '}');
            match word {
                "if" | "for" | "while" | "until" | "case" => {
                    *control_depth += 1;
                    saw_control_kw = true;
                    break;
                }
                "fi" | "done" | "esac" => {
                    *control_depth = control_depth.saturating_sub(1);
                    saw_control_kw = true;
                    break;
                }
                "then" | "else" | "do" => {
                    saw_control_kw = true;
                    continue;
                }
                "elif" => {
                    saw_control_kw = true;
                    break;
                }
                "!" => {
                    continue;
                }
                _ => break,
            }
        }
    }
    saw_control_kw
}

/// Extract safe `&&`-only segments from a shell command.
/// When unconditional `set -e` / `set -euo pipefail` is active across multiple `;`/`\n`
/// clauses (outside control-flow blocks and strictly `&&`-only with no `|`, `||`, `&`, `!`),
/// returns segments from all guarded clauses. Otherwise falls back to `final_clause_safe_and_segments`.
fn safe_issue_shell_segments(cmd: &str) -> Option<Vec<String>> {
    let clauses = split_shell_clauses(cmd);
    if clauses.is_empty() {
        return None;
    }
    if clauses.len() == 1 {
        return final_clause_safe_and_segments(cmd);
    }

    let mut errexit_active = false;
    let mut ever_errexit = false;
    let mut control_depth = 0usize;
    let mut collected = Vec::new();

    for (idx, clause) in clauses.iter().enumerate() {
        let is_last = idx + 1 == clauses.len();
        if update_control_flow_from_clause(clause, &mut control_depth) {
            if clause_might_disable_errexit(clause) {
                errexit_active = false;
            }
            continue;
        }
        if control_depth > 0 {
            if clause_might_disable_errexit(clause) {
                errexit_active = false;
            }
            continue;
        }

        let Some(segs) = split_strict_and_segments(clause) else {
            if clause_might_disable_errexit(clause) {
                errexit_active = false;
            }
            continue;
        };

        let mut only_sets_so_far = true;
        for seg in segs {
            if let Some(toggle) = parse_set_errexit_toggle(&seg) {
                if toggle {
                    if errexit_active || only_sets_so_far {
                        errexit_active = true;
                        ever_errexit = true;
                    }
                } else {
                    errexit_active = false;
                }
                continue;
            }
            only_sets_so_far = false;
            if errexit_active || is_last {
                collected.push(seg);
            }
        }
    }

    if !ever_errexit {
        return final_clause_safe_and_segments(cmd);
    }
    if collected.is_empty() {
        None
    } else {
        Some(collected)
    }
}

fn normalize_label_str(raw: &str) -> Option<String> {
    let clean = truncate_chars(&collapse_single_line(raw), MAX_LABEL_CHARS);
    let lower = clean.trim().to_ascii_lowercase();
    if lower.is_empty() {
        None
    } else {
        Some(lower)
    }
}

fn push_normalized_label(labels: &mut Vec<String>, raw: &str) {
    if labels.len() >= MAX_LABELS_PER_ISSUE {
        return;
    }
    if let Some(norm) = normalize_label_str(raw) {
        if !labels.iter().any(|existing| existing == &norm) {
            labels.push(norm);
        }
    }
}

fn push_csv_labels(labels: &mut Vec<String>, raw: &str) {
    for part in raw.split(',') {
        push_normalized_label(labels, part);
    }
}

fn extract_labels_from_obj(obj: &Value) -> Vec<String> {
    let mut labels = Vec::new();
    let collect_arr = |arr: &[Value], out: &mut Vec<String>| {
        for item in arr {
            match item {
                Value::String(s) => push_normalized_label(out, s),
                Value::Object(map) => {
                    if let Some(name) = map.get("name").and_then(|v| v.as_str()) {
                        push_normalized_label(out, name);
                    }
                }
                _ => {}
            }
        }
    };
    if let Some(arr) = obj.get("labels").and_then(|v| v.as_array()) {
        collect_arr(arr, &mut labels);
    }
    for nested_key in ["issue", "data"] {
        if let Some(sub) = obj.get(nested_key).and_then(|v| v.as_object()) {
            if let Some(arr) = sub.get("labels").and_then(|v| v.as_array()) {
                collect_arr(arr, &mut labels);
            }
        }
    }
    labels
}

fn extract_web_url_from_obj(obj: &Value) -> Option<String> {
    for key in [
        "html_url",
        "htmlUrl",
        "url",
        "issue_url",
        "issueUrl",
        "pr_url",
        "prUrl",
    ] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if parse_issue_url(trimmed).is_some() || parse_pr_url(trimmed).is_some() {
                return Some(truncate_chars(trimmed, MAX_URL_CHARS));
            }
        }
    }
    None
}

fn parse_gh_issue_cmd(
    subcmd: &str,
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    let mut url: Option<String> = None;
    let mut number: Option<u64> = None;
    let mut title: Option<String> = None;
    let mut milestone: (Option<u64>, Option<String>) = (None, None);
    let mut labels: Vec<String> = Vec::new();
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
        if t == "--title" || t == "-t" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.text.trim();
                if !trimmed.is_empty() {
                    title = Some(truncate_chars(trimmed, MAX_TITLE_CHARS));
                }
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--title=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                title = Some(truncate_chars(trimmed, MAX_TITLE_CHARS));
            }
            i += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("-t").filter(|v| !v.is_empty() && subcmd == "create") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                title = Some(truncate_chars(trimmed, MAX_TITLE_CHARS));
            }
            i += 1;
            continue;
        }
        if t == "--url" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.text.trim();
                if !trimmed.is_empty() {
                    url = Some(truncate_chars(trimmed, MAX_URL_CHARS));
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
                milestone = parse_milestone_value(&val.text);
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--milestone=") {
            milestone = parse_milestone_value(val);
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-m").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            milestone = parse_milestone_value(val);
            i += 1;
            continue;
        }
        if t == "--label" || t == "-l" || t == "--add-label" {
            if let Some(val) = args.get(i + 1) {
                push_csv_labels(&mut labels, &val.text);
            }
            i += 2;
            continue;
        }
        if let Some(val) = t
            .strip_prefix("--label=")
            .or_else(|| t.strip_prefix("--add-label="))
        {
            push_csv_labels(&mut labels, val);
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-l").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            push_csv_labels(&mut labels, val);
            i += 1;
            continue;
        }
        if matches!(
            t,
            "--body"
                | "-b"
                | "--body-file"
                | "-F"
                | "--assignee"
                | "-a"
                | "--project"
                | "-p"
                | "--template"
                | "-T"
                | "--remove-label"
                | "--add-assignee"
                | "--remove-assignee"
                | "--add-project"
                | "--remove-project"
                | "--recover"
        ) {
            i += 2;
            continue;
        }
        if subcmd == "edit" && !saw_positional && !t.starts_with('-') {
            saw_positional = true;
            if t.bytes().all(|b| b.is_ascii_digit()) {
                number = t.parse::<u64>().ok().filter(|&n| n >= 1);
            } else if let Some((parsed_repo, parsed_num)) = parse_issue_url(t) {
                url = Some(truncate_chars(t.trim(), MAX_URL_CHARS));
                number = Some(parsed_num);
                if repo.is_none() {
                    repo = Some(parsed_repo);
                }
            }
        }
        i += 1;
    }

    if let Some((resp_url, resp_repo, resp_num)) = extract_first_issue_url_from_value(response) {
        if subcmd == "create" || url.is_none() {
            url = Some(resp_url);
        }
        if subcmd == "create" || number.is_none() {
            number = Some(resp_num);
        }
        if repo.is_none() {
            repo = Some(resp_repo);
        }
    }
    if let Some(resp_obj) = response.and_then(extract_response_json_object) {
        for lbl in extract_labels_from_obj(&resp_obj) {
            push_normalized_label(&mut labels, &lbl);
        }
    }
    if let Some(ref u) = url {
        if let Some((parsed_repo, parsed_num)) = parse_issue_url(u) {
            if repo.is_none() {
                repo = Some(parsed_repo);
            }
            if number.is_none() {
                number = Some(parsed_num);
            }
        }
    }
    if repo.is_none() {
        repo = default_repo.and_then(normalize_repo);
    }

    let mut events = vec![IssueToolEvent::IssueFiledOrLinked {
        number,
        repo: repo.clone(),
        url: url.clone(),
        title,
    }];
    if milestone.0.is_some() || milestone.1.is_some() {
        events.push(IssueToolEvent::MilestoneAssigned {
            target_number: number,
            repo: repo.clone(),
            url: url.clone(),
            milestone_number: milestone.0,
            milestone_title: milestone.1.clone(),
        });
    }
    if !labels.is_empty() {
        events.push(IssueToolEvent::IssueMetadataObserved {
            number,
            repo,
            url,
            labels,
            milestone_number: milestone.0,
            milestone_title: milestone.1,
        });
    }
    events
}

fn parse_gh_issue_view_cmd(
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    let mut url: Option<String> = None;
    let mut number: Option<u64> = None;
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
        if matches!(t, "--json" | "-q" | "--jq" | "-t" | "--template") {
            i += 2;
            continue;
        }
        if !saw_positional && !t.starts_with('-') {
            saw_positional = true;
            if t.bytes().all(|b| b.is_ascii_digit()) {
                number = t.parse::<u64>().ok().filter(|&n| n >= 1);
            } else if let Some((parsed_repo, parsed_num)) = parse_issue_url(t) {
                url = Some(truncate_chars(t.trim(), MAX_URL_CHARS));
                number = Some(parsed_num);
                if repo.is_none() {
                    repo = Some(parsed_repo);
                }
            }
        }
        i += 1;
    }

    let Some(resp_obj) = response.and_then(extract_response_json_object) else {
        return Vec::new();
    };
    let labels = extract_labels_from_obj(&resp_obj);
    let (ms_num, ms_title) = extract_milestone_from_obj(&resp_obj);
    if labels.is_empty() && ms_num.is_none() && ms_title.is_none() {
        return Vec::new();
    }

    let (r_num, r_repo, _, _) = extract_issue_fields_from_obj(&resp_obj);
    let r_web_url = extract_web_url_from_obj(&resp_obj).filter(|u| parse_issue_url(u).is_some());
    if url.is_none() {
        url = r_web_url;
    }
    if number.is_none() {
        number = r_num;
    }
    if repo.is_none() {
        repo = r_repo;
    }
    if let Some(ref u) = url {
        if let Some((parsed_repo, parsed_num)) = parse_issue_url(u) {
            if repo.is_none() {
                repo = Some(parsed_repo);
            }
            if number.is_none() {
                number = Some(parsed_num);
            }
        }
    }
    if repo.is_none() {
        repo = default_repo.and_then(normalize_repo);
    }
    if number.is_none() && url.is_none() {
        return Vec::new();
    }

    vec![IssueToolEvent::IssueMetadataObserved {
        number,
        repo,
        url,
        labels,
        milestone_number: ms_num,
        milestone_title: ms_title,
    }]
}

fn parse_gh_project_item_add(args: &[ShellToken]) -> Option<IssueToolEvent> {
    let mut url: Option<String> = None;
    let mut i = 0usize;

    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
        }
        if t == "--url" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.text.trim();
                if !trimmed.is_empty() {
                    url = Some(truncate_chars(trimmed, MAX_URL_CHARS));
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
            "--owner" | "--format" | "-q" | "--jq" | "-t" | "--template"
        ) {
            i += 2;
            continue;
        }
        i += 1;
    }

    let raw_url = url?;
    let (repo, number) = parse_issue_url(&raw_url)?;
    Some(IssueToolEvent::BoardItemAdded {
        number: Some(number),
        repo: Some(repo),
        url: Some(raw_url),
    })
}

fn parse_gh_pr_cmd(
    subcmd: &str,
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    let mut body: Option<String> = None;
    let mut milestone: (Option<u64>, Option<String>) = (None, None);
    let mut pr_number: Option<u64> = None;
    let mut pr_url: Option<String> = None;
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
        if t == "--milestone" || t == "-m" {
            if let Some(val) = args.get(i + 1) {
                milestone = parse_milestone_value(&val.text);
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--milestone=") {
            milestone = parse_milestone_value(val);
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("-m").filter(|v| !v.is_empty()) {
            let val = rest.strip_prefix('=').unwrap_or(rest);
            milestone = parse_milestone_value(val);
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
                | "--template"
                | "-T"
                | "--add-label"
                | "--remove-label"
                | "--add-assignee"
                | "--remove-assignee"
                | "--add-reviewer"
                | "--remove-reviewer"
                | "--add-project"
                | "--remove-project"
        ) {
            i += 2;
            continue;
        }
        if subcmd == "edit" && !saw_positional && !t.starts_with('-') {
            saw_positional = true;
            if t.bytes().all(|b| b.is_ascii_digit()) {
                pr_number = t.parse::<u64>().ok().filter(|&n| n >= 1);
            } else if let Some((parsed_repo, parsed_num)) = parse_pr_url(t) {
                pr_url = Some(truncate_chars(t.trim(), MAX_URL_CHARS));
                pr_number = Some(parsed_num);
                if repo.is_none() {
                    repo = Some(parsed_repo);
                }
            }
        }
        i += 1;
    }

    if let Some((resp_url, resp_repo, resp_num)) = extract_first_pr_url_from_value(response) {
        if subcmd == "create" || pr_url.is_none() {
            pr_url = Some(resp_url);
        }
        if subcmd == "create" || pr_number.is_none() {
            pr_number = Some(resp_num);
        }
        if repo.is_none() {
            repo = Some(resp_repo);
        }
    }
    if repo.is_none() {
        repo = default_repo.and_then(normalize_repo);
    }

    let mut events = Vec::new();
    if let Some(ref b) = body {
        let refs = extract_closes_refs(b);
        if !refs.is_empty() {
            events.push(IssueToolEvent::PrBodyReferences { refs });
        }
    }
    if milestone.0.is_some() || milestone.1.is_some() {
        events.push(IssueToolEvent::MilestoneAssigned {
            target_number: pr_number,
            repo,
            url: pr_url,
            milestone_number: milestone.0,
            milestone_title: milestone.1,
        });
    }
    events
}

fn is_owner_repo_placeholder(owner: &str, repo: &str) -> bool {
    (owner.eq_ignore_ascii_case("{owner}") && repo.eq_ignore_ascii_case("{repo}"))
        || (owner.eq_ignore_ascii_case(":owner") && repo.eq_ignore_ascii_case(":repo"))
}

fn resolve_endpoint_owner_repo(
    owner: &str,
    repo: &str,
    default_repo: Option<&str>,
) -> Option<String> {
    if is_owner_repo_placeholder(owner, repo) {
        return default_repo.and_then(normalize_repo);
    }
    if !is_valid_github_ident(owner) || !is_valid_github_ident(repo) {
        return None;
    }
    Some(truncate_chars(
        &format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
        MAX_REPO_CHARS,
    ))
}

fn parse_repos_issue_endpoint_with_fallback(
    endpoint: &str,
    default_repo: Option<&str>,
) -> Option<(String, u64)> {
    let clean = endpoint
        .trim()
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() != 5 || parts[0] != "repos" || parts[3] != "issues" {
        return None;
    }
    let normalized_repo = resolve_endpoint_owner_repo(parts[1], parts[2], default_repo)?;
    let num_str = parts[4];
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = num_str.parse::<u64>().ok().filter(|&n| n >= 1)?;
    Some((normalized_repo, num))
}

fn parse_gh_api_milestone_assign(
    args: &[ShellToken],
    response: Option<&Value>,
    default_repo: Option<&str>,
) -> Option<IssueToolEvent> {
    let mut method: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut milestone: (Option<u64>, Option<String>) = (None, None);
    let mut i = 0usize;

    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
        }
        if t == "-X" || t == "--method" {
            if let Some(val) = args.get(i + 1) {
                method = Some(val.text.trim().to_ascii_uppercase());
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--method=") {
            method = Some(val.trim().to_ascii_uppercase());
            i += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("-X").filter(|v| !v.is_empty()) {
            method = Some(val.trim().to_ascii_uppercase());
            i += 1;
            continue;
        }
        if matches!(t, "-F" | "-f" | "--field" | "--raw-field") {
            if let Some(val) = args.get(i + 1) {
                if let Some(raw_ms) = val.text.strip_prefix("milestone=") {
                    milestone = parse_milestone_value(raw_ms);
                }
            }
            i += 2;
            continue;
        }
        if let Some(kv) = t
            .strip_prefix("--field=")
            .or_else(|| t.strip_prefix("--raw-field="))
            .or_else(|| t.strip_prefix("-F").filter(|v| !v.is_empty()))
            .or_else(|| t.strip_prefix("-f").filter(|v| !v.is_empty()))
        {
            if let Some(raw_ms) = kv.strip_prefix("milestone=") {
                milestone = parse_milestone_value(raw_ms);
            }
            i += 1;
            continue;
        }
        if matches!(
            t,
            "-H" | "--header"
                | "-q"
                | "--jq"
                | "-t"
                | "--template"
                | "--hostname"
                | "--input"
                | "--cache"
                | "-p"
                | "--preview"
        ) {
            i += 2;
            continue;
        }
        if endpoint.is_none() && !t.starts_with('-') {
            endpoint = Some(t.to_string());
        }
        i += 1;
    }

    if method.as_deref() != Some("PATCH") {
        return None;
    }
    let (repo, target_number) =
        parse_repos_issue_endpoint_with_fallback(endpoint.as_deref()?, default_repo)?;
    if milestone.0.is_none() && milestone.1.is_none() {
        return None;
    }

    let mut url: Option<String> = None;
    if let Some(resp_obj) = response.and_then(extract_response_json_object) {
        url = extract_web_url_from_obj(&resp_obj);
        let resp_ms = extract_milestone_from_obj(&resp_obj);
        milestone = merge_milestone_pair(milestone, resp_ms);
    }

    Some(IssueToolEvent::MilestoneAssigned {
        target_number: Some(target_number),
        repo: Some(repo),
        url,
        milestone_number: milestone.0,
        milestone_title: milestone.1,
    })
}

fn strip_gh_prefix_tokens(segment: &str) -> Option<(Vec<ShellToken>, usize, Option<String>)> {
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

    Some((raw_tokens, idx, global_repo))
}

fn detect_gh_issue_segment_events(
    segment: &str,
    response: Option<&Value>,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    let Some((raw_tokens, idx, global_repo)) = strip_gh_prefix_tokens(segment) else {
        return Vec::new();
    };
    let Some(group) = raw_tokens.get(idx).map(|t| t.text.as_str()) else {
        return Vec::new();
    };

    if group == "api" {
        return parse_gh_api_milestone_assign(&raw_tokens[idx + 1..], response, default_repo)
            .into_iter()
            .collect();
    }

    let Some(subcmd) = raw_tokens.get(idx + 1).map(|t| t.text.as_str()) else {
        return Vec::new();
    };
    let args = &raw_tokens[idx + 2..];

    match (group, subcmd) {
        ("issue", "create") | ("issue", "edit") => {
            parse_gh_issue_cmd(subcmd, args, global_repo, response, default_repo)
        }
        ("issue", "view") => parse_gh_issue_view_cmd(args, global_repo, response, default_repo),
        ("project", "item-add") => parse_gh_project_item_add(args).into_iter().collect(),
        ("pr", "create") | ("pr", "edit") => {
            parse_gh_pr_cmd(subcmd, args, global_repo, response, default_repo)
        }
        _ => Vec::new(),
    }
}

/// Detect all GitHub issue, project board, PR closing-reference, and milestone events
/// from a completed tool call, resolving `{owner}/{repo}` / `:owner/:repo` placeholders
/// against `default_repo`. Returns an empty vec when `has_error == true` or when
/// a shell clause is unsafe/unexecuted.
pub fn detect_issue_tool_events_with_repo(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
    default_repo: Option<&str>,
) -> Vec<IssueToolEvent> {
    if has_error {
        return Vec::new();
    }
    let norm = normalize_tool_name(tool_name);
    let empty_obj = Value::Object(serde_json::Map::new());
    let args_val = args.unwrap_or(&empty_obj);

    if is_shell_tool(&norm) {
        let cmd = ["CommandLine", "command", "cmd"]
            .iter()
            .find_map(|k| args_val.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty() {
            return Vec::new();
        }
        let Some(segments) = safe_issue_shell_segments(cmd) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        for seg in segments {
            events.extend(detect_gh_issue_segment_events(&seg, response, default_repo));
        }
        return events;
    }

    // Unwrap Antigravity deferred MCP wrapper (`mcp_t3-code_tool_call` / `tool_call`).
    if norm == "tool_call" {
        let Some(inner_name) = args_val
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
        let parsed_inner_args = match args_val.get("arguments") {
            Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
                Ok(v) => v,
                Err(_) => return Vec::new(),
            },
            Some(v @ Value::Object(_)) => v.clone(),
            _ => Value::Object(serde_json::Map::new()),
        };
        return detect_issue_tool_events_with_repo(
            inner_name,
            Some(&parsed_inner_args),
            response,
            false,
            default_repo,
        );
    }

    match norm.as_str() {
        "create_issue" | "link_issue" => {
            let resp_obj = parse_response_obj(response);
            let (r_num, r_repo, r_url, r_title) = resp_obj
                .as_ref()
                .map(extract_issue_fields_from_obj)
                .unwrap_or((None, None, None, None));
            let (a_num, a_repo, a_url, a_title) = extract_issue_fields_from_obj(args_val);

            let mut url = r_url.or(a_url);
            let mut number = r_num.or(a_num);
            let mut repo = r_repo.or(a_repo);
            let title = r_title.or(a_title);

            if url.is_none() {
                if let Some((txt_url, txt_repo, txt_num)) =
                    extract_first_issue_url_from_value(response)
                {
                    url = Some(txt_url);
                    if number.is_none() {
                        number = Some(txt_num);
                    }
                    if repo.is_none() {
                        repo = Some(txt_repo);
                    }
                }
            }
            if let Some(ref u) = url {
                if let Some((parsed_repo, parsed_num)) = parse_issue_url(u) {
                    // Reject conflicting explicit repo/number vs canonical URL.
                    if let Some(explicit_num) = number {
                        if explicit_num != parsed_num {
                            return Vec::new();
                        }
                    } else {
                        number = Some(parsed_num);
                    }
                    if let Some(ref explicit_repo) = repo {
                        if !explicit_repo.eq_ignore_ascii_case(&parsed_repo) {
                            return Vec::new();
                        }
                    } else {
                        repo = Some(parsed_repo);
                    }
                }
            }
            if repo.is_none() {
                repo = default_repo.and_then(normalize_repo);
            }

            if number.is_none() && repo.is_none() && url.is_none() && title.is_none() {
                return Vec::new();
            }
            let r_ms = resp_obj
                .as_ref()
                .map(extract_milestone_from_obj)
                .unwrap_or((None, None));
            let a_ms = extract_milestone_from_obj(args_val);
            let (ms_num, ms_title) = merge_milestone_pair(r_ms, a_ms);

            let mut labels: Vec<String> = Vec::new();
            if let Some(ref ro) = resp_obj {
                for lbl in extract_labels_from_obj(ro) {
                    push_normalized_label(&mut labels, &lbl);
                }
            }
            for lbl in extract_labels_from_obj(args_val) {
                push_normalized_label(&mut labels, &lbl);
            }

            let mut events = vec![IssueToolEvent::IssueFiledOrLinked {
                number,
                repo: repo.clone(),
                url: url.clone(),
                title,
            }];
            if ms_num.is_some() || ms_title.is_some() {
                events.push(IssueToolEvent::MilestoneAssigned {
                    target_number: number,
                    repo: repo.clone(),
                    url: url.clone(),
                    milestone_number: ms_num,
                    milestone_title: ms_title.clone(),
                });
            }
            if !labels.is_empty() {
                events.push(IssueToolEvent::IssueMetadataObserved {
                    number,
                    repo,
                    url,
                    labels,
                    milestone_number: ms_num,
                    milestone_title: ms_title,
                });
            }
            events
        }
        "pull_request_create" => {
            let mut events = Vec::new();
            if let Some(body) = args_val.get("body").and_then(|v| v.as_str()) {
                let refs = extract_closes_refs(body);
                if !refs.is_empty() {
                    events.push(IssueToolEvent::PrBodyReferences { refs });
                }
            }

            let resp_obj = parse_response_obj(response);
            let r_ms = resp_obj
                .as_ref()
                .map(extract_milestone_from_obj)
                .unwrap_or((None, None));
            let a_ms = extract_milestone_from_obj(args_val);
            let (ms_num, ms_title) = merge_milestone_pair(r_ms, a_ms);
            if ms_num.is_some() || ms_title.is_some() {
                let (mut pr_url, mut pr_repo, mut pr_num) =
                    match extract_first_pr_url_from_value(response) {
                        Some((u, r, n)) => (Some(u), Some(r), Some(n)),
                        None => (None, None, None),
                    };
                if pr_num.is_none() {
                    pr_num = resp_obj
                        .as_ref()
                        .and_then(|o| {
                            ["number", "pr_number", "prNumber"]
                                .iter()
                                .find_map(|k| o.get(*k).and_then(extract_positive_u64))
                        })
                        .or_else(|| {
                            ["number", "pr_number", "prNumber"]
                                .iter()
                                .find_map(|k| args_val.get(*k).and_then(extract_positive_u64))
                        });
                }
                if pr_repo.is_none() {
                    pr_repo = resp_obj
                        .as_ref()
                        .and_then(extract_repo_field)
                        .or_else(|| extract_repo_field(args_val))
                        .or_else(|| default_repo.and_then(normalize_repo));
                }
                if pr_url.is_none() {
                    pr_url = resp_obj
                        .as_ref()
                        .and_then(extract_url_field)
                        .or_else(|| extract_url_field(args_val));
                }
                events.push(IssueToolEvent::MilestoneAssigned {
                    target_number: pr_num,
                    repo: pr_repo,
                    url: pr_url,
                    milestone_number: ms_num,
                    milestone_title: ms_title,
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

/// Detect all GitHub issue, project board, PR closing-reference, and milestone events
/// from a completed tool call. Returns an empty vec when `has_error == true` or when
/// a shell clause is unsafe/unexecuted.
pub fn detect_issue_tool_events(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
) -> Vec<IssueToolEvent> {
    detect_issue_tool_events_with_repo(tool_name, args, response, has_error, None)
}

/// Detect a GitHub issue, project board, PR closing-reference, or milestone event from a tool call.
/// Returns `None` when `has_error == true` or when the shell clause is unsafe/unexecuted.
pub fn detect_issue_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
) -> Option<IssueToolEvent> {
    let events = detect_issue_tool_events(tool_name, args, response, has_error);
    if events.is_empty() {
        return None;
    }
    events
        .iter()
        .rev()
        .find(|ev| {
            !matches!(
                ev,
                IssueToolEvent::MilestoneAssigned { .. }
                    | IssueToolEvent::IssueMetadataObserved { .. }
            )
        })
        .cloned()
        .or_else(|| events.into_iter().last())
}

fn resolve_target(
    number: Option<u64>,
    repo: Option<String>,
    url: Option<String>,
) -> (Option<u64>, String, String) {
    let clean_url = url
        .map(|u| truncate_chars(u.trim(), MAX_URL_CHARS))
        .unwrap_or_default();
    let parsed = if clean_url.is_empty() {
        None
    } else {
        parse_issue_url(&clean_url)
    };
    let resolved_num = number
        .filter(|&n| n >= 1)
        .or_else(|| parsed.as_ref().map(|(_, n)| *n));
    let resolved_repo = repo
        .as_deref()
        .and_then(normalize_repo)
        .or_else(|| parsed.map(|(r, _)| r))
        .unwrap_or_default();
    (resolved_num, resolved_repo, clean_url)
}

fn find_matching_issue_idx(
    linked: &[LinkedIssue],
    number: Option<u64>,
    repo: &str,
    url: &str,
) -> Option<usize> {
    linked.iter().position(|item| {
        if !url.is_empty() && !item.url.is_empty() && item.url.eq_ignore_ascii_case(url) {
            return true;
        }
        if let Some(num) = number {
            if item.number == num {
                if !repo.is_empty() && !item.repo.is_empty() {
                    return item.repo.eq_ignore_ascii_case(repo);
                }
                if !url.is_empty() && !item.url.is_empty() && !item.url.eq_ignore_ascii_case(url) {
                    return false;
                }
                return true;
            }
        }
        false
    })
}

fn apply_milestone_fields(
    cur_num: &mut Option<u64>,
    cur_title: &mut String,
    new_num: Option<u64>,
    new_title: Option<&str>,
) -> bool {
    let clean_num = new_num.filter(|&n| n >= 1);
    let clean_title = new_title
        .map(|s| truncate_chars(&collapse_single_line(s), MAX_MILESTONE_TITLE_CHARS))
        .filter(|s| {
            !s.is_empty() && !s.eq_ignore_ascii_case("none") && !s.eq_ignore_ascii_case("null")
        });

    match (clean_num, clean_title) {
        (Some(n), Some(t)) => {
            *cur_num = Some(n);
            *cur_title = t;
            true
        }
        (Some(n), None) => {
            if *cur_num != Some(n) {
                cur_title.clear();
            }
            *cur_num = Some(n);
            true
        }
        (None, Some(t)) => {
            if !cur_title.eq_ignore_ascii_case(&t) {
                *cur_num = None;
            }
            *cur_title = t;
            true
        }
        (None, None) => false,
    }
}

/// Apply a normalized `IssueToolEvent` to `IssueTracking` (upsert/dedup + timestamps).
pub fn apply_issue_event(tracking: &mut IssueTracking, event: IssueToolEvent) {
    let now = now_secs();
    match event {
        IssueToolEvent::IssueFiledOrLinked {
            number,
            repo,
            url,
            title,
        } => {
            let (resolved_num, resolved_repo, clean_url) = resolve_target(number, repo, url);
            let clean_title = title
                .map(|t| truncate_chars(t.trim(), MAX_TITLE_CHARS))
                .unwrap_or_default();

            if let Some(idx) =
                find_matching_issue_idx(&tracking.linked, resolved_num, &resolved_repo, &clean_url)
            {
                let item = &mut tracking.linked[idx];
                if item.repo.is_empty() && !resolved_repo.is_empty() {
                    item.repo = resolved_repo;
                }
                if !clean_url.is_empty() {
                    item.url = clean_url;
                }
                if !clean_title.is_empty() {
                    item.title = clean_title;
                }
                if item.status.is_empty() {
                    item.status = "open".to_string();
                }
                item.updated_at = now;
                tracking.last_updated_at = now;
            } else if let Some(num) = resolved_num {
                tracking.linked.push(LinkedIssue {
                    number: num,
                    repo: resolved_repo,
                    url: clean_url,
                    title: clean_title,
                    status: "open".to_string(),
                    board_added: false,
                    milestone: String::new(),
                    milestone_number: None,
                    labels: Vec::new(),
                    updated_at: now,
                });
                tracking.last_updated_at = now;
            }
        }
        IssueToolEvent::BoardItemAdded { number, repo, url } => {
            let (resolved_num, resolved_repo, clean_url) = resolve_target(number, repo, url);
            if let Some(idx) =
                find_matching_issue_idx(&tracking.linked, resolved_num, &resolved_repo, &clean_url)
            {
                let item = &mut tracking.linked[idx];
                item.board_added = true;
                if item.repo.is_empty() && !resolved_repo.is_empty() {
                    item.repo = resolved_repo;
                }
                if item.url.is_empty() && !clean_url.is_empty() {
                    item.url = clean_url;
                }
                item.updated_at = now;
                tracking.last_updated_at = now;
            } else if let Some(num) = resolved_num {
                tracking.linked.push(LinkedIssue {
                    number: num,
                    repo: resolved_repo,
                    url: clean_url,
                    title: String::new(),
                    status: "open".to_string(),
                    board_added: true,
                    milestone: String::new(),
                    milestone_number: None,
                    labels: Vec::new(),
                    updated_at: now,
                });
                tracking.last_updated_at = now;
            }
        }
        IssueToolEvent::PrBodyReferences { refs } => {
            let prev_len = tracking.pr_closes_refs.len();
            let mut changed = false;
            for r in refs {
                if r >= 1 {
                    tracking.pr_closes_refs.push(r);
                    changed = true;
                }
            }
            if changed {
                tracking.pr_closes_refs.sort_unstable();
                tracking.pr_closes_refs.dedup();
                if tracking.pr_closes_refs.len() != prev_len || !tracking.pr_closes_refs.is_empty() {
                    tracking.last_updated_at = now;
                }
            }
        }
        IssueToolEvent::MilestoneAssigned {
            target_number,
            repo,
            url,
            milestone_number,
            milestone_title,
        } => {
            let changed_tracking = apply_milestone_fields(
                &mut tracking.milestone_number,
                &mut tracking.milestone,
                milestone_number,
                milestone_title.as_deref(),
            );
            if !changed_tracking {
                return;
            }
            let (resolved_num, resolved_repo, clean_url) =
                resolve_target(target_number, repo, url);
            let is_pr_url = !clean_url.is_empty() && parse_pr_url(&clean_url).is_some();
            if !is_pr_url {
                if let Some(idx) = find_matching_issue_idx(
                    &tracking.linked,
                    resolved_num,
                    &resolved_repo,
                    &clean_url,
                ) {
                    let item = &mut tracking.linked[idx];
                    apply_milestone_fields(
                        &mut item.milestone_number,
                        &mut item.milestone,
                        milestone_number,
                        milestone_title.as_deref(),
                    );
                    if item.repo.is_empty() && !resolved_repo.is_empty() {
                        item.repo = resolved_repo;
                    }
                    item.updated_at = now;
                }
            }
            tracking.last_updated_at = now;
        }
        IssueToolEvent::IssueMetadataObserved {
            number,
            repo,
            url,
            labels,
            milestone_number,
            milestone_title,
        } => {
            let (resolved_num, resolved_repo, clean_url) = resolve_target(number, repo, url);
            let Some(idx) =
                find_matching_issue_idx(&tracking.linked, resolved_num, &resolved_repo, &clean_url)
            else {
                return;
            };
            let item = &mut tracking.linked[idx];
            let mut changed = false;
            for raw_lbl in labels {
                if item.labels.len() >= MAX_LABELS_PER_ISSUE {
                    break;
                }
                if let Some(norm) = normalize_label_str(&raw_lbl) {
                    if !item.labels.iter().any(|e| e.eq_ignore_ascii_case(&norm)) {
                        item.labels.push(norm);
                        changed = true;
                    }
                }
            }
            if apply_milestone_fields(
                &mut item.milestone_number,
                &mut item.milestone,
                milestone_number,
                milestone_title.as_deref(),
            ) {
                changed = true;
            }
            if item.repo.is_empty() && !resolved_repo.is_empty() {
                item.repo = resolved_repo;
                changed = true;
            }
            if item.url.is_empty() && !clean_url.is_empty() {
                item.url = clean_url;
                changed = true;
            }
            if changed {
                item.updated_at = now;
                tracking.last_updated_at = now;
            }
        }
    }
}

/// Evaluate whether stopping must be blocked until a GitHub issue is linked or referenced.
pub fn evaluate_issue_gate(tracking: &IssueTracking, require_issue_link: bool) -> Option<String> {
    if !require_issue_link {
        return None;
    }
    if tracking.linked.is_empty() && tracking.pr_closes_refs.is_empty() {
        Some(
            "issue link required before stopping — create or link an issue (create_issue/link_issue, gh issue create, or Closes #<n> in PR body)"
                .to_string(),
        )
    } else {
        None
    }
}

/// Cached metadata for a single GitHub repository milestone.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MilestoneInfo {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub due_on: String,
    pub open_issues: u64,
    pub closed_issues: u64,
    pub description: String,
}

/// Per-repository cached milestones entry in `_milestones_cache.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RepoMilestones {
    pub repo: String,
    pub milestones: Vec<MilestoneInfo>,
    pub updated_at: f64,
}

impl RepoMilestones {
    pub fn has_open_milestones(&self) -> bool {
        self.milestones
            .iter()
            .any(|m| m.number >= 1 && (m.state.is_empty() || m.state.eq_ignore_ascii_case("open")))
    }

    pub fn is_stale(&self, now: f64, ttl_secs: u64) -> bool {
        self.updated_at <= 0.0 || (now - self.updated_at) > ttl_secs as f64
    }
}

/// Persistent multi-repo milestone cache (`_milestones_cache.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MilestoneCache {
    pub schema_version: u32,
    pub updated_at: f64,
    pub repos: Vec<RepoMilestones>,
}

impl Default for MilestoneCache {
    fn default() -> Self {
        Self {
            schema_version: MILESTONE_SCHEMA_VERSION,
            updated_at: 0.0,
            repos: Vec::new(),
        }
    }
}

impl MilestoneCache {
    pub fn find_repo(&self, repo: &str) -> Option<&RepoMilestones> {
        let norm = normalize_repo(repo)?;
        self.repos
            .iter()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm))
    }
}

fn sanitize_milestone_info(mut info: MilestoneInfo) -> Option<MilestoneInfo> {
    if info.number == 0 {
        return None;
    }
    info.title = truncate_chars(&collapse_single_line(&info.title), MAX_MILESTONE_TITLE_CHARS);
    if info.title.is_empty() {
        return None;
    }
    let st = info.state.trim().to_ascii_lowercase();
    info.state = if st.is_empty() {
        "open".to_string()
    } else {
        truncate_chars(&st, 16)
    };
    info.due_on = truncate_chars(info.due_on.trim(), MAX_DUE_ON_CHARS);
    info.description = truncate_chars(
        &collapse_single_line(&info.description),
        MAX_MILESTONE_DESC_CHARS,
    );
    Some(info)
}

fn normalize_milestones_vec(milestones: Vec<MilestoneInfo>) -> Vec<MilestoneInfo> {
    let mut cleaned: Vec<MilestoneInfo> = milestones
        .into_iter()
        .filter_map(sanitize_milestone_info)
        .collect();
    cleaned.sort_by_key(|m| m.number);
    let mut deduped: Vec<MilestoneInfo> = Vec::with_capacity(cleaned.len());
    for item in cleaned {
        if let Some(last) = deduped.last_mut() {
            if last.number == item.number {
                *last = item;
                continue;
            }
        }
        deduped.push(item);
    }
    if deduped.len() > MAX_MILESTONES_PER_REPO {
        deduped.truncate(MAX_MILESTONES_PER_REPO);
    }
    deduped
}

fn evict_excess_repos(cache: &mut MilestoneCache) {
    while cache.repos.len() > MAX_CACHED_REPOS {
        if let Some((oldest_idx, _)) = cache
            .repos
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| a.updated_at.total_cmp(&b.updated_at))
        {
            cache.repos.remove(oldest_idx);
        } else {
            break;
        }
    }
}

/// Zero-subprocess bounded store for `_milestones_cache.json`.
#[derive(Debug, Clone)]
pub struct MilestoneCacheStore {
    path: PathBuf,
}

impl MilestoneCacheStore {
    pub fn new(state_dir: Option<&Path>) -> Self {
        let dir = resolve_state_dir(state_dir);
        Self {
            path: dir.join(MILESTONES_CACHE_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_unlocked(&self) -> Option<MilestoneCache> {
        let mut file = File::open(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_MILESTONE_CACHE_BYTES {
            return None;
        }
        let mut raw = String::new();
        file.read_to_string(&mut raw).ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        let mut cache: MilestoneCache = serde_json::from_str(&raw).ok()?;
        if cache.schema_version != 0 && cache.schema_version != MILESTONE_SCHEMA_VERSION {
            return None;
        }
        if cache.schema_version == 0 {
            cache.schema_version = MILESTONE_SCHEMA_VERSION;
        }
        Some(cache)
    }

    /// Fast, bounded, fail-open read of `_milestones_cache.json`. Never spawns subprocesses.
    pub fn load(&self) -> Option<MilestoneCache> {
        self.load_unlocked()
    }

    fn apply_repo_upsert(
        cache: &mut MilestoneCache,
        norm_repo: String,
        milestones: Vec<MilestoneInfo>,
    ) {
        let now = now_secs();
        let normalized = normalize_milestones_vec(milestones);
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            entry.milestones = normalized;
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoMilestones {
                repo: norm_repo,
                milestones: normalized,
                updated_at: now,
            });
            evict_excess_repos(cache);
        }
        cache.schema_version = MILESTONE_SCHEMA_VERSION;
        cache.updated_at = now;
    }

    fn apply_single_upsert(
        cache: &mut MilestoneCache,
        norm_repo: String,
        milestone: MilestoneInfo,
    ) -> bool {
        let Some(clean_ms) = sanitize_milestone_info(milestone) else {
            return false;
        };
        let now = now_secs();
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            if let Some(existing) = entry
                .milestones
                .iter_mut()
                .find(|m| m.number == clean_ms.number)
            {
                *existing = clean_ms;
            } else {
                entry.milestones.push(clean_ms);
            }
            entry.milestones = normalize_milestones_vec(std::mem::take(&mut entry.milestones));
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoMilestones {
                repo: norm_repo,
                milestones: vec![clean_ms],
                updated_at: now,
            });
            evict_excess_repos(cache);
        }
        cache.schema_version = MILESTONE_SCHEMA_VERSION;
        cache.updated_at = now;
        true
    }

    /// Locked read-modify-write replacing cached milestones for `repo`.
    pub fn upsert_repo(
        &self,
        repo: &str,
        milestones: Vec<MilestoneInfo>,
    ) -> io::Result<MilestoneCache> {
        let norm_repo = normalize_repo(repo).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid repository identifier")
        })?;
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "milestone cache lock busy")
        })?;
        let mut cache = self.load_unlocked().unwrap_or_default();
        Self::apply_repo_upsert(&mut cache, norm_repo, milestones);
        atomic_write_json(&self.path, &cache)?;
        Ok(cache)
    }

    /// Locked read-modify-write upserting a single milestone entry for `repo` (for CLI commands).
    pub fn upsert_single(
        &self,
        repo: &str,
        milestone: MilestoneInfo,
    ) -> io::Result<MilestoneCache> {
        let norm_repo = normalize_repo(repo).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid repository identifier")
        })?;
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "milestone cache lock busy")
        })?;
        let mut cache = self.load_unlocked().unwrap_or_default();
        if !Self::apply_single_upsert(&mut cache, norm_repo, milestone) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid milestone metadata",
            ));
        }
        atomic_write_json(&self.path, &cache)?;
        Ok(cache)
    }

    /// Non-blocking locked read-modify-write for synchronous `PostToolUse` hooks.
    pub fn upsert_repo_nonblocking(&self, repo: &str, milestones: Vec<MilestoneInfo>) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        Self::apply_repo_upsert(&mut cache, norm_repo, milestones);
        atomic_write_json(&self.path, &cache).is_ok()
    }

    /// Non-blocking locked upsert of a single milestone entry for synchronous `PostToolUse` hooks.
    pub fn upsert_single_nonblocking(&self, repo: &str, milestone: MilestoneInfo) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        if !Self::apply_single_upsert(&mut cache, norm_repo, milestone) {
            return false;
        }
        atomic_write_json(&self.path, &cache).is_ok()
    }

    pub fn clear(&self) -> io::Result<bool> {
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "milestone cache lock busy")
        })?;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }
}

fn parse_milestone_info_from_json(val: &Value) -> Option<MilestoneInfo> {
    let obj = val.as_object()?;
    let number = obj.get("number").and_then(extract_positive_u64)?;
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    // Guard against non-milestone JSON objects (e.g., issues/PRs/arbitrary dicts).
    if obj.contains_key("pull_request")
        || obj.contains_key("draft")
        || obj.contains_key("merged_at")
    {
        return None;
    }
    let has_milestone_shape = obj.contains_key("open_issues")
        || obj.contains_key("closed_issues")
        || obj.contains_key("due_on")
        || obj
            .get("url")
            .and_then(|v| v.as_str())
            .map(|u| u.contains("/milestones/"))
            .unwrap_or(false)
        || obj
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(|u| u.contains("/milestone/"))
            .unwrap_or(false)
        || obj
            .get("state")
            .and_then(|v| v.as_str())
            .map(|s| s.eq_ignore_ascii_case("open") || s.eq_ignore_ascii_case("closed"))
            .unwrap_or(false);
    if !has_milestone_shape {
        return None;
    }

    let state = obj
        .get("state")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "open" || s == "closed")
        .unwrap_or_else(|| "open".to_string());
    let due_on = obj
        .get("due_on")
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s.trim(), MAX_DUE_ON_CHARS))
        .unwrap_or_default();
    let open_issues = obj
        .get("open_issues")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let closed_issues = obj
        .get("closed_issues")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let description = obj
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(&collapse_single_line(s), MAX_MILESTONE_DESC_CHARS))
        .unwrap_or_default();

    sanitize_milestone_info(MilestoneInfo {
        number,
        title: title.to_string(),
        state,
        due_on,
        open_issues,
        closed_issues,
        description,
    })
}

fn parse_repos_milestones_endpoint_with_fallback(
    endpoint: &str,
    default_repo: Option<&str>,
) -> Option<(String, Option<u64>)> {
    let clean = endpoint
        .trim()
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if (parts.len() != 4 && parts.len() != 5) || parts[0] != "repos" || parts[3] != "milestones" {
        return None;
    }
    let normalized_repo = resolve_endpoint_owner_repo(parts[1], parts[2], default_repo)?;
    let ms_num = if parts.len() == 5 {
        let num_str = parts[4];
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(num_str.parse::<u64>().ok().filter(|&n| n >= 1)?)
    } else {
        None
    };
    Some((normalized_repo, ms_num))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GhApiMilestonesTarget {
    repo: String,
    method: String,
    is_single_endpoint: bool,
}

fn detect_gh_api_milestones_target(
    segment: &str,
    default_repo: Option<&str>,
) -> Option<GhApiMilestonesTarget> {
    let (raw_tokens, idx, _) = strip_gh_prefix_tokens(segment)?;
    if raw_tokens.get(idx).map(|t| t.text.as_str()) != Some("api") {
        return None;
    }
    let args = &raw_tokens[idx + 1..];
    let mut explicit_method: Option<String> = None;
    let mut saw_field = false;
    let mut endpoint: Option<String> = None;
    let mut i = 0usize;

    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
        }
        if t == "-X" || t == "--method" {
            if let Some(val) = args.get(i + 1) {
                explicit_method = Some(val.text.trim().to_ascii_uppercase());
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--method=") {
            explicit_method = Some(val.trim().to_ascii_uppercase());
            i += 1;
            continue;
        }
        if let Some(val) = t.strip_prefix("-X").filter(|v| !v.is_empty()) {
            explicit_method = Some(val.trim().to_ascii_uppercase());
            i += 1;
            continue;
        }
        if matches!(t, "-F" | "-f" | "--field" | "--raw-field") {
            saw_field = true;
            i += 2;
            continue;
        }
        if t.starts_with("--field=")
            || t.starts_with("--raw-field=")
            || (t.starts_with("-F") && t.len() > 2)
            || (t.starts_with("-f") && t.len() > 2)
        {
            saw_field = true;
            i += 1;
            continue;
        }
        if matches!(
            t,
            "-H" | "--header"
                | "-q"
                | "--jq"
                | "-t"
                | "--template"
                | "--hostname"
                | "--input"
                | "--cache"
                | "-p"
                | "--preview"
        ) {
            i += 2;
            continue;
        }
        if endpoint.is_none() && !t.starts_with('-') {
            endpoint = Some(t.to_string());
        }
        i += 1;
    }

    let (repo, ms_num) =
        parse_repos_milestones_endpoint_with_fallback(endpoint.as_deref()?, default_repo)?;
    let method = explicit_method.unwrap_or_else(|| {
        if saw_field {
            "POST".to_string()
        } else {
            "GET".to_string()
        }
    });
    if !matches!(method.as_str(), "GET" | "POST" | "PATCH") {
        return None;
    }
    Some(GhApiMilestonesTarget {
        repo,
        method,
        is_single_endpoint: ms_num.is_some(),
    })
}

fn extract_milestone_json_payload(val: &Value) -> Option<Value> {
    match val {
        Value::Array(_) => Some(val.clone()),
        Value::String(raw) => extract_json_value_from_text(raw),
        Value::Object(map) => {
            if parse_milestone_info_from_json(val).is_some() {
                return Some(val.clone());
            }
            for key in [
                "structuredContent",
                "structured_content",
                "output",
                "stdout",
                "result",
                "data",
            ] {
                if let Some(inner) = map.get(key) {
                    if let Some(found) = extract_milestone_json_payload(inner) {
                        return Some(found);
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(found) = extract_milestone_json_payload(text_val) {
                            return Some(found);
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Passively update `_milestones_cache.json` when a completed `gh api` tool call targets
/// `repos/<owner>/<repo>/milestones` (resolving `{owner}/{repo}` / `:owner/:repo` against
/// `default_repo`). Zero subprocess calls; never overwrites cache on empty/malformed/non-milestone responses.
pub fn maybe_update_milestone_cache_from_tool_call_with_repo(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
    default_repo: Option<&str>,
) -> bool {
    if has_error {
        return false;
    }
    let norm = normalize_tool_name(tool_name);
    if !is_shell_tool(&norm) {
        return false;
    }
    let Some(args_val) = args else {
        return false;
    };
    let cmd = ["CommandLine", "command", "cmd"]
        .iter()
        .find_map(|k| args_val.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .unwrap_or("");
    if cmd.is_empty() {
        return false;
    }
    let Some(segments) = safe_issue_shell_segments(cmd) else {
        return false;
    };
    let Some(target) = segments
        .iter()
        .rev()
        .find_map(|seg| detect_gh_api_milestones_target(seg, default_repo))
    else {
        return false;
    };
    let Some(payload) = response.and_then(extract_milestone_json_payload) else {
        return false;
    };

    let store = MilestoneCacheStore::new(state_dir);
    match payload {
        Value::Array(items) => {
            if target.method != "GET" || target.is_single_endpoint || items.is_empty() {
                return false;
            }
            let parsed: Vec<MilestoneInfo> = items
                .iter()
                .filter_map(parse_milestone_info_from_json)
                .collect();
            if parsed.is_empty() {
                return false;
            }
            store.upsert_repo_nonblocking(&target.repo, parsed)
        }
        Value::Object(_) => {
            let Some(ms) = parse_milestone_info_from_json(&payload) else {
                return false;
            };
            store.upsert_single_nonblocking(&target.repo, ms)
        }
        _ => false,
    }
}

/// Passively update `_milestones_cache.json` when a completed `gh api` tool call targets
/// `repos/<owner>/<repo>/milestones` (array response on GET, single object on POST/PATCH).
/// Zero subprocess calls; never overwrites cache on empty/malformed/non-milestone responses.
pub fn maybe_update_milestone_cache_from_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
) -> bool {
    maybe_update_milestone_cache_from_tool_call_with_repo(
        tool_name, args, response, has_error, state_dir, None,
    )
}

fn parse_github_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }

    let path_part = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
        .or_else(|| trimmed.strip_prefix("git://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = match host_port.split_once(':') {
            Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some(_) => return None,
            None => host_port,
        };
        let lower_host = host.to_ascii_lowercase();
        if lower_host != "github.com" && lower_host != "www.github.com" {
            return None;
        }
        path
    } else if let Some((left, path)) = trimmed.split_once(':') {
        if left.contains('/') {
            return None;
        }
        let host = left.rsplit('@').next().unwrap_or(left);
        let lower_host = host.to_ascii_lowercase();
        if lower_host != "github.com" && lower_host != "www.github.com" {
            return None;
        }
        path
    } else {
        return None;
    };

    let clean_path = path_part
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .trim_end_matches('/');
    let mut parts = clean_path.split('/');
    let owner = parts.next()?.trim();
    let raw_repo = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !is_valid_github_ident(owner) || !is_valid_github_ident(repo) {
        return None;
    }
    Some(truncate_chars(
        &format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
        MAX_REPO_CHARS,
    ))
}

fn read_capped_git_file(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn resolve_git_config_path(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = if start_dir.is_file() {
        start_dir.parent()?.to_path_buf()
    } else {
        start_dir.to_path_buf()
    };

    loop {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            let cfg = dot_git.join("config");
            if cfg.is_file() {
                return Some(cfg);
            }
            return None;
        }
        if dot_git.is_file() {
            let text = read_capped_git_file(&dot_git, 4096)?;
            let gitdir_raw = text.lines().find_map(|line| {
                let t = line.trim();
                let (k, v) = t.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("gitdir") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            })?;
            if gitdir_raw.is_empty() {
                return None;
            }
            let gitdir_path = Path::new(&gitdir_raw);
            let resolved_gitdir = if gitdir_path.is_absolute() {
                gitdir_path.to_path_buf()
            } else {
                dir.join(gitdir_path)
            };

            let commondir_file = resolved_gitdir.join("commondir");
            if commondir_file.is_file() {
                if let Some(common_raw) = read_capped_git_file(&commondir_file, 4096) {
                    let common_trimmed = common_raw.trim();
                    if !common_trimmed.is_empty() {
                        let common_path = Path::new(common_trimmed);
                        let resolved_common = if common_path.is_absolute() {
                            common_path.to_path_buf()
                        } else {
                            resolved_gitdir.join(common_path)
                        };
                        let common_cfg = resolved_common.join("config");
                        if common_cfg.is_file() {
                            return Some(common_cfg);
                        }
                    }
                }
            }
            let local_cfg = resolved_gitdir.join("config");
            if local_cfg.is_file() {
                return Some(local_cfg);
            }
            return None;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => return None,
        }
    }
}

fn parse_origin_repo_from_git_config(content: &str) -> Option<String> {
    let mut in_origin = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = line[1..line.len() - 1].trim();
            in_origin = if let Some((sec, rest)) = inner.split_once(|c: char| c.is_whitespace()) {
                sec.eq_ignore_ascii_case("remote") && rest.trim() == "\"origin\""
            } else {
                false
            };
            continue;
        }
        if in_origin {
            if let Some((key, val)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("url") {
                    if let Some(repo) = parse_github_remote_url(val) {
                        return Some(repo);
                    }
                }
            }
        }
    }
    None
}

/// Pure-Rust zero-subprocess reader of `.git/config` (resolving `.git` worktree/submodule
/// files via `gitdir:` and `commondir`, capped at 64 KiB) returning `[remote "origin"]`
/// as lowercase `owner/repo` for GitHub remotes.
pub fn detect_repo_from_git_config(workspace_paths: &[String], cwd: Option<&str>) -> Option<String> {
    let candidates = workspace_paths
        .iter()
        .map(|s| s.as_str())
        .chain(cwd.into_iter())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    for raw_dir in candidates {
        if let Some(cfg_path) = resolve_git_config_path(Path::new(raw_dir)) {
            if let Some(content) = read_capped_git_file(&cfg_path, MAX_GIT_CONFIG_BYTES) {
                if let Some(repo) = parse_origin_repo_from_git_config(&content) {
                    return Some(repo);
                }
            }
        }
    }
    None
}

/// Howard Hinnant's civil-from-days algorithm converting days since Unix epoch (1970-01-01)
/// into `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

/// Pure-Rust UTC date formatter (`"YYYY-MM-DD"`) derived from `SystemTime::now()`.
pub fn today_utc_ymd() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// Format a compact single-line `[milestone] ...` hook directive (<= 400 chars) listing open
/// milestones, flagging staleness, completable (`close:#N`), and overdue (`overdue:#N`) milestones,
/// and showing the REST assignment command. Returns `None` if there are no open milestones.
pub fn format_milestone_directive_hint_with_freshness(
    repo: &str,
    milestones: &[MilestoneInfo],
    today_ymd: &str,
    require_milestone: bool,
    is_stale: bool,
) -> Option<String> {
    let mut open: Vec<&MilestoneInfo> = milestones
        .iter()
        .filter(|m| m.number >= 1 && (m.state.is_empty() || m.state.eq_ignore_ascii_case("open")))
        .collect();
    if open.is_empty() {
        return None;
    }
    open.sort_by_key(|m| m.number);

    let mut items: Vec<String> = Vec::new();
    let max_listed = 5usize;
    for m in open.iter().take(max_listed) {
        let title = truncate_chars(&collapse_single_line(&m.title), 32);
        let due_part = match m.due_on.trim().get(..10) {
            Some(d) if d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' => {
                format!("due:{},", d)
            }
            _ => String::new(),
        };
        items.push(format!(
            "#{} {}({}{}o/{}c)",
            m.number, title, due_part, m.open_issues, m.closed_issues
        ));
    }
    if open.len() > max_listed {
        items.push(format!("+{}", open.len() - max_listed));
    }

    let mut overdue: Vec<String> = Vec::new();
    let mut completable: Vec<String> = Vec::new();
    for m in &open {
        if m.open_issues == 0 && m.closed_issues > 0 {
            completable.push(format!("#{}", m.number));
        }
        if m.open_issues > 0 && !today_ymd.is_empty() {
            if let Some(due_ymd) = m.due_on.trim().get(..10) {
                if due_ymd < today_ymd {
                    overdue.push(format!("#{}", m.number));
                }
            }
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if require_milestone {
        parts.push("required".to_string());
    }
    if is_stale {
        parts.push("stale: run 'agentwf milestone sync'".to_string());
    }
    parts.push(items.join(", "));
    if !overdue.is_empty() {
        parts.push(format!("overdue:{}", overdue.join(",")));
    }
    if !completable.is_empty() {
        parts.push(format!("close:{}", completable.join(",")));
    }
    let clean_repo = normalize_repo(repo).unwrap_or_else(|| collapse_single_line(repo));
    let repo_placeholder = if clean_repo.is_empty() {
        "<owner>/<repo>".to_string()
    } else {
        clean_repo
    };
    let cmd_part = format!(
        "gh api -X PATCH repos/{}/issues/<n> -F milestone=<m>",
        repo_placeholder
    );

    let mut with_pr_closes = parts.clone();
    with_pr_closes.push("PR=Closes".to_string());
    with_pr_closes.push(cmd_part.clone());
    let candidate = format!("[milestone] {}", with_pr_closes.join(" | "));
    if candidate.chars().count() <= MAX_DIRECTIVE_CHARS {
        return Some(candidate);
    }

    parts.push(cmd_part);
    let line = format!("[milestone] {}", parts.join(" | "));
    Some(truncate_chars(&line, MAX_DIRECTIVE_CHARS))
}

/// Format a compact single-line `[milestone] ...` hook directive (<= 400 chars) listing open
/// milestones, flagging completable (`close:#N`) and overdue (`overdue:#N`) milestones,
/// and showing the REST assignment command. Returns `None` if there are no open milestones.
pub fn format_milestone_directive_hint(
    repo: &str,
    milestones: &[MilestoneInfo],
    today_ymd: &str,
    require_milestone: bool,
) -> Option<String> {
    format_milestone_directive_hint_with_freshness(
        repo,
        milestones,
        today_ymd,
        require_milestone,
        false,
    )
}

/// Format a compact single-line cold-cache directive (<= 400 chars) prompting milestone cache sync.
pub fn format_milestone_cold_hint(repo: &str, require_milestone: bool) -> String {
    let clean_repo = normalize_repo(repo).unwrap_or_else(|| collapse_single_line(repo));
    let repo_placeholder = if clean_repo.is_empty() {
        "<owner>/<repo>".to_string()
    } else {
        clean_repo
    };
    let req_prefix = if require_milestone { "required | " } else { "" };
    let line = format!(
        "[milestone] {}cache missing for {} — run 'agentwf milestone sync' (or 'gh api repos/{}/milestones?state=open&per_page=100') before filing/claiming issues or PRs",
        req_prefix, repo_placeholder, repo_placeholder
    );
    truncate_chars(&line, MAX_DIRECTIVE_CHARS)
}

fn format_milestone_label(num: Option<u64>, title: &str) -> Option<String> {
    let clean_num = num.filter(|&n| n >= 1);
    let clean_title = title.trim();
    match (clean_num, !clean_title.is_empty()) {
        (Some(n), true) => Some(format!("#{} ({})", n, clean_title)),
        (Some(n), false) => Some(format!("#{}", n)),
        (None, true) => Some(clean_title.to_string()),
        (None, false) => None,
    }
}

/// Comprehensive input context for milestone Stop-gate evaluation.
pub struct MilestoneGateContext<'a> {
    pub issues: &'a IssueTracking,
    pub pr_state: &'a str,
    pub pr_number: Option<u64>,
    pub pr_repo: &'a str,
    pub pr_milestone_number: Option<u64>,
    pub pr_milestone: &'a str,
    pub require_milestone: bool,
    pub exclude_issues: &'a [u64],
    pub exclude_labels: &'a [String],
    pub repo_hint: Option<&'a str>,
    pub cached_milestones: &'a [MilestoneInfo],
}

fn is_issue_excluded(
    item: &LinkedIssue,
    exclude_issues: &[u64],
    exclude_labels: &[String],
) -> bool {
    if exclude_issues.contains(&item.number) {
        return true;
    }
    if !exclude_labels.is_empty() && !item.labels.is_empty() {
        for lbl in &item.labels {
            let l = lbl.trim();
            if !l.is_empty()
                && exclude_labels
                    .iter()
                    .any(|ex| !ex.trim().is_empty() && ex.trim().eq_ignore_ascii_case(l))
            {
                return true;
            }
        }
    }
    false
}

fn canonicalize_milestone<'a>(
    num: Option<u64>,
    title: &str,
    cached: &'a [MilestoneInfo],
) -> (Option<u64>, String, Option<&'a MilestoneInfo>) {
    let clean_num = num.filter(|&n| n >= 1);
    let clean_title = title.trim();
    let valid_title = if clean_title.is_empty()
        || clean_title.eq_ignore_ascii_case("none")
        || clean_title.eq_ignore_ascii_case("null")
    {
        ""
    } else {
        clean_title
    };

    let matched = if let Some(n) = clean_num {
        cached.iter().find(|m| m.number == n)
    } else if !valid_title.is_empty() {
        cached
            .iter()
            .find(|m| m.title.eq_ignore_ascii_case(valid_title))
    } else {
        None
    };

    let resolved_num = clean_num.or_else(|| matched.map(|m| m.number));
    let resolved_title = if !valid_title.is_empty() {
        valid_title.to_string()
    } else if let Some(m) = matched {
        m.title.clone()
    } else {
        String::new()
    };
    (resolved_num, resolved_title, matched)
}

fn milestones_disagree(
    a_num: Option<u64>,
    a_title: &str,
    b_num: Option<u64>,
    b_title: &str,
) -> bool {
    match (a_num, b_num) {
        (Some(na), Some(nb)) => na != nb,
        _ => {
            if !a_title.is_empty() && !b_title.is_empty() {
                !a_title.eq_ignore_ascii_case(b_title)
            } else {
                false
            }
        }
    }
}

/// Evaluate all milestone Stop-gate checks when `ctx.require_milestone == true`:
/// - Check A: missing milestone on non-excluded linked issues or active open PR
/// - Check B: closed milestone assigned (matched against `cached_milestones`)
/// - Check C: PR <-> `Closes #<n>` milestone mismatch (canonicalized via `cached_milestones`)
pub fn evaluate_milestone_gate_full(ctx: &MilestoneGateContext<'_>) -> Option<String> {
    if !ctx.require_milestone {
        return None;
    }

    let pr_closed_or_merged =
        ctx.pr_state.eq_ignore_ascii_case("MERGED") || ctx.pr_state.eq_ignore_ascii_case("CLOSED");
    let pr_active_open = ctx.pr_state.eq_ignore_ascii_case("OPEN")
        || (ctx.pr_number.is_some() && !pr_closed_or_merged);
    let pr_excluded = ctx
        .pr_number
        .map(|n| ctx.exclude_issues.contains(&n))
        .unwrap_or(false);
    let pr_has_milestone = ctx.pr_milestone_number.filter(|&n| n >= 1).is_some()
        || !ctx.pr_milestone.trim().is_empty();
    let pr_missing = pr_active_open && !pr_excluded && !pr_has_milestone;

    let mut problems: Vec<String> = Vec::new();

    // Check A: Missing milestone
    let missing_issues: Vec<u64> = ctx
        .issues
        .linked
        .iter()
        .filter(|item| {
            !is_issue_excluded(item, ctx.exclude_issues, ctx.exclude_labels)
                && item.milestone_number.filter(|&n| n >= 1).is_none()
                && item.milestone.trim().is_empty()
        })
        .map(|item| item.number)
        .collect();

    if !missing_issues.is_empty() || pr_missing {
        let mut targets: Vec<String> = Vec::new();
        if !missing_issues.is_empty() {
            let nums = missing_issues
                .iter()
                .map(|n| format!("#{}", n))
                .collect::<Vec<_>>()
                .join(", ");
            targets.push(format!("issue {}", nums));
        }
        if pr_missing {
            match ctx.pr_number {
                Some(n) => targets.push(format!("PR #{}", n)),
                None => targets.push("active PR".to_string()),
            }
        }
        let mut pr_match_hint = String::new();
        if pr_missing {
            for &ref_num in &ctx.issues.pr_closes_refs {
                if let Some(linked) = ctx.issues.linked.iter().find(|i| {
                    i.number == ref_num
                        && !is_issue_excluded(i, ctx.exclude_issues, ctx.exclude_labels)
                }) {
                    if let Some(ms_label) =
                        format_milestone_label(linked.milestone_number, &linked.milestone)
                    {
                        pr_match_hint = format!(
                            " (match linked issue #{} milestone {})",
                            ref_num, ms_label
                        );
                        break;
                    }
                }
            }
        }
        problems.push(format!(
            "missing milestone on {}{}",
            targets.join(" and "),
            pr_match_hint
        ));
    }

    // Check B: Closed milestone assigned
    for item in &ctx.issues.linked {
        if is_issue_excluded(item, ctx.exclude_issues, ctx.exclude_labels) {
            continue;
        }
        if item.milestone_number.filter(|&n| n >= 1).is_none() && item.milestone.trim().is_empty() {
            continue;
        }
        let (_, _, matched) =
            canonicalize_milestone(item.milestone_number, &item.milestone, ctx.cached_milestones);
        if let Some(m) = matched {
            if m.state.eq_ignore_ascii_case("closed") {
                problems.push(format!(
                    "closed milestone #{} ({}) on issue #{} — reassign to an open milestone",
                    m.number, m.title, item.number
                ));
            }
        }
    }
    if pr_active_open && !pr_excluded && pr_has_milestone {
        let (_, _, matched) = canonicalize_milestone(
            ctx.pr_milestone_number,
            ctx.pr_milestone,
            ctx.cached_milestones,
        );
        if let Some(m) = matched {
            if m.state.eq_ignore_ascii_case("closed") {
                let pr_target = match ctx.pr_number {
                    Some(n) => format!("PR #{}", n),
                    None => "active PR".to_string(),
                };
                problems.push(format!(
                    "closed milestone #{} ({}) on {} — reassign to an open milestone",
                    m.number, m.title, pr_target
                ));
            }
        }
    }

    // Check C: PR <-> Closes #<n> milestone mismatch
    if pr_active_open && !pr_excluded && pr_has_milestone {
        let (pr_cnum, pr_ctitle, _) = canonicalize_milestone(
            ctx.pr_milestone_number,
            ctx.pr_milestone,
            ctx.cached_milestones,
        );
        let pr_ms_label =
            format_milestone_label(pr_cnum, &pr_ctitle).unwrap_or_else(|| "unknown".to_string());
        let pr_target = match ctx.pr_number {
            Some(n) => format!("PR #{}", n),
            None => "active PR".to_string(),
        };
        for &ref_num in &ctx.issues.pr_closes_refs {
            let Some(linked) = ctx.issues.linked.iter().find(|i| {
                i.number == ref_num
                    && !is_issue_excluded(i, ctx.exclude_issues, ctx.exclude_labels)
            }) else {
                continue;
            };
            if linked.milestone_number.filter(|&n| n >= 1).is_none()
                && linked.milestone.trim().is_empty()
            {
                continue;
            }
            let (iss_cnum, iss_ctitle, _) = canonicalize_milestone(
                linked.milestone_number,
                &linked.milestone,
                ctx.cached_milestones,
            );
            if milestones_disagree(pr_cnum, &pr_ctitle, iss_cnum, &iss_ctitle) {
                let iss_ms_label = format_milestone_label(iss_cnum, &iss_ctitle)
                    .unwrap_or_else(|| "unknown".to_string());
                problems.push(format!(
                    "{} milestone {} conflicts with Closes #{} milestone {}",
                    pr_target, pr_ms_label, ref_num, iss_ms_label
                ));
            }
        }
    }

    if problems.is_empty() {
        return None;
    }

    let resolved_repo = ctx
        .repo_hint
        .and_then(normalize_repo)
        .or_else(|| {
            let trimmed = ctx.pr_repo.trim();
            if trimmed.is_empty() {
                None
            } else {
                normalize_repo(trimmed).or_else(|| Some(trimmed.to_string()))
            }
        })
        .or_else(|| {
            ctx.issues
                .linked
                .iter()
                .find(|i| !i.repo.is_empty())
                .map(|i| i.repo.clone())
        })
        .unwrap_or_else(|| "<owner>/<repo>".to_string());

    let mut open_ms: Vec<&MilestoneInfo> = ctx
        .cached_milestones
        .iter()
        .filter(|m| m.number >= 1 && (m.state.is_empty() || m.state.eq_ignore_ascii_case("open")))
        .collect();
    open_ms.sort_by_key(|m| m.number);
    let open_snippet = if open_ms.is_empty() {
        String::new()
    } else {
        let list = open_ms
            .iter()
            .take(3)
            .map(|m| {
                format!(
                    "#{} {}",
                    m.number,
                    truncate_chars(&collapse_single_line(&m.title), 28)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(" [open: {}]", list)
    };

    Some(format!(
        "milestone required before stopping — {}{} — assign via `gh api -X PATCH repos/{}/issues/<n> -F milestone=<m>`",
        problems.join("; "),
        open_snippet,
        resolved_repo
    ))
}

/// Evaluate whether stopping must be blocked because a linked issue or active open PR
/// is missing a milestone assignment (uses primitive PR fields for modular decoupling).
pub fn evaluate_milestone_gate_fields(
    issues: &IssueTracking,
    pr_state: &str,
    pr_number: Option<u64>,
    pr_milestone_number: Option<u64>,
    pr_milestone: &str,
    require_milestone: bool,
    exclude_issues: &[u64],
) -> Option<String> {
    let ctx = MilestoneGateContext {
        issues,
        pr_state,
        pr_number,
        pr_repo: "",
        pr_milestone_number,
        pr_milestone,
        require_milestone,
        exclude_issues,
        exclude_labels: &[],
        repo_hint: None,
        cached_milestones: &[],
    };
    evaluate_milestone_gate_full(&ctx)
}

/// CLI-only helper (NEVER call in hooks): fetch repository milestones via `gh api`.
pub fn fetch_repo_milestones_via_gh(
    repo: &str,
    state_filter: &str,
    gh_bin: Option<&str>,
) -> Result<Vec<MilestoneInfo>, String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    let state = state_filter.trim().to_ascii_lowercase();
    if !matches!(state.as_str(), "open" | "closed" | "all") {
        return Err(format!(
            "invalid milestone state filter {:?} (expected open|closed|all)",
            state_filter
        ));
    }
    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let endpoint = format!("repos/{}/milestones?state={}&per_page=100", norm_repo, state);
    let output = Command::new(bin)
        .args(["api", &endpoint])
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} api {}` failed (exit {:?}): {}",
            bin,
            endpoint,
            output.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid JSON from `{} api {}`: {}", bin, endpoint, e))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "expected JSON array from milestones API".to_string())?;
    let parsed: Vec<MilestoneInfo> = arr
        .iter()
        .filter_map(parse_milestone_info_from_json)
        .collect();
    Ok(normalize_milestones_vec(parsed))
}

/// CLI-only helper (NEVER call in hooks): fetch open issues/PRs without a milestone via `gh api`,
/// excluding `exclude_issues` and any item carrying a label in `exclude_labels` (case-insensitive).
/// Returns sorted `(number, title, is_pr)` tuples.
pub fn fetch_unassigned_items_via_gh_filtered(
    repo: &str,
    exclude_issues: &[u64],
    exclude_labels: &[String],
    gh_bin: Option<&str>,
) -> Result<Vec<(u64, String, bool)>, String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let endpoint = format!(
        "repos/{}/issues?state=open&milestone=none&per_page=100",
        norm_repo
    );
    let output = Command::new(bin)
        .args(["api", &endpoint])
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} api {}` failed (exit {:?}): {}",
            bin,
            endpoint,
            output.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid JSON from `{} api {}`: {}", bin, endpoint, e))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "expected JSON array from issues API".to_string())?;
    let mut items: Vec<(u64, String, bool)> = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(number) = obj.get("number").and_then(extract_positive_u64) else {
            continue;
        };
        if exclude_issues.contains(&number) {
            continue;
        }
        if !exclude_labels.is_empty() {
            let has_excluded_label = obj
                .get("labels")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter().any(|lbl| {
                        let name = match lbl {
                            Value::String(s) => Some(s.as_str()),
                            Value::Object(m) => m.get("name").and_then(|v| v.as_str()),
                            _ => None,
                        };
                        name.map(|n| {
                            let nt = n.trim();
                            !nt.is_empty()
                                && exclude_labels.iter().any(|ex| {
                                    !ex.trim().is_empty() && ex.trim().eq_ignore_ascii_case(nt)
                                })
                        })
                        .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if has_excluded_label {
                continue;
            }
        }
        let title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| truncate_chars(&collapse_single_line(s), MAX_TITLE_CHARS))
            .unwrap_or_default();
        let is_pr = obj.get("pull_request").is_some();
        items.push((number, title, is_pr));
    }
    items.sort_by_key(|(n, _, _)| *n);
    Ok(items)
}

/// CLI-only helper (NEVER call in hooks): fetch open issues/PRs without a milestone via `gh api`.
/// Returns sorted `(number, title, is_pr)` tuples excluding `exclude_issues`.
pub fn fetch_unassigned_items_via_gh(
    repo: &str,
    exclude_issues: &[u64],
    gh_bin: Option<&str>,
) -> Result<Vec<(u64, String, bool)>, String> {
    fetch_unassigned_items_via_gh_filtered(repo, exclude_issues, &[], gh_bin)
}

fn is_valid_calendar_date(y: u32, m: u32, d: u32) -> bool {
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return false;
    }
    let is_leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    let max_day = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&d)
}

/// Normalize a milestone due date: accepts `"YYYY-MM-DD"` (expanded to `"YYYY-MM-DDT08:00:00Z"`)
/// or valid ISO-8601 `"YYYY-MM-DDTHH:MM:SSZ"`.
pub fn normalize_due_on_iso(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    if b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        let y: u32 = trimmed[0..4].parse().map_err(|_| "invalid year".to_string())?;
        let m: u32 = trimmed[5..7].parse().map_err(|_| "invalid month".to_string())?;
        let d: u32 = trimmed[8..10].parse().map_err(|_| "invalid day".to_string())?;
        if is_valid_calendar_date(y, m, d) {
            return Ok(format!("{:04}-{:02}-{:02}T08:00:00Z", y, m, d));
        }
    }
    if b.len() == 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[17..19].iter().all(u8::is_ascii_digit)
    {
        let y: u32 = trimmed[0..4].parse().map_err(|_| "invalid year".to_string())?;
        let m: u32 = trimmed[5..7].parse().map_err(|_| "invalid month".to_string())?;
        let d: u32 = trimmed[8..10].parse().map_err(|_| "invalid day".to_string())?;
        let hh: u32 = trimmed[11..13].parse().map_err(|_| "invalid hour".to_string())?;
        let mm: u32 = trimmed[14..16].parse().map_err(|_| "invalid minute".to_string())?;
        let ss: u32 = trimmed[17..19].parse().map_err(|_| "invalid second".to_string())?;
        if is_valid_calendar_date(y, m, d) && hh <= 23 && mm <= 59 && ss <= 59 {
            return Ok(trimmed.to_string());
        }
    }
    Err(format!(
        "invalid due_on date {:?} (expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ)",
        raw
    ))
}

/// CLI-only helper (NEVER call in hooks): create a GitHub repository milestone via `gh api`.
pub fn create_repo_milestone_via_gh(
    repo: &str,
    title: &str,
    due_on: Option<&str>,
    description: Option<&str>,
    gh_bin: Option<&str>,
) -> Result<MilestoneInfo, String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    let clean_title = truncate_chars(&collapse_single_line(title), MAX_MILESTONE_TITLE_CHARS);
    if clean_title.is_empty() {
        return Err("milestone title must be non-empty".to_string());
    }
    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let endpoint = format!("repos/{}/milestones", norm_repo);
    let mut cmd_args: Vec<String> = vec![
        "api".to_string(),
        "-X".to_string(),
        "POST".to_string(),
        endpoint.clone(),
        "-f".to_string(),
        format!("title={}", clean_title),
    ];
    if let Some(raw_due) = due_on.map(str::trim).filter(|s| !s.is_empty()) {
        let iso = normalize_due_on_iso(raw_due)?;
        cmd_args.push("-f".to_string());
        cmd_args.push(format!("due_on={}", iso));
    }
    if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
        cmd_args.push("-f".to_string());
        cmd_args.push(format!(
            "description={}",
            truncate_chars(desc, MAX_MILESTONE_DESC_CHARS)
        ));
    }

    let output = Command::new(bin)
        .args(&cmd_args)
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} api -X POST {}` failed (exit {:?}): {}",
            bin,
            endpoint,
            output.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid JSON from `{} api -X POST {}`: {}", bin, endpoint, e))?;
    parse_milestone_info_from_json(&val)
        .ok_or_else(|| "unexpected milestone payload from GitHub API".to_string())
}

/// CLI-only helper (NEVER call in hooks): update a GitHub repository milestone via `gh api -X PATCH`.
#[allow(clippy::too_many_arguments)]
pub fn update_repo_milestone_via_gh(
    repo: &str,
    number: u64,
    title: Option<&str>,
    due_on: Option<&str>,
    clear_due_on: bool,
    description: Option<&str>,
    state: Option<&str>,
    gh_bin: Option<&str>,
) -> Result<MilestoneInfo, String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    if number == 0 {
        return Err("milestone number must be >= 1".to_string());
    }
    if clear_due_on && due_on.map(str::trim).filter(|s| !s.is_empty()).is_some() {
        return Err("cannot specify both due_on and clear_due_on".to_string());
    }
    let endpoint = format!("repos/{}/milestones/{}", norm_repo, number);
    let mut cmd_args: Vec<String> = vec![
        "api".to_string(),
        "-X".to_string(),
        "PATCH".to_string(),
        endpoint.clone(),
    ];
    let mut has_field = false;

    if let Some(raw_title) = title {
        let clean_title =
            truncate_chars(&collapse_single_line(raw_title), MAX_MILESTONE_TITLE_CHARS);
        if clean_title.is_empty() {
            return Err("milestone title must be non-empty".to_string());
        }
        cmd_args.push("-f".to_string());
        cmd_args.push(format!("title={}", clean_title));
        has_field = true;
    }
    if clear_due_on {
        cmd_args.push("-F".to_string());
        cmd_args.push("due_on=null".to_string());
        has_field = true;
    } else if let Some(raw_due) = due_on.map(str::trim).filter(|s| !s.is_empty()) {
        let iso = normalize_due_on_iso(raw_due)?;
        cmd_args.push("-f".to_string());
        cmd_args.push(format!("due_on={}", iso));
        has_field = true;
    }
    if let Some(desc) = description {
        cmd_args.push("-f".to_string());
        cmd_args.push(format!(
            "description={}",
            truncate_chars(desc.trim(), MAX_MILESTONE_DESC_CHARS)
        ));
        has_field = true;
    }
    if let Some(raw_state) = state {
        let lower = raw_state.trim().to_ascii_lowercase();
        if !matches!(lower.as_str(), "open" | "closed") {
            return Err(format!(
                "invalid milestone state {:?} (expected open|closed)",
                raw_state
            ));
        }
        cmd_args.push("-f".to_string());
        cmd_args.push(format!("state={}", lower));
        has_field = true;
    }
    if !has_field {
        return Err("no milestone fields specified to update".to_string());
    }

    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let output = Command::new(bin)
        .args(&cmd_args)
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} api -X PATCH {}` failed (exit {:?}): {}",
            bin,
            endpoint,
            output.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid JSON from `{} api -X PATCH {}`: {}", bin, endpoint, e))?;
    parse_milestone_info_from_json(&val)
        .ok_or_else(|| "unexpected milestone payload from GitHub API".to_string())
}

/// CLI-only helper (NEVER call in hooks): assign a milestone to an issue or PR via `gh api -X PATCH`.
pub fn assign_issue_milestone_via_gh(
    repo: &str,
    target_number: u64,
    milestone_number: u64,
    gh_bin: Option<&str>,
) -> Result<(), String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    if target_number == 0 {
        return Err("target issue/PR number must be >= 1".to_string());
    }
    if milestone_number == 0 {
        return Err("milestone number must be >= 1".to_string());
    }
    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let endpoint = format!("repos/{}/issues/{}", norm_repo, target_number);
    let field = format!("milestone={}", milestone_number);
    let output = Command::new(bin)
        .args(["api", "-X", "PATCH", &endpoint, "-F", &field])
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{} api -X PATCH {}` failed (exit {:?}): {}",
            bin,
            endpoint,
            output.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agentwf_github_test_{}_{}_{}",
                label,
                std::process::id(),
                seq
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn write(&self, rel: &str, content: &[u8]) {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(full, content).expect("write test file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn parse_issue_url_variants_and_rejections() {
        assert_eq!(
            parse_issue_url("https://github.com/JCLee941/AgentWorkflow/issues/42"),
            Some(("jclee941/agentworkflow".to_string(), 42))
        );
        assert_eq!(
            parse_issue_url("http://github.com/Org/Repo/issues/7/"),
            Some(("org/repo".to_string(), 7))
        );
        assert_eq!(
            parse_issue_url("https://github.com/Org/Repo/issues/15?tab=checks"),
            Some(("org/repo".to_string(), 15))
        );
        assert_eq!(
            parse_issue_url("https://github.com/Org/Repo/issues/15#issuecomment-999"),
            Some(("org/repo".to_string(), 15))
        );
        assert_eq!(
            parse_issue_url("https://www.github.com/Owner/Repo/issues/108?foo=/bar"),
            Some(("owner/repo".to_string(), 108))
        );
        assert_eq!(
            parse_issue_url("https://github.com/issues/repo/issues/5"),
            Some(("issues/repo".to_string(), 5))
        );

        let invalid = [
            "",
            "https://github.com/o/r/pull/42",
            "https://github.com/o/r/issues/0",
            "https://github.com/o/r/issues/42abc",
            "https://github.com/o/r/issues/42/extra",
            "https://github.com/o/r/issues/42//",
            "https://github.com/o/r/issues/",
            "https://github.com/o/r/issues/-3",
            "https://github.com//r/issues/1",
            "https://github.com/o//issues/1",
            "https://github.com/../r/issues/1",
            "https://github.com/o/./issues/1",
            "https://example.org/o/r/issues/1",
            "https://user@github.com/o/r/issues/1",
            "https://github.com:443/o/r/issues/1",
            "ftp://github.com/o/r/issues/1",
            "github.com/o/r/issues/1",
            "/Owner/Repo/issues/108?foo=/bar",
            "/o/r/pull/1",
        ];
        for url in invalid {
            assert_eq!(parse_issue_url(url), None, "should reject {url:?}");
        }
    }

    #[test]
    fn extract_closes_refs_keywords_korean_and_boundaries() {
        assert_eq!(
            extract_closes_refs("Closes #42, Fixes #7, Resolves #42\nclose #3 fix #1 resolve #9"),
            vec![1, 3, 7, 9, 42]
        );
        assert_eq!(
            extract_closes_refs("수정 완료: CLOSES: #12, fixes:#5 (한글 테스트)"),
            vec![5, 12]
        );
        assert_eq!(
            extract_closes_refs("encloses #10 prefix_fixes #11 Closes #0 Closes #12abc Closes#13 Closes #"),
            Vec::<u64>::new()
        );
        assert_eq!(extract_closes_refs("Closes\n#22"), Vec::<u64>::new());
        // Markdown inactive regions ignored while plain text still matches.
        let md_body = concat!(
            "```md\nCloses #101\n```\n",
            "~~~\nFixes #102\n~~~\n",
            "Inline `Resolves #103` and ``Closes #104`` ignored.\n",
            "<!--\nCloses #105\n-->\n",
            "Real ref: Closes #42\n",
        );
        assert_eq!(extract_closes_refs(md_body), vec![42]);
        assert_eq!(
            extract_closes_refs("<!-- unclosed comment Closes #99"),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn detect_mcp_envelopes_tool_call_and_mismatch_rejection() {
        let structured = json!({
            "structuredContent": {
                "url": "https://github.com/jclee941/agentworkflow/issues/55",
                "title": "Structured"
            }
        });
        assert_eq!(
            detect_issue_tool_call(
                "mcp__t3_code__create_issue",
                Some(&json!({"title": "Structured"})),
                Some(&structured),
                false,
            ),
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(55),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/55".to_string()),
                title: Some("Structured".to_string()),
            })
        );

        let text_env = json!({
            "content": [{"type": "text", "text": "Linked https://github.com/jclee941/agentworkflow/issues/56"}]
        });
        assert_eq!(
            detect_issue_tool_call(
                "mcp__t3_code__link_issue",
                Some(&json!({})),
                Some(&text_env),
                false,
            ),
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(56),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/56".to_string()),
                title: None,
            })
        );

        // Antigravity deferred `mcp_t3-code_tool_call` wrapper.
        let wrapped = json!({
            "name": "create_issue",
            "arguments": {"title": "Wrapped"}
        });
        assert_eq!(
            detect_issue_tool_call(
                "mcp_t3-code_tool_call",
                Some(&wrapped),
                Some(&structured),
                false,
            ),
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(55),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/55".to_string()),
                title: Some("Structured".to_string()),
            })
        );

        // Mismatched explicit number/repo vs URL rejected.
        assert_eq!(
            detect_issue_tool_call(
                "link_issue",
                Some(&json!({
                    "url": "https://github.com/jclee941/agentworkflow/issues/55",
                    "number": 99
                })),
                None,
                false,
            ),
            None
        );
        assert_eq!(
            detect_issue_tool_call(
                "link_issue",
                Some(&json!({
                    "url": "https://github.com/jclee941/agentworkflow/issues/55",
                    "repo": "other/repo"
                })),
                None,
                false,
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn discover_templates_skips_symlinks_escaping_workspace() {
        let ws = TempDir::new("tpl-ws");
        let outside = TempDir::new("tpl-out");
        outside.write("pr.md", "## Secret\n".as_bytes());
        outside.write("leak.yml", "name: Leak\nlabels: [\"secret\"]\n".as_bytes());

        fs::create_dir_all(ws.path.join(".github/ISSUE_TEMPLATE")).unwrap();
        std::os::unix::fs::symlink(
            outside.path.join("pr.md"),
            ws.path.join(".github/PULL_REQUEST_TEMPLATE.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.path.join("leak.yml"),
            ws.path.join(".github/ISSUE_TEMPLATE/leak.yml"),
        )
        .unwrap();

        let tpl = discover_github_templates(&[ws.path.to_string_lossy().into_owned()]);
        assert!(tpl.is_empty(), "expected escaping symlinks ignored: {tpl:?}");
    }

    #[test]
    fn discover_templates_yaml_md_config_exclusion_and_directive() {
        let dir = TempDir::new("templates");
        dir.write(
            ".github/PULL_REQUEST_TEMPLATE.md",
            "## 요약\n내용\n```md\n## 코드블록무시\n```\n## 운영 영향\n## 요약\n## 검증\n".as_bytes(),
        );
        dir.write(
            ".github/ISSUE_TEMPLATE/1-bug.yml",
            concat!(
                "name: 버그 리포트\n",
                "description: \"버그: 재현 정보 제보\"\n",
                "labels: [\"bug\", \"P2\"]\n",
                "body:\n",
                "  - type: textarea\n",
                "    attributes:\n",
                "      label: 현상\n",
                "      description: 덮어쓰면 안됨\n",
            )
            .as_bytes(),
        );
        dir.write(
            ".github/ISSUE_TEMPLATE/2-feature.yaml",
            "name: 기능 제안\nabout: 새 기능\nlabels:\n  - enhancement\n  - P2\n  - enhancement\n"
                .as_bytes(),
        );
        dir.write(
            ".github/ISSUE_TEMPLATE/3-legacy.md",
            "---\nname: 일반 문의\nabout: 질문\nlabels: question, triage\n---\n본문\n".as_bytes(),
        );
        dir.write(
            ".github/ISSUE_TEMPLATE/config.yml",
            "blank_issues_enabled: true\n".as_bytes(),
        );

        let empty = TempDir::new("empty");
        let tpl = discover_github_templates(&[
            empty.path.to_string_lossy().into_owned(),
            dir.path.to_string_lossy().into_owned(),
        ]);

        assert!(!tpl.is_empty());
        assert_eq!(tpl.pr_template_path, ".github/PULL_REQUEST_TEMPLATE.md");
        assert_eq!(tpl.pr_headings, vec!["요약", "운영 영향", "검증"]);
        assert_eq!(tpl.issue_templates.len(), 3);
        assert_eq!(
            tpl.issue_templates[0],
            IssueTemplateInfo {
                file: "1-bug.yml".to_string(),
                name: "버그 리포트".to_string(),
                about: "버그: 재현 정보 제보".to_string(),
                labels: vec!["bug".to_string(), "P2".to_string()],
            }
        );
        assert_eq!(
            tpl.issue_templates[1],
            IssueTemplateInfo {
                file: "2-feature.yaml".to_string(),
                name: "기능 제안".to_string(),
                about: "새 기능".to_string(),
                labels: vec!["enhancement".to_string(), "P2".to_string()],
            }
        );
        assert_eq!(
            tpl.issue_templates[2],
            IssueTemplateInfo {
                file: "3-legacy.md".to_string(),
                name: "일반 문의".to_string(),
                about: "질문".to_string(),
                labels: vec!["question".to_string(), "triage".to_string()],
            }
        );

        let hint = tpl.format_directive_hint().expect("directive hint");
        assert!(!hint.contains('\n'));
        assert!(hint.contains("요약"));
        assert!(hint.contains("1-bug.yml[bug,P2]"));
        assert!(hint.contains("Closes #<n>"));
        assert!(hint.chars().count() <= MAX_DIRECTIVE_CHARS);
        assert!(GithubTemplates::default().format_directive_hint().is_none());
    }

    #[test]
    fn discover_templates_caps_reads_at_256kib() {
        let dir = TempDir::new("cap");
        let mut oversized = "## 첫 헤딩\n".to_string();
        oversized.push_str(&"가".repeat(120_000)); // > 256 KiB in UTF-8
        oversized.push_str("\n## 잘린 헤딩\n");
        dir.write(".github/PULL_REQUEST_TEMPLATE.md", oversized.as_bytes());

        let tpl = discover_github_templates(&[dir.path.to_string_lossy().into_owned()]);
        assert_eq!(tpl.pr_headings, vec!["첫 헤딩"]);
    }

    #[test]
    fn detect_mcp_issue_and_pr_tools() {
        let created = detect_issue_tool_call(
            "mcp_t3-code_create_issue",
            Some(&json!({"title": "한글 버그", "repo": "JCLee941/agentworkflow"})),
            Some(&json!({"issue": {"number": 42, "url": "https://github.com/jclee941/agentworkflow/issues/42"}})),
            false,
        );
        assert_eq!(
            created,
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(42),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/42".to_string()),
                title: Some("한글 버그".to_string()),
            })
        );

        let linked = detect_issue_tool_call(
            "link_issue",
            Some(&json!({"url": "https://github.com/o/r/issues/9"})),
            None,
            false,
        );
        assert_eq!(
            linked,
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(9),
                repo: Some("o/r".to_string()),
                url: Some("https://github.com/o/r/issues/9".to_string()),
                title: None,
            })
        );

        // Error responses must be ignored.
        assert_eq!(
            detect_issue_tool_call(
                "create_issue",
                Some(&json!({"title": "fail"})),
                Some(&json!({"number": 100})),
                true,
            ),
            None
        );

        let pr_refs = detect_issue_tool_call(
            "mcp_t3-code_pull_request_create",
            Some(&json!({"title": "feat", "body": "요약\n\nCloses #12\nFixes #3"})),
            None,
            false,
        );
        assert_eq!(
            pr_refs,
            Some(IssueToolEvent::PrBodyReferences { refs: vec![3, 12] })
        );
        assert_eq!(
            detect_issue_tool_call(
                "pull_request_create",
                Some(&json!({"body": "no refs"})),
                None,
                false,
            ),
            None
        );
    }

    #[test]
    fn detect_shell_gh_commands_and_guard_rejections() {
        let created = detect_issue_tool_call(
            "run_command",
            Some(&json!({"CommandLine": "gh issue create --title \"버그\" --body \"see https://github.com/o/r/issues/99\""})),
            Some(&json!("https://github.com/JCLee941/AgentWorkflow/issues/21\n")),
            false,
        );
        assert_eq!(
            created,
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(21),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/JCLee941/AgentWorkflow/issues/21".to_string()),
                title: Some("버그".to_string()),
            })
        );

        let edited = detect_issue_tool_call(
            "bash",
            Some(&json!({"command": "gh -R Owner/Repo issue edit 7 --title \"updated\""})),
            None,
            false,
        );
        assert_eq!(
            edited,
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(7),
                repo: Some("owner/repo".to_string()),
                url: None,
                title: Some("updated".to_string()),
            })
        );

        let board = detect_issue_tool_call(
            "exec_command",
            Some(&json!({"cmd": "gh project item-add 1 --owner jclee941 --url https://github.com/jclee941/agentworkflow/issues/21"})),
            None,
            false,
        );
        assert_eq!(
            board,
            Some(IssueToolEvent::BoardItemAdded {
                number: Some(21),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/21".to_string()),
            })
        );

        // PR URL passed to project item-add is ignored.
        assert_eq!(
            detect_issue_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "gh project item-add 1 --url https://github.com/o/r/pull/21"})),
                None,
                false,
            ),
            None
        );

        let pr_create = detect_issue_tool_call(
            "shell",
            Some(&json!({"CommandLine": "gh pr create --title \"Closes #99\" --body \"본문\nResolves #14\""})),
            None,
            false,
        );
        assert_eq!(
            pr_create,
            Some(IssueToolEvent::PrBodyReferences { refs: vec![14] })
        );

        // Unsafe / unexecuted / masked / unrelated shell commands must return None.
        let rejected = [
            "true # ; gh issue create --title \"nope\"",
            "gh issue create --title \"nope\" || true",
            "gh issue create --title \"nope\" | cat",
            "gh issue create --title \"nope\" &",
            "! gh issue create --title \"nope\"",
            "gh issue create --title \"nope\"; echo done",
            "echo \"gh issue create --title nope\"",
            "gh issue create --dry-run --title \"nope\"",
            "gh issue view 12",
            "gh pr create --title \"Closes #5\" --body \"no ref\"",
        ];
        for cmd in rejected {
            assert_eq!(
                detect_issue_tool_call("run_command", Some(&json!({"CommandLine": cmd})), None, false),
                None,
                "should reject {cmd:?}"
            );
        }

        // Failed command (`false && ...`) must return None when has_error=true.
        assert_eq!(
            detect_issue_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "false && gh issue create --title \"nope\""})),
                None,
                true,
            ),
            None
        );
    }

    #[test]
    fn apply_issue_event_upsert_dedup_and_gate() {
        let mut tracking = IssueTracking::default();
        assert!(evaluate_issue_gate(&tracking, false).is_none());
        assert!(evaluate_issue_gate(&tracking, true).is_some());

        apply_issue_event(
            &mut tracking,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(42),
                repo: None,
                url: None,
                title: Some("초기 제목".to_string()),
            },
        );
        assert_eq!(tracking.linked.len(), 1);
        assert_eq!(tracking.linked[0].number, 42);
        assert!(!tracking.linked[0].board_added);
        assert!(tracking.last_updated_at > 0.0);
        assert!(evaluate_issue_gate(&tracking, true).is_none());

        // Same issue enriched with URL + repo + board_added=true must dedup cleanly.
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::BoardItemAdded {
                number: Some(42),
                repo: Some("jclee941/agentworkflow".to_string()),
                url: Some("https://github.com/jclee941/agentworkflow/issues/42".to_string()),
            },
        );
        assert_eq!(tracking.linked.len(), 1);
        assert!(tracking.linked[0].board_added);
        assert_eq!(tracking.linked[0].repo, "jclee941/agentworkflow");

        // Same issue number in a different repo must be tracked separately.
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(42),
                repo: Some("other/repo".to_string()),
                url: Some("https://github.com/other/repo/issues/42".to_string()),
                title: Some("다른 저장소".to_string()),
            },
        );
        assert_eq!(tracking.linked.len(), 2);

        // PR closing references alone satisfy gate and dedup/sort.
        let mut refs_only = IssueTracking::default();
        apply_issue_event(
            &mut refs_only,
            IssueToolEvent::PrBodyReferences {
                refs: vec![10, 3, 10, 0],
            },
        );
        apply_issue_event(
            &mut refs_only,
            IssueToolEvent::PrBodyReferences { refs: vec![5, 3] },
        );
        assert_eq!(refs_only.pr_closes_refs, vec![3, 5, 10]);
        assert!(evaluate_issue_gate(&refs_only, true).is_none());
    }

    #[test]
    fn repo_github_templates_parse_cleanly() {
        let root = env!("CARGO_MANIFEST_DIR").to_string();
        let tpl = discover_github_templates(&[root]);
        assert_eq!(tpl.pr_template_path, ".github/PULL_REQUEST_TEMPLATE.md");
        assert!(tpl.pr_headings.iter().any(|h| h == "요약"));
        assert!(tpl.pr_headings.iter().any(|h| h == "운영 영향"));
        assert!(tpl.pr_headings.iter().any(|h| h == "검증"));
        assert_eq!(tpl.issue_templates.len(), 2);
        assert_eq!(tpl.issue_templates[0].file, "1-bug-report.yml");
        assert_eq!(tpl.issue_templates[0].labels, vec!["bug", "P2"]);
        assert_eq!(tpl.issue_templates[1].file, "2-feature-request.yml");
        assert_eq!(tpl.issue_templates[1].labels, vec!["enhancement", "P2"]);
    }

    #[test]
    fn parse_milestone_value_digits_titles_nulls_and_unicode() {
        assert_eq!(parse_milestone_value("1"), (Some(1), None));
        assert_eq!(parse_milestone_value("  42 "), (Some(42), None));
        assert_eq!(parse_milestone_value("0"), (None, None));
        assert_eq!(parse_milestone_value(""), (None, None));
        assert_eq!(parse_milestone_value("   "), (None, None));
        assert_eq!(parse_milestone_value("none"), (None, None));
        assert_eq!(parse_milestone_value("None"), (None, None));
        assert_eq!(parse_milestone_value("NULL"), (None, None));
        assert_eq!(
            parse_milestone_value("M1: Core"),
            (None, Some("M1: Core".to_string()))
        );
        assert_eq!(
            parse_milestone_value("마일스톤\n1단계"),
            (None, Some("마일스톤 1단계".to_string()))
        );

        let long_kr = "가".repeat(MAX_MILESTONE_TITLE_CHARS + 20);
        let (num, title) = parse_milestone_value(&long_kr);
        assert_eq!(num, None);
        let title = title.expect("truncated Korean milestone title");
        assert_eq!(title.chars().count(), MAX_MILESTONE_TITLE_CHARS);
    }

    #[test]
    fn detect_milestone_events_gh_cli_api_mcp_and_set_e_multiclause() {
        // gh issue create --milestone emits both events; detect_issue_tool_call keeps primary event.
        let events = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": "gh issue create --title \"작업\" --milestone 3"})),
            Some(&json!("https://github.com/owner/repo/issues/11\n")),
            false,
        );
        assert_eq!(
            events,
            vec![
                IssueToolEvent::IssueFiledOrLinked {
                    number: Some(11),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/issues/11".to_string()),
                    title: Some("작업".to_string()),
                },
                IssueToolEvent::MilestoneAssigned {
                    target_number: Some(11),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/issues/11".to_string()),
                    milestone_number: Some(3),
                    milestone_title: None,
                },
            ]
        );
        assert_eq!(
            detect_issue_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "gh issue create --title \"작업\" --milestone 3"})),
                Some(&json!("https://github.com/owner/repo/issues/11\n")),
                false,
            ),
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(11),
                repo: Some("owner/repo".to_string()),
                url: Some("https://github.com/owner/repo/issues/11".to_string()),
                title: Some("작업".to_string()),
            })
        );

        // Short flags: -m2, --milestone=M1 on gh issue edit / gh pr create / gh pr edit.
        let edit_events = detect_issue_tool_events(
            "bash",
            Some(&json!({"command": "gh -R Owner/Repo issue edit 15 -m2"})),
            None,
            false,
        );
        assert_eq!(edit_events.len(), 2);
        assert_eq!(
            edit_events[1],
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(15),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(2),
                milestone_title: None,
            }
        );

        let pr_create_events = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": "gh pr create --body \"Closes #11\" --milestone=\"M1 Core\""})),
            Some(&json!("https://github.com/owner/repo/pull/22\n")),
            false,
        );
        assert_eq!(
            pr_create_events,
            vec![
                IssueToolEvent::PrBodyReferences { refs: vec![11] },
                IssueToolEvent::MilestoneAssigned {
                    target_number: Some(22),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/pull/22".to_string()),
                    milestone_number: None,
                    milestone_title: Some("M1 Core".to_string()),
                },
            ]
        );

        let pr_edit_events = detect_issue_tool_events(
            "shell",
            Some(&json!({"CommandLine": "gh pr edit 22 -m 4"})),
            None,
            false,
        );
        assert_eq!(
            pr_edit_events,
            vec![IssueToolEvent::MilestoneAssigned {
                target_number: Some(22),
                repo: None,
                url: None,
                milestone_number: Some(4),
                milestone_title: None,
            }]
        );
        assert_eq!(
            detect_issue_tool_call(
                "shell",
                Some(&json!({"CommandLine": "gh pr edit 22 -m 4"})),
                None,
                false,
            ),
            Some(IssueToolEvent::MilestoneAssigned {
                target_number: Some(22),
                repo: None,
                url: None,
                milestone_number: Some(4),
                milestone_title: None,
            })
        );

        // gh api PATCH variations.
        for cmd in [
            "gh api -X PATCH repos/Owner/Repo/issues/9 -F milestone=2",
            "gh api --method PATCH /repos/Owner/Repo/issues/9 -Fmilestone=2",
            "gh api --method=PATCH \"repos/Owner/Repo/issues/9\" --field=milestone=2",
            "gh api -XPATCH repos/Owner/Repo/issues/9 -f milestone=2",
            "gh api -X PATCH repos/Owner/Repo/issues/9 --raw-field=milestone=2",
        ] {
            assert_eq!(
                detect_issue_tool_events(
                    "run_command",
                    Some(&json!({"CommandLine": cmd})),
                    None,
                    false,
                ),
                vec![IssueToolEvent::MilestoneAssigned {
                    target_number: Some(9),
                    repo: Some("owner/repo".to_string()),
                    url: None,
                    milestone_number: Some(2),
                    milestone_title: None,
                }],
                "failed for cmd: {cmd}"
            );
        }

        // Reject non-PATCH or null milestone on gh api.
        for rejected in [
            "gh api repos/owner/repo/issues/9 -F milestone=2",
            "gh api -X POST repos/owner/repo/issues/9 -F milestone=2",
            "gh api -X PATCH repos/owner/repo/issues/9 -F milestone=null",
            "gh api -X PATCH repos/owner/repo/issues/9 -F milestone=0",
        ] {
            assert!(
                detect_issue_tool_events(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                )
                .is_empty(),
                "should reject: {rejected}"
            );
        }

        // Unconditional `set -euo pipefail` multi-clause emits all guarded events.
        let multi = concat!(
            "set -euo pipefail\n",
            "gh issue create --title \"Multi\"\n",
            "gh api -X PATCH repos/owner/repo/issues/31 -F milestone=5\n",
        );
        let multi_events = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": multi})),
            Some(&json!("https://github.com/owner/repo/issues/31\n")),
            false,
        );
        assert_eq!(multi_events.len(), 2);
        assert!(matches!(
            multi_events[0],
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(31),
                ..
            }
        ));
        assert_eq!(
            multi_events[1],
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(31),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(5),
                milestone_title: None,
            }
        );

        // Unsafe / disabled / conditional `set -e` multi-clause commands must NOT emit unguarded clauses.
        for rejected in [
            "set -e\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2 | cat\necho done",
            "set -e\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2 || true\necho done",
            "set -e\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2 &\necho done",
            "set -e\n! gh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\necho done",
            "set -e\nset +e\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\necho done",
            "false && set -e\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\necho done",
            "set -e\nif false; then\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\nfi\necho done",
            "gh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\necho done",
        ] {
            assert!(
                detect_issue_tool_events(
                    "run_command",
                    Some(&json!({"CommandLine": rejected})),
                    None,
                    false,
                )
                .is_empty(),
                "should reject unguarded multi-clause: {rejected}"
            );
        }

        // MCP create_issue / link_issue / pull_request_create milestone parsing.
        let mcp_issue = detect_issue_tool_events(
            "mcp_t3-code_create_issue",
            Some(&json!({"title": "M", "milestone": 2})),
            Some(&json!({
                "structuredContent": {
                    "number": 44,
                    "url": "https://github.com/owner/repo/issues/44",
                    "milestone": {"number": 2, "title": "M2"}
                }
            })),
            false,
        );
        assert_eq!(
            mcp_issue,
            vec![
                IssueToolEvent::IssueFiledOrLinked {
                    number: Some(44),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/issues/44".to_string()),
                    title: Some("M".to_string()),
                },
                IssueToolEvent::MilestoneAssigned {
                    target_number: Some(44),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/issues/44".to_string()),
                    milestone_number: Some(2),
                    milestone_title: Some("M2".to_string()),
                },
            ]
        );

        let mcp_pr = detect_issue_tool_events(
            "pull_request_create",
            Some(&json!({"body": "Closes #44", "milestone": "M2"})),
            Some(&json!({"url": "https://github.com/owner/repo/pull/45"})),
            false,
        );
        assert_eq!(
            mcp_pr,
            vec![
                IssueToolEvent::PrBodyReferences { refs: vec![44] },
                IssueToolEvent::MilestoneAssigned {
                    target_number: Some(45),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/pull/45".to_string()),
                    milestone_number: None,
                    milestone_title: Some("M2".to_string()),
                },
            ]
        );
    }

    #[test]
    fn apply_milestone_assigned_updates_issue_clears_stale_and_preserves_on_relink() {
        let mut tracking = IssueTracking::default();
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: Some("https://github.com/owner/repo/issues/10".to_string()),
                title: Some("Issue 10".to_string()),
            },
        );
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(1),
                milestone_title: Some("M1".to_string()),
            },
        );
        assert_eq!(tracking.milestone_number, Some(1));
        assert_eq!(tracking.milestone, "M1");
        assert_eq!(tracking.linked[0].milestone_number, Some(1));
        assert_eq!(tracking.linked[0].milestone, "M1");

        // Re-linking same issue keeps milestone fields intact.
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: Some("https://github.com/owner/repo/issues/10".to_string()),
                title: Some("Issue 10 Updated".to_string()),
            },
        );
        assert_eq!(tracking.linked[0].title, "Issue 10 Updated");
        assert_eq!(tracking.linked[0].milestone_number, Some(1));
        assert_eq!(tracking.linked[0].milestone, "M1");

        // Changing to a new milestone number without title clears stale title.
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(2),
                milestone_title: None,
            },
        );
        assert_eq!(tracking.milestone_number, Some(2));
        assert_eq!(tracking.milestone, "");
        assert_eq!(tracking.linked[0].milestone_number, Some(2));
        assert_eq!(tracking.linked[0].milestone, "");

        // Changing to a new title without number clears stale number.
        apply_issue_event(
            &mut tracking,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: None,
                milestone_title: Some("M3".to_string()),
            },
        );
        assert_eq!(tracking.milestone_number, None);
        assert_eq!(tracking.milestone, "M3");
        assert_eq!(tracking.linked[0].milestone_number, None);
        assert_eq!(tracking.linked[0].milestone, "M3");
    }

    #[test]
    fn milestone_cache_store_and_passive_tool_call_updates() {
        let dir = TempDir::new("ms-cache");
        let store = MilestoneCacheStore::new(Some(&dir.path));
        assert!(store.load().is_none());

        let m1 = MilestoneInfo {
            number: 1,
            title: "M1: Core".to_string(),
            state: "open".to_string(),
            due_on: "2026-06-01T00:00:00Z".to_string(),
            open_issues: 5,
            closed_issues: 2,
            description: "First milestone".to_string(),
        };
        let saved = store
            .upsert_repo("Owner/Repo", vec![m1.clone()])
            .expect("upsert repo");
        assert_eq!(saved.schema_version, MILESTONE_SCHEMA_VERSION);
        assert_eq!(saved.find_repo("owner/repo").unwrap().milestones, vec![m1]);

        // Passive GET array via MCP content[0].text envelope updates cache.
        let get_resp = json!({
            "content": [{
                "type": "text",
                "text": r#"[{"number":2,"title":"M2","state":"open","due_on":"2026-07-01T00:00:00Z","open_issues":3,"closed_issues":1,"description":"Second"}]"#
            }]
        });
        assert!(maybe_update_milestone_cache_from_tool_call(
            "run_command",
            Some(&json!({"CommandLine": "gh api repos/owner/repo/milestones?state=open"})),
            Some(&get_resp),
            false,
            Some(&dir.path),
        ));
        let loaded = store.load().expect("loaded cache");
        assert_eq!(loaded.find_repo("owner/repo").unwrap().milestones.len(), 1);
        assert_eq!(loaded.find_repo("owner/repo").unwrap().milestones[0].number, 2);

        // Passive POST single object via structuredContent upserts without wiping existing entries.
        let post_resp = json!({
            "structuredContent": {
                "number": 3,
                "title": "M3",
                "state": "open",
                "open_issues": 0,
                "closed_issues": 0
            }
        });
        assert!(maybe_update_milestone_cache_from_tool_call(
            "bash",
            Some(&json!({"command": "gh api -X POST repos/owner/repo/milestones -f title=M3"})),
            Some(&post_resp),
            false,
            Some(&dir.path),
        ));
        let loaded = store.load().unwrap();
        let nums: Vec<u64> = loaded
            .find_repo("owner/repo")
            .unwrap()
            .milestones
            .iter()
            .map(|m| m.number)
            .collect();
        assert_eq!(nums, vec![2, 3]);

        // Passive PATCH single object via output string updates existing entry.
        let patch_resp = json!({
            "output": r#"{"number":3,"title":"M3","state":"closed","open_issues":0,"closed_issues":4}"#
        });
        assert!(maybe_update_milestone_cache_from_tool_call(
            "run_command",
            Some(&json!({"CommandLine": "gh api -X PATCH repos/owner/repo/milestones/3 -f state=closed"})),
            Some(&patch_resp),
            false,
            Some(&dir.path),
        ));
        let m3 = store
            .load()
            .unwrap()
            .find_repo("owner/repo")
            .unwrap()
            .milestones
            .iter()
            .find(|m| m.number == 3)
            .cloned()
            .unwrap();
        assert_eq!(m3.state, "closed");
        assert_eq!(m3.closed_issues, 4);

        // Empty, malformed, error, or non-milestone responses must NEVER overwrite cache.
        for (resp, has_err) in [
            (json!("[]"), false),
            (json!("not json"), false),
            (json!([{"number": 99, "title": "PR", "pull_request": {}}]), false),
            (json!([{"number": 99, "title": "Err", "state": "open"}]), true),
        ] {
            assert!(!maybe_update_milestone_cache_from_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "gh api repos/owner/repo/milestones"})),
                Some(&resp),
                has_err,
                Some(&dir.path),
            ));
        }
        assert_eq!(
            store.load().unwrap().find_repo("owner/repo").unwrap().milestones.len(),
            2
        );

        assert!(store.clear().unwrap());
        assert!(!store.clear().unwrap());
        assert!(store.load().is_none());
    }

    #[test]
    fn detect_repo_from_git_config_standard_worktree_and_url_formats() {
        // Standard .git/config with https, ssh, git@ and nested cwd.
        let repo_https = TempDir::new("git-https");
        repo_https.write(
            ".git/config",
            b"[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/Owner/My-Repo.git\n",
        );
        let sub = repo_https.path.join("src/nested");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            detect_repo_from_git_config(&[], Some(&sub.to_string_lossy())),
            Some("owner/my-repo".to_string())
        );

        let repo_ssh = TempDir::new("git-ssh");
        repo_ssh.write(
            ".git/config",
            b"[remote \"origin\"]\n\turl = git@github.com:Org/Service.git\n",
        );
        assert_eq!(
            detect_repo_from_git_config(&[repo_ssh.path.to_string_lossy().into_owned()], None),
            Some("org/service".to_string())
        );

        let repo_ssh_scheme = TempDir::new("git-ssh-scheme");
        repo_ssh_scheme.write(
            ".git/config",
            b"[remote \"origin\"]\n\turl = ssh://git@github.com:22/Org/Tool\n",
        );
        assert_eq!(
            detect_repo_from_git_config(
                &[repo_ssh_scheme.path.to_string_lossy().into_owned()],
                None
            ),
            Some("org/tool".to_string())
        );

        // Git worktree `.git` file -> gitdir -> commondir -> main config.
        let wt_root = TempDir::new("git-wt");
        wt_root.write(
            "main/.git/config",
            b"[remote \"origin\"]\n\turl = https://github.com/Owner/Worktree-Repo.git\n",
        );
        wt_root.write("main/.git/worktrees/w1/commondir", b"../..\n");
        let gitdir = wt_root.path.join("main/.git/worktrees/w1");
        wt_root.write(
            "wt1/.git",
            format!("gitdir: {}\n", gitdir.to_string_lossy()).as_bytes(),
        );
        let wt_dir = wt_root.path.join("wt1");
        assert_eq!(
            detect_repo_from_git_config(&[wt_dir.to_string_lossy().into_owned()], None),
            Some("owner/worktree-repo".to_string())
        );

        // Non-GitHub remotes must return None.
        let non_gh = TempDir::new("git-non-gh");
        non_gh.write(
            ".git/config",
            b"[remote \"origin\"]\n\turl = https://gitlab.com/owner/repo.git\n",
        );
        assert_eq!(
            detect_repo_from_git_config(&[non_gh.path.to_string_lossy().into_owned()], None),
            None
        );
    }

    #[test]
    fn today_utc_ymd_and_civil_from_days_leap_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_818), (2026, 12, 31));

        let today = today_utc_ymd();
        assert_eq!(today.len(), 10);
        assert_eq!(&today[4..5], "-");
        assert_eq!(&today[7..8], "-");
        assert!(today[..4].bytes().all(|b| b.is_ascii_digit()));
        assert!(today[5..7].bytes().all(|b| b.is_ascii_digit()));
        assert!(today[8..10].bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn format_milestone_directive_hint_flags_overdue_completable_and_bounds() {
        // No open milestones -> None.
        let closed_only = vec![MilestoneInfo {
            number: 1,
            title: "Done".to_string(),
            state: "closed".to_string(),
            due_on: "2026-01-01T00:00:00Z".to_string(),
            open_issues: 0,
            closed_issues: 10,
            description: String::new(),
        }];
        assert!(format_milestone_directive_hint("owner/repo", &closed_only, "2026-05-01", true).is_none());

        let milestones = vec![
            MilestoneInfo {
                number: 1,
                title: "M1".to_string(),
                state: "open".to_string(),
                due_on: "2026-04-01T00:00:00Z".to_string(),
                open_issues: 12,
                closed_issues: 2,
                description: String::new(),
            },
            MilestoneInfo {
                number: 2,
                title: "M2".to_string(),
                state: "open".to_string(),
                due_on: String::new(),
                open_issues: 0,
                closed_issues: 5,
                description: String::new(),
            },
            MilestoneInfo {
                number: 3,
                title: "한글마일스톤".to_string(),
                state: "open".to_string(),
                due_on: "한글날짜테스트".to_string(),
                open_issues: 1,
                closed_issues: 0,
                description: String::new(),
            },
        ];

        let hint = format_milestone_directive_hint("Owner/Repo", &milestones, "2026-05-01", true)
            .expect("directive hint");
        assert!(!hint.contains('\n'));
        assert!(hint.starts_with("[milestone] "));
        assert!(hint.contains("required"));
        assert!(hint.contains("#1 M1(due:2026-04-01,12o/2c)"));
        assert!(hint.contains("#2 M2(0o/5c)"));
        assert!(hint.contains("overdue:#1"));
        assert!(hint.contains("close:#2"));
        assert!(hint.contains("gh api -X PATCH repos/owner/repo/issues/<n> -F milestone=<m>"));
        assert!(hint.chars().count() <= MAX_DIRECTIVE_CHARS);

        let optional_hint =
            format_milestone_directive_hint("owner/repo", &milestones, "2026-05-01", false)
                .expect("optional hint");
        assert!(!optional_hint.contains("required"));
    }

    #[test]
    fn evaluate_milestone_gate_fields_covers_issues_prs_exclusions_and_hint() {
        let mut issues = IssueTracking::default();
        apply_issue_event(
            &mut issues,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                title: Some("Task".to_string()),
            },
        );

        // Disabled gate returns None.
        assert!(evaluate_milestone_gate_fields(&issues, "", None, None, "", false, &[]).is_none());

        // Missing milestone on linked issue blocks.
        let msg = evaluate_milestone_gate_fields(&issues, "", None, None, "", true, &[])
            .expect("should block missing issue milestone");
        assert!(msg.contains("#10"));
        assert!(msg.contains("repos/owner/repo/issues/<n>"));

        // Excluded issue passes.
        assert!(
            evaluate_milestone_gate_fields(&issues, "", None, None, "", true, &[10]).is_none()
        );

        // Assigning milestone to linked issue clears issue gate.
        apply_issue_event(
            &mut issues,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(3),
                milestone_title: Some("M3".to_string()),
            },
        );
        apply_issue_event(
            &mut issues,
            IssueToolEvent::PrBodyReferences { refs: vec![10] },
        );
        assert!(evaluate_milestone_gate_fields(&issues, "", None, None, "", true, &[]).is_none());

        // Active OPEN PR without milestone blocks and suggests matching linked issue milestone.
        let pr_msg =
            evaluate_milestone_gate_fields(&issues, "OPEN", Some(25), None, "", true, &[])
                .expect("should block missing PR milestone");
        assert!(pr_msg.contains("PR #25"));
        assert!(pr_msg.contains("#10"));
        assert!(pr_msg.contains("#3 (M3)"));

        // PR with milestone passes; excluded PR passes; MERGED/CLOSED PR passes.
        assert!(
            evaluate_milestone_gate_fields(&issues, "OPEN", Some(25), Some(3), "", true, &[])
                .is_none()
        );
        assert!(
            evaluate_milestone_gate_fields(&issues, "OPEN", Some(25), None, "M3", true, &[])
                .is_none()
        );
        assert!(
            evaluate_milestone_gate_fields(&issues, "OPEN", Some(25), None, "", true, &[25])
                .is_none()
        );
        assert!(
            evaluate_milestone_gate_fields(&issues, "MERGED", Some(25), None, "", true, &[])
                .is_none()
        );
        assert!(
            evaluate_milestone_gate_fields(&issues, "CLOSED", Some(25), None, "", true, &[])
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn cli_gh_helpers_parse_milestones_and_unassigned_items_offline() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("fake-gh");
        let script = dir.path.join("fake-gh.sh");
        let body = r#"#!/bin/sh
case "$2" in
  repos/owner/repo/milestones\?state=open\&per_page=100)
    printf '%s\n' '[{"number":2,"title":"M2","state":"open","due_on":"2026-08-01T00:00:00Z","open_issues":4,"closed_issues":1,"description":"Desc"}]'
    ;;
  repos/owner/repo/issues\?state=open\&milestone=none\&per_page=100)
    printf '%s\n' '[{"number":5,"title":"Unassigned PR","pull_request":{"url":"https://api.github.com/repos/owner/repo/pulls/5"}},{"number":2,"title":"Unassigned Issue"},{"number":9,"title":"Excluded Issue"}]'
    ;;
  *)
    echo "unexpected endpoint: $2" >&2
    exit 1
    ;;
esac
"#;
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let bin = script.to_string_lossy().into_owned();
        let ms = fetch_repo_milestones_via_gh("Owner/Repo", "open", Some(&bin)).unwrap();
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].number, 2);
        assert_eq!(ms[0].title, "M2");
        assert_eq!(ms[0].open_issues, 4);

        assert!(fetch_repo_milestones_via_gh("Owner/Repo", "invalid", Some(&bin)).is_err());

        let unassigned = fetch_unassigned_items_via_gh("Owner/Repo", &[9], Some(&bin)).unwrap();
        assert_eq!(
            unassigned,
            vec![
                (2, "Unassigned Issue".to_string(), false),
                (5, "Unassigned PR".to_string(), true),
            ]
        );
    }

    #[test]
    fn extract_json_value_from_text_and_header_prefixed_milestone_caching() {
        let dir = TempDir::new("ms-header-cache");
        let store = MilestoneCacheStore::new(Some(&dir.path));

        // Direct JSON, Command output:, Output:, ---, and Korean preamble before separator.
        let cases = [
            "Exit code: 0\nCommand output:\n[{\"number\":1,\"title\":\"M1\",\"state\":\"open\",\"open_issues\":2,\"closed_issues\":1}]",
            "실행 완료 (한글 로그)\nOutput: [{\"number\":2,\"title\":\"M2\",\"state\":\"open\",\"open_issues\":1,\"closed_issues\":0}]",
            "Exit code: 0\n---\n[{\"number\":3,\"title\":\"M3\",\"state\":\"open\",\"open_issues\":0,\"closed_issues\":4}]",
            "[info] starting\nCommand Output:\n[{\"number\":4,\"title\":\"M4\",\"state\":\"open\",\"open_issues\":3,\"closed_issues\":2}]",
        ];

        for (idx, raw) in cases.iter().enumerate() {
            let expected_num = (idx + 1) as u64;
            let parsed = extract_json_value_from_text(raw).expect("should extract json");
            assert!(parsed.is_array());
            assert!(maybe_update_milestone_cache_from_tool_call(
                "run_command",
                Some(&json!({"CommandLine": "gh api repos/owner/repo/milestones?state=open"})),
                Some(&json!({"output": raw})),
                false,
                Some(&dir.path),
            ));
            let loaded = store.load().unwrap();
            let repo_ms = loaded.find_repo("owner/repo").unwrap();
            assert_eq!(repo_ms.milestones.len(), 1);
            assert_eq!(repo_ms.milestones[0].number, expected_num);
        }

        // Header-prefixed empty array must still return false and preserve existing cache.
        assert!(!maybe_update_milestone_cache_from_tool_call(
            "run_command",
            Some(&json!({"CommandLine": "gh api repos/owner/repo/milestones?state=open"})),
            Some(&json!({"output": "Exit code: 0\nCommand output:\n[]"})),
            false,
            Some(&dir.path),
        ));
        assert_eq!(
            store
                .load()
                .unwrap()
                .find_repo("owner/repo")
                .unwrap()
                .milestones[0]
                .number,
            4
        );
    }

    #[test]
    fn extract_json_value_from_text_skips_gh_spinner_and_backfills_milestone() {
        let spinner_obj = "Command exited with code 0.\n\nCommand output:\nWorking...\r\n{\"number\":10,\"milestone\":{\"number\":2,\"title\":\"M2\"}}";
        let parsed_obj = extract_json_value_from_text(spinner_obj).expect("should extract object");
        assert_eq!(parsed_obj["number"], 10);
        assert_eq!(parsed_obj["milestone"]["number"], 2);

        let events = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": "gh issue view 10 --json number,milestone,labels,title,url"})),
            Some(&json!({"output": spinner_obj})),
            false,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            IssueToolEvent::IssueMetadataObserved {
                number: Some(10),
                milestone_number: Some(2),
                milestone_title: Some(title),
                ..
            } if title == "M2"
        )));

        let spinner_arr = "Working...\n[{\"number\":1,\"title\":\"M1\",\"state\":\"open\"}]";
        let parsed_arr = extract_json_value_from_text(spinner_arr).expect("should extract array");
        assert!(parsed_arr.is_array());
        assert_eq!(parsed_arr[0]["number"], 1);
        assert_eq!(parsed_arr[0]["title"], "M1");

        assert!(extract_json_value_from_text("Working...\nnot json").is_none());
    }

    #[test]
    fn short_flag_m_equals_and_compact_consistency() {
        for (cmd, expected_num) in [
            ("gh -R owner/repo issue edit 10 -m=1", 1),
            ("gh -R owner/repo issue edit 10 -m1", 1),
            ("gh pr edit 20 -m=3", 3),
            ("gh pr edit 20 -m3", 3),
        ] {
            let events = detect_issue_tool_events(
                "run_command",
                Some(&json!({"CommandLine": cmd})),
                None,
                false,
            );
            let ms = events
                .iter()
                .find_map(|e| match e {
                    IssueToolEvent::MilestoneAssigned {
                        milestone_number, ..
                    } => *milestone_number,
                    _ => None,
                });
            assert_eq!(ms, Some(expected_num), "failed for {cmd}");
        }

        let pr_title_ms = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": "gh pr create --body \"Closes #10\" -m=\"M1 Core\""})),
            Some(&json!("https://github.com/owner/repo/pull/21\n")),
            false,
        );
        assert!(pr_title_ms.iter().any(|e| matches!(
            e,
            IssueToolEvent::MilestoneAssigned {
                milestone_title: Some(t),
                ..
            } if t == "M1 Core"
        )));
    }

    #[test]
    fn errexit_control_flow_tracking_across_and_or_pipe() {
        let suppressed_cmds = [
            "set -e\ncd repo && if [ -f x ]; then\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\nfi\necho done",
            "set -e\nfalse || while read x; do\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\ndone\necho done",
            "set -e\necho a | for i in 1; do\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\ndone\necho done",
            "set -e\ncd repo && if true; then\nset +e\nfi\ngh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\necho done",
        ];
        for cmd in suppressed_cmds {
            assert!(
                detect_issue_tool_events(
                    "run_command",
                    Some(&json!({"CommandLine": cmd})),
                    None,
                    false,
                )
                .is_empty(),
                "expected suppression for:\n{cmd}"
            );
        }

        // Guarded command AFTER the `if ... fi` block is still captured when errexit stays active.
        let mixed = concat!(
            "set -e\n",
            "cd repo && if [ -f x ]; then\n",
            "gh api -X PATCH repos/owner/repo/issues/1 -F milestone=2\n",
            "fi\n",
            "gh api -X PATCH repos/owner/repo/issues/2 -F milestone=3\n",
            "echo done\n",
        );
        let events = detect_issue_tool_events(
            "run_command",
            Some(&json!({"CommandLine": mixed})),
            None,
            false,
        );
        assert_eq!(
            events,
            vec![IssueToolEvent::MilestoneAssigned {
                target_number: Some(2),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(3),
                milestone_title: None,
            }]
        );
    }

    #[test]
    fn placeholder_owner_repo_and_gh_api_response_enrichment() {
        let dir = TempDir::new("ms-placeholder");

        // Without default_repo, placeholder endpoints fail closed.
        assert!(detect_issue_tool_events_with_repo(
            "run_command",
            Some(&json!({"CommandLine": "gh api -X PATCH repos/{owner}/{repo}/issues/15 -F milestone=2"})),
            None,
            false,
            None,
        )
        .is_empty());

        // With default_repo + header-prefixed response JSON, enriches html_url and milestone title.
        let resp = json!({
            "output": "Exit code: 0\nCommand output:\n{\"number\":15,\"url\":\"https://api.github.com/repos/owner/repo/issues/15\",\"html_url\":\"https://github.com/owner/repo/pull/15\",\"milestone\":{\"number\":2,\"title\":\"M2\"}}"
        });
        for endpoint in [
            "repos/{owner}/{repo}/issues/15",
            "repos/:owner/:repo/issues/15",
            "repos/{OWNER}/{REPO}/issues/15",
        ] {
            let cmd = format!("gh api -X PATCH {} -F milestone=2", endpoint);
            let events = detect_issue_tool_events_with_repo(
                "run_command",
                Some(&json!({"CommandLine": cmd})),
                Some(&resp),
                false,
                Some("Owner/Repo"),
            );
            assert_eq!(
                events,
                vec![IssueToolEvent::MilestoneAssigned {
                    target_number: Some(15),
                    repo: Some("owner/repo".to_string()),
                    url: Some("https://github.com/owner/repo/pull/15".to_string()),
                    milestone_number: Some(2),
                    milestone_title: Some("M2".to_string()),
                }],
                "failed for endpoint {endpoint}"
            );
        }

        // Passive cache update with `{owner}/{repo}` and `:owner/:repo`.
        let list_resp = json!({
            "output": "Exit code: 0\n---\n[{\"number\":5,\"title\":\"M5\",\"state\":\"open\",\"open_issues\":1,\"closed_issues\":0}]"
        });
        assert!(!maybe_update_milestone_cache_from_tool_call_with_repo(
            "run_command",
            Some(&json!({"CommandLine": "gh api repos/{owner}/{repo}/milestones?state=open"})),
            Some(&list_resp),
            false,
            Some(&dir.path),
            None,
        ));
        assert!(maybe_update_milestone_cache_from_tool_call_with_repo(
            "run_command",
            Some(&json!({"CommandLine": "gh api repos/:owner/:repo/milestones?state=open"})),
            Some(&list_resp),
            false,
            Some(&dir.path),
            Some("Owner/Repo"),
        ));
        let store = MilestoneCacheStore::new(Some(&dir.path));
        assert_eq!(
            store
                .load()
                .unwrap()
                .find_repo("owner/repo")
                .unwrap()
                .milestones[0]
                .number,
            5
        );
    }

    #[test]
    fn labels_extraction_and_passive_gh_issue_view_without_spurious_linking() {
        // Backward-compatible deserialization of LinkedIssue without `labels`.
        let legacy: LinkedIssue =
            serde_json::from_str(r#"{"number":1,"repo":"o/r","title":"Old"}"#).unwrap();
        assert!(legacy.labels.is_empty());

        // gh issue create with labels emits IssueFiledOrLinked + IssueMetadataObserved;
        // detect_issue_tool_call still prefers IssueFiledOrLinked.
        let create_cmd = json!({
            "CommandLine": "gh issue create --title \"Task\" --label \"Bug, P2\" -l=Maintenance"
        });
        let create_resp = json!("https://github.com/owner/repo/issues/10\n");
        let events = detect_issue_tool_events(
            "run_command",
            Some(&create_cmd),
            Some(&create_resp),
            false,
        );
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                ..
            }
        ));
        assert_eq!(
            events[1],
            IssueToolEvent::IssueMetadataObserved {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: Some("https://github.com/owner/repo/issues/10".to_string()),
                labels: vec![
                    "bug".to_string(),
                    "p2".to_string(),
                    "maintenance".to_string()
                ],
                milestone_number: None,
                milestone_title: None,
            }
        );
        assert!(matches!(
            detect_issue_tool_call("run_command", Some(&create_cmd), Some(&create_resp), false),
            Some(IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                ..
            })
        ));

        let mut tracking = IssueTracking::default();
        for ev in events {
            apply_issue_event(&mut tracking, ev);
        }
        assert_eq!(tracking.linked.len(), 1);
        assert_eq!(tracking.linked[0].labels, vec!["bug", "p2", "maintenance"]);

        // Passive `gh issue view` on an UNLINKED issue #99 must NOT link #99 or touch tracking.milestone.
        let view_unlinked = detect_issue_tool_events_with_repo(
            "run_command",
            Some(&json!({"CommandLine": "gh issue view 99 --json number,labels,milestone"})),
            Some(&json!({
                "output": "Exit code: 0\nCommand output:\n{\"number\":99,\"labels\":[{\"name\":\"epic\"}],\"milestone\":{\"number\":7,\"title\":\"M7\"}}"
            })),
            false,
            Some("owner/repo"),
        );
        assert_eq!(view_unlinked.len(), 1);
        for ev in view_unlinked {
            apply_issue_event(&mut tracking, ev);
        }
        assert_eq!(tracking.linked.len(), 1);
        assert_eq!(tracking.linked[0].number, 10);
        assert_eq!(tracking.milestone_number, None);
        assert_eq!(tracking.milestone, "");

        // Passive `gh issue view` on the ALREADY-LINKED issue #10 merges labels and milestone.
        let view_linked = detect_issue_tool_events_with_repo(
            "run_command",
            Some(&json!({"CommandLine": "gh issue view 10 --json labels,milestone"})),
            Some(&json!({
                "output": "Output:\n{\"labels\":[{\"name\":\"P2\"},{\"name\":\"ops\"}],\"milestone\":{\"number\":2,\"title\":\"M2\"}}"
            })),
            false,
            Some("owner/repo"),
        );
        assert_eq!(view_linked.len(), 1);
        for ev in view_linked {
            apply_issue_event(&mut tracking, ev);
        }
        assert_eq!(
            tracking.linked[0].labels,
            vec!["bug", "p2", "maintenance", "ops"]
        );
        assert_eq!(tracking.linked[0].milestone_number, Some(2));
        assert_eq!(tracking.linked[0].milestone, "M2");

        // MCP create_issue labels extraction.
        let mcp_events = detect_issue_tool_events(
            "mcp_t3-code_create_issue",
            Some(&json!({"title": "MCP", "labels": ["Enhancement", "P1"]})),
            Some(&json!({
                "structuredContent": {
                    "number": 33,
                    "url": "https://github.com/owner/repo/issues/33",
                    "labels": [{"name": "P1"}, {"name": "infra"}]
                }
            })),
            false,
        );
        assert!(mcp_events.iter().any(|e| matches!(
            e,
            IssueToolEvent::IssueMetadataObserved { labels, .. }
            if labels == &vec!["p1".to_string(), "infra".to_string(), "enhancement".to_string()]
        )));
    }

    #[test]
    fn cache_freshness_upsert_single_and_cold_stale_directives() {
        let dir = TempDir::new("ms-freshness");
        let store = MilestoneCacheStore::new(Some(&dir.path));

        let m1 = MilestoneInfo {
            number: 1,
            title: "M1".to_string(),
            state: "open".to_string(),
            due_on: "2026-06-01T08:00:00Z".to_string(),
            open_issues: 2,
            closed_issues: 1,
            description: String::new(),
        };
        let saved = store.upsert_single("owner/repo", m1.clone()).unwrap();
        let entry = saved.find_repo("owner/repo").unwrap();
        assert!(entry.has_open_milestones());
        assert!(!entry.is_stale(entry.updated_at + 60.0, 3600));
        assert!(entry.is_stale(entry.updated_at + 4000.0, 3600));

        let empty_entry = RepoMilestones::default();
        assert!(!empty_entry.has_open_milestones());
        assert!(empty_entry.is_stale(1000.0, 3600));

        let stale_hint = format_milestone_directive_hint_with_freshness(
            "owner/repo",
            &[m1],
            "2026-05-01",
            true,
            true,
        )
        .unwrap();
        assert!(stale_hint.contains("stale: run 'agentwf milestone sync'"));
        assert!(stale_hint.contains("PR=Closes"));
        assert!(stale_hint.chars().count() <= MAX_DIRECTIVE_CHARS);

        let cold_req = format_milestone_cold_hint("Owner/Repo", true);
        assert!(cold_req.starts_with("[milestone] required | cache missing for owner/repo"));
        assert!(cold_req.contains("agentwf milestone sync"));
        assert!(cold_req.chars().count() <= MAX_DIRECTIVE_CHARS);

        let cold_opt = format_milestone_cold_hint("owner/repo", false);
        assert!(cold_opt.starts_with("[milestone] cache missing for owner/repo"));
        assert!(!cold_opt.contains("required"));
    }

    #[test]
    fn evaluate_milestone_gate_full_label_exclusions_closed_and_pr_mismatch() {
        let cached = vec![
            MilestoneInfo {
                number: 1,
                title: "M1 Open".to_string(),
                state: "open".to_string(),
                due_on: String::new(),
                open_issues: 3,
                closed_issues: 1,
                description: String::new(),
            },
            MilestoneInfo {
                number: 2,
                title: "M2 Open".to_string(),
                state: "open".to_string(),
                due_on: String::new(),
                open_issues: 2,
                closed_issues: 0,
                description: String::new(),
            },
            MilestoneInfo {
                number: 9,
                title: "M9 Closed".to_string(),
                state: "closed".to_string(),
                due_on: String::new(),
                open_issues: 0,
                closed_issues: 10,
                description: String::new(),
            },
        ];

        // 1) Label exclusion exempts an unassigned issue.
        let mut issues = IssueTracking::default();
        apply_issue_event(
            &mut issues,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                title: Some("Maint".to_string()),
            },
        );
        apply_issue_event(
            &mut issues,
            IssueToolEvent::IssueMetadataObserved {
                number: Some(10),
                repo: Some("owner/repo".to_string()),
                url: None,
                labels: vec!["maintenance".to_string()],
                milestone_number: None,
                milestone_title: None,
            },
        );
        let excl_labels = vec!["Maintenance".to_string()];
        let ctx_excl = MilestoneGateContext {
            issues: &issues,
            pr_state: "",
            pr_number: None,
            pr_repo: "",
            pr_milestone_number: None,
            pr_milestone: "",
            require_milestone: true,
            exclude_issues: &[],
            exclude_labels: &excl_labels,
            repo_hint: Some("owner/repo"),
            cached_milestones: &cached,
        };
        assert!(evaluate_milestone_gate_full(&ctx_excl).is_none());

        // 2) Closed milestone on linked issue is rejected with open milestones listed.
        let mut closed_issues = IssueTracking::default();
        apply_issue_event(
            &mut closed_issues,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(11),
                repo: Some("owner/repo".to_string()),
                url: None,
                title: Some("Old".to_string()),
            },
        );
        apply_issue_event(
            &mut closed_issues,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(11),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: Some(9),
                milestone_title: None,
            },
        );
        let ctx_closed = MilestoneGateContext {
            issues: &closed_issues,
            pr_state: "",
            pr_number: None,
            pr_repo: "",
            pr_milestone_number: None,
            pr_milestone: "",
            require_milestone: true,
            exclude_issues: &[],
            exclude_labels: &[],
            repo_hint: Some("owner/repo"),
            cached_milestones: &cached,
        };
        let closed_msg = evaluate_milestone_gate_full(&ctx_closed).expect("closed must block");
        assert!(closed_msg.contains("closed milestone #9 (M9 Closed) on issue #11"));
        assert!(closed_msg.contains("open: #1 M1 Open, #2 M2 Open"));

        // 3) PR <-> Closes #<n> mismatch blocks, while cache-resolved number <-> title match passes.
        let mut mismatch_issues = IssueTracking::default();
        apply_issue_event(
            &mut mismatch_issues,
            IssueToolEvent::IssueFiledOrLinked {
                number: Some(12),
                repo: Some("owner/repo".to_string()),
                url: None,
                title: Some("Feat".to_string()),
            },
        );
        apply_issue_event(
            &mut mismatch_issues,
            IssueToolEvent::MilestoneAssigned {
                target_number: Some(12),
                repo: Some("owner/repo".to_string()),
                url: None,
                milestone_number: None,
                milestone_title: Some("M1 Open".to_string()),
            },
        );
        apply_issue_event(
            &mut mismatch_issues,
            IssueToolEvent::PrBodyReferences { refs: vec![12] },
        );

        // Cache resolves PR #1 == Issue "M1 Open" (#1) -> passes!
        let ctx_match = MilestoneGateContext {
            issues: &mismatch_issues,
            pr_state: "OPEN",
            pr_number: Some(50),
            pr_repo: "owner/repo",
            pr_milestone_number: Some(1),
            pr_milestone: "",
            require_milestone: true,
            exclude_issues: &[],
            exclude_labels: &[],
            repo_hint: None,
            cached_milestones: &cached,
        };
        assert!(evaluate_milestone_gate_full(&ctx_match).is_none());

        // PR #2 vs Closes #12 "M1 Open" (#1) -> blocks!
        let ctx_mismatch = MilestoneGateContext {
            issues: &mismatch_issues,
            pr_state: "OPEN",
            pr_number: Some(50),
            pr_repo: "owner/repo",
            pr_milestone_number: Some(2),
            pr_milestone: "",
            require_milestone: true,
            exclude_issues: &[],
            exclude_labels: &[],
            repo_hint: None,
            cached_milestones: &cached,
        };
        let mismatch_msg =
            evaluate_milestone_gate_full(&ctx_mismatch).expect("mismatch must block");
        assert!(mismatch_msg.contains("PR #50 milestone #2 (M2 Open) conflicts with Closes #12 milestone #1 (M1 Open)"));

        // Closed milestone on active PR (without pr_number) reports "active PR".
        let ctx_pr_closed = MilestoneGateContext {
            issues: &IssueTracking::default(),
            pr_state: "OPEN",
            pr_number: None,
            pr_repo: "owner/repo",
            pr_milestone_number: None,
            pr_milestone: "M9 Closed",
            require_milestone: true,
            exclude_issues: &[],
            exclude_labels: &[],
            repo_hint: None,
            cached_milestones: &cached,
        };
        let pr_closed_msg =
            evaluate_milestone_gate_full(&ctx_pr_closed).expect("closed PR milestone must block");
        assert!(pr_closed_msg.contains("closed milestone #9 (M9 Closed) on active PR"));
    }

    #[test]
    fn normalize_due_on_iso_validation_and_expansion() {
        assert_eq!(
            normalize_due_on_iso("2026-06-15").unwrap(),
            "2026-06-15T08:00:00Z"
        );
        assert_eq!(
            normalize_due_on_iso(" 2024-02-29 ").unwrap(),
            "2024-02-29T08:00:00Z"
        );
        assert_eq!(
            normalize_due_on_iso("2026-06-15T23:59:59Z").unwrap(),
            "2026-06-15T23:59:59Z"
        );

        for invalid in [
            "",
            "2026-02-29",
            "2026-04-31",
            "2026-13-01",
            "2026-00-10",
            "2026-06-00",
            "2026-06-15T24:00:00Z",
            "2026-06-15T08:60:00Z",
            "not-a-date",
        ] {
            assert!(
                normalize_due_on_iso(invalid).is_err(),
                "should reject {invalid:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cli_gh_upkeep_helpers_filtered_create_update_and_assign_offline() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("fake-gh-upkeep");
        let log_file = dir.path.join("args.log");
        let script = dir.path.join("fake-gh.sh");
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
case "$*" in
  "api repos/owner/repo/issues?state=open&milestone=none&per_page=100")
    printf '%s\n' '[{{"number":2,"title":"Keep","labels":[{{"name":"bug"}}]}},{{"number":3,"title":"Skip Label","labels":[{{"name":"Maintenance"}}]}},{{"number":4,"title":"Skip Num","labels":[]}}]'
    ;;
  "api -X POST repos/owner/repo/milestones -f title=M5 -f due_on=2026-09-01T08:00:00Z -f description=Release")
    printf '%s\n' '{{"number":5,"title":"M5","state":"open","due_on":"2026-09-01T08:00:00Z","open_issues":0,"closed_issues":0,"description":"Release"}}'
    ;;
  "api -X PATCH repos/owner/repo/milestones/5 -f title=M5v2 -F due_on=null -f state=closed")
    printf '%s\n' '{{"number":5,"title":"M5v2","state":"closed","due_on":null,"open_issues":0,"closed_issues":3,"description":"Release"}}'
    ;;
  "api -X PATCH repos/owner/repo/issues/12 -F milestone=5")
    printf '%s\n' '{{"number":12}}'
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 1
    ;;
esac
"#,
            log_file.to_string_lossy()
        );
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let bin = script.to_string_lossy().into_owned();

        // Filtered unassigned list excludes issue #4 and label "maintenance" (#3).
        let excl_labels = vec!["maintenance".to_string()];
        let items = fetch_unassigned_items_via_gh_filtered(
            "Owner/Repo",
            &[4],
            &excl_labels,
            Some(&bin),
        )
        .unwrap();
        assert_eq!(items, vec![(2, "Keep".to_string(), false)]);

        // Create milestone
        let created = create_repo_milestone_via_gh(
            "Owner/Repo",
            "M5",
            Some("2026-09-01"),
            Some("Release"),
            Some(&bin),
        )
        .unwrap();
        assert_eq!(created.number, 5);
        assert_eq!(created.due_on, "2026-09-01T08:00:00Z");

        // Update milestone with clear_due_on=true and state=closed
        let updated = update_repo_milestone_via_gh(
            "Owner/Repo",
            5,
            Some("M5v2"),
            None,
            true,
            None,
            Some("closed"),
            Some(&bin),
        )
        .unwrap();
        assert_eq!(updated.title, "M5v2");
        assert_eq!(updated.state, "closed");
        assert_eq!(updated.due_on, "");

        // Contradictory due_on + clear_due_on rejected before invoking gh
        assert!(update_repo_milestone_via_gh(
            "Owner/Repo",
            5,
            None,
            Some("2026-09-01"),
            true,
            None,
            None,
            Some(&bin),
        )
        .is_err());

        // Assign milestone to issue/PR
        assign_issue_milestone_via_gh("Owner/Repo", 12, 5, Some(&bin)).unwrap();
    }

    #[test]
    fn extract_json_tolerates_bracketed_log_prefix_and_cr_spinner() {
        let bracketed = "Command exited with code 0.\n\nCommand output:\n[info] Working...\n{\"number\":10,\"milestone\":{\"number\":2,\"title\":\"M2\"}}";
        let val = extract_json_value_from_text(bracketed).expect("should skip [info] prefix");
        assert_eq!(val["number"], 10);
        assert_eq!(val["milestone"]["number"], 2);

        let cr_spinner = "Working...\r{\"number\":11,\"milestone\":{\"number\":3,\"title\":\"M3\"}}";
        let val2 = extract_json_value_from_text(cr_spinner).expect("should parse after CR spinner");
        assert_eq!(val2["number"], 11);
        assert_eq!(val2["milestone"]["number"], 3);
    }
}
