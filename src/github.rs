//! GitHub Issues, Project board tracking, and `.github/` template discovery.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use crate::hooks::final_clause_safe_and_segments;
use crate::state::{now_secs, truncate_chars};

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_URL_CHARS: usize = 512;
const MAX_REPO_CHARS: usize = 160;
const MAX_TITLE_CHARS: usize = 200;
const MAX_NAME_CHARS: usize = 80;
const MAX_ABOUT_CHARS: usize = 160;
const MAX_LABEL_CHARS: usize = 48;
const MAX_LABELS_PER_TEMPLATE: usize = 10;
const MAX_PR_HEADINGS: usize = 12;
const MAX_HEADING_CHARS: usize = 64;
const MAX_ISSUE_TEMPLATES: usize = 16;
const MAX_DIRECTIVE_CHARS: usize = 400;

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
    pub last_updated_at: f64,
}

/// Normalized issue/board/PR-reference event extracted from a completed tool call.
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

fn parse_gh_issue_cmd(
    subcmd: &str,
    args: &[ShellToken],
    mut repo: Option<String>,
    response: Option<&Value>,
) -> Option<IssueToolEvent> {
    let mut url: Option<String> = None;
    let mut number: Option<u64> = None;
    let mut title: Option<String> = None;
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
        if matches!(
            t,
            "--body"
                | "-b"
                | "--body-file"
                | "-F"
                | "--label"
                | "-l"
                | "--assignee"
                | "-a"
                | "--milestone"
                | "-m"
                | "--project"
                | "-p"
                | "--template"
                | "-T"
                | "--add-label"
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

    Some(IssueToolEvent::IssueFiledOrLinked {
        number,
        repo,
        url,
        title,
    })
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

fn parse_gh_pr_create_refs(args: &[ShellToken]) -> Option<IssueToolEvent> {
    let mut body: Option<String> = None;
    let mut i = 0usize;

    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--help" || t == "-h" || t == "--dry-run" {
            return None;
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
        i += 1;
    }

    let refs = extract_closes_refs(&body?);
    if refs.is_empty() {
        None
    } else {
        Some(IssueToolEvent::PrBodyReferences { refs })
    }
}

fn detect_gh_issue_segment(segment: &str, response: Option<&Value>) -> Option<IssueToolEvent> {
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

    let group = raw_tokens.get(idx).map(|t| t.text.as_str())?;
    let subcmd = raw_tokens.get(idx + 1).map(|t| t.text.as_str())?;
    let args = &raw_tokens[idx + 2..];

    match (group, subcmd) {
        ("issue", "create") | ("issue", "edit") => {
            parse_gh_issue_cmd(subcmd, args, global_repo, response)
        }
        ("project", "item-add") => parse_gh_project_item_add(args),
        ("pr", "create") => parse_gh_pr_create_refs(args),
        _ => None,
    }
}

/// Detect a GitHub issue, project board, or PR closing-reference event from a tool call.
/// Returns `None` when `has_error == true` or when the shell clause is unsafe/unexecuted.
pub fn detect_issue_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
) -> Option<IssueToolEvent> {
    if has_error {
        return None;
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
            return None;
        }
        let segments = final_clause_safe_and_segments(cmd)?;
        let mut last_event: Option<IssueToolEvent> = None;
        for seg in segments {
            if let Some(ev) = detect_gh_issue_segment(&seg, response) {
                last_event = Some(ev);
            }
        }
        return last_event;
    }

    // Unwrap Antigravity deferred MCP wrapper (`mcp_t3-code_tool_call` / `tool_call`).
    if norm == "tool_call" {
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
        return detect_issue_tool_call(inner_name, Some(&parsed_inner_args), response, false);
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
                            return None;
                        }
                    } else {
                        number = Some(parsed_num);
                    }
                    if let Some(ref explicit_repo) = repo {
                        if !explicit_repo.eq_ignore_ascii_case(&parsed_repo) {
                            return None;
                        }
                    } else {
                        repo = Some(parsed_repo);
                    }
                }
            }

            if number.is_none() && repo.is_none() && url.is_none() && title.is_none() {
                return None;
            }
            Some(IssueToolEvent::IssueFiledOrLinked {
                number,
                repo,
                url,
                title,
            })
        }
        "pull_request_create" => {
            let body = args_val.get("body").and_then(|v| v.as_str())?;
            let refs = extract_closes_refs(body);
            if refs.is_empty() {
                None
            } else {
                Some(IssueToolEvent::PrBodyReferences { refs })
            }
        }
        _ => None,
    }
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
}
