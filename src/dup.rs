//! GitHub duplicate issue & duplicate active-work detection core.
//!
//! Provides a bounded, zero-subprocess local cache (`_github_work_cache.json`),
//! passive `PostToolUse` extraction from `gh` JSON outputs, pure-Rust Korean +
//! English token/2-gram similarity and PR file/issue-ref collision matching,
//! hook directive & Stop gate helpers, and a CLI-only `gh api` sync helper.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::github::{
    extract_closes_refs, extract_json_value_from_text, parse_issue_url, parse_pr_url,
    IssueTracking,
};
use crate::state::{
    acquire_lock, atomic_write_json, now_secs, resolve_state_dir, truncate_chars, try_acquire_lock,
};
use crate::swarm::errexit_safe_and_segments;

pub const GITHUB_WORK_CACHE_FILE: &str = "_github_work_cache.json";
pub const WORK_CACHE_SCHEMA_VERSION: u32 = 1;

pub const MAX_WORK_CACHE_BYTES: u64 = 512 * 1024;
pub const MAX_CACHED_REPOS: usize = 32;
pub const MAX_ISSUES_PER_REPO: usize = 200;
pub const MAX_PRS_PER_REPO: usize = 100;
pub const MAX_FILES_PER_PR: usize = 64;

const MAX_REPO_CHARS: usize = 160;
const MAX_TITLE_CHARS: usize = 200;
const MAX_LABEL_CHARS: usize = 48;
const MAX_LABELS_PER_ITEM: usize = 32;
const MAX_ASSIGNEES_PER_ITEM: usize = 16;
const MAX_ASSIGNEE_CHARS: usize = 48;
const MAX_HEAD_REF_CHARS: usize = 128;
const MAX_FILE_PATH_CHARS: usize = 240;
const MAX_UPDATED_AT_CHARS: usize = 32;
const MAX_DIRECTIVE_CHARS: usize = 360;
const MAX_PRS_FOR_FILE_FETCH: usize = 25;

/// Cached metadata for a single GitHub issue.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CachedGithubIssue {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub milestone_number: Option<u64>,
    pub updated_at: String,
}

/// Cached metadata for a single GitHub pull request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CachedGithubPr {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub draft: bool,
    pub head_ref: String,
    pub closes_issues: Vec<u64>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub files: Vec<String>,
    pub updated_at: String,
}

/// Per-repository cached issues & PRs snapshot in `_github_work_cache.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RepoWorkSnapshot {
    pub repo: String,
    pub issues: Vec<CachedGithubIssue>,
    pub prs: Vec<CachedGithubPr>,
    pub updated_at: f64,
}

impl RepoWorkSnapshot {
    pub fn is_stale(&self, now: f64, ttl_secs: u64) -> bool {
        self.updated_at <= 0.0 || (now - self.updated_at) > ttl_secs as f64
    }

    pub fn open_issues_iter(&self) -> impl Iterator<Item = &CachedGithubIssue> {
        self.issues
            .iter()
            .filter(|i| i.number >= 1 && (i.state.is_empty() || i.state.eq_ignore_ascii_case("open")))
    }

    pub fn open_prs_iter(&self) -> impl Iterator<Item = &CachedGithubPr> {
        self.prs
            .iter()
            .filter(|p| p.number >= 1 && (p.state.is_empty() || p.state.eq_ignore_ascii_case("open")))
    }
}

/// Persistent multi-repo GitHub work cache (`_github_work_cache.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GithubWorkCache {
    pub schema_version: u32,
    pub updated_at: f64,
    pub repos: Vec<RepoWorkSnapshot>,
}

impl Default for GithubWorkCache {
    fn default() -> Self {
        Self {
            schema_version: WORK_CACHE_SCHEMA_VERSION,
            updated_at: 0.0,
            repos: Vec::new(),
        }
    }
}

impl GithubWorkCache {
    pub fn find_repo(&self, repo: &str) -> Option<&RepoWorkSnapshot> {
        let norm = normalize_repo(repo)?;
        self.repos
            .iter()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm))
    }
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

fn normalize_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((repo, _)) = parse_issue_url(trimmed) {
        return Some(repo);
    }
    if let Some((repo, _)) = parse_pr_url(trimmed) {
        return Some(repo);
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))?;
        let path = rest
            .split_once('/')?
            .1
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        let path = path.strip_prefix("repos/").unwrap_or(path);
        let mut it = path.split('/');
        let owner = it.next()?.trim();
        let repo = it.next()?.trim().trim_end_matches(".git");
        if it.next().is_some() || !is_valid_github_ident(owner) || !is_valid_github_ident(repo) {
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
    if it.next().is_some() || !is_valid_github_ident(owner) || !is_valid_github_ident(repo) {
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

fn sanitize_string_list(items: Vec<String>, max_items: usize, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        if out.len() >= max_items {
            break;
        }
        let clean = truncate_chars(&collapse_single_line(&raw), max_chars);
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            out.push(clean);
        }
    }
    out
}

fn sanitize_file_list(files: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in files {
        if out.len() >= MAX_FILES_PER_PR {
            break;
        }
        let norm = normalize_repo_relative_path(&raw, &[]);
        let clean = truncate_chars(&norm, MAX_FILE_PATH_CHARS);
        if !clean.is_empty() && seen.insert(clean.clone()) {
            out.push(clean);
        }
    }
    out
}

fn sanitize_issue(mut issue: CachedGithubIssue) -> Option<CachedGithubIssue> {
    if issue.number == 0 {
        return None;
    }
    issue.title = truncate_chars(&collapse_single_line(&issue.title), MAX_TITLE_CHARS);
    if issue.title.is_empty() {
        return None;
    }
    let st = issue.state.trim().to_ascii_lowercase();
    issue.state = if st.is_empty() {
        "open".to_string()
    } else {
        truncate_chars(&st, 16)
    };
    issue.labels = sanitize_string_list(issue.labels, MAX_LABELS_PER_ITEM, MAX_LABEL_CHARS);
    issue.assignees =
        sanitize_string_list(issue.assignees, MAX_ASSIGNEES_PER_ITEM, MAX_ASSIGNEE_CHARS);
    issue.milestone_number = issue.milestone_number.filter(|&n| n >= 1);
    issue.updated_at = truncate_chars(issue.updated_at.trim(), MAX_UPDATED_AT_CHARS);
    Some(issue)
}

fn sanitize_pr(mut pr: CachedGithubPr) -> Option<CachedGithubPr> {
    if pr.number == 0 {
        return None;
    }
    pr.title = truncate_chars(&collapse_single_line(&pr.title), MAX_TITLE_CHARS);
    if pr.title.is_empty() {
        return None;
    }
    let st = pr.state.trim().to_ascii_lowercase();
    pr.state = if st.is_empty() {
        "open".to_string()
    } else {
        truncate_chars(&st, 16)
    };
    pr.head_ref = truncate_chars(pr.head_ref.trim(), MAX_HEAD_REF_CHARS);
    pr.closes_issues.retain(|&n| n >= 1);
    pr.closes_issues.sort_unstable();
    pr.closes_issues.dedup();
    pr.assignees = sanitize_string_list(pr.assignees, MAX_ASSIGNEES_PER_ITEM, MAX_ASSIGNEE_CHARS);
    pr.labels = sanitize_string_list(pr.labels, MAX_LABELS_PER_ITEM, MAX_LABEL_CHARS);
    pr.files = sanitize_file_list(pr.files);
    pr.updated_at = truncate_chars(pr.updated_at.trim(), MAX_UPDATED_AT_CHARS);
    Some(pr)
}

fn normalize_issues_vec(issues: Vec<CachedGithubIssue>) -> Vec<CachedGithubIssue> {
    let mut by_num: HashMap<u64, CachedGithubIssue> = HashMap::new();
    for item in issues.into_iter().filter_map(sanitize_issue) {
        by_num.insert(item.number, item);
    }
    let mut deduped: Vec<CachedGithubIssue> = by_num.into_values().collect();
    if deduped.len() > MAX_ISSUES_PER_REPO {
        deduped.sort_by(|a, b| {
            let a_open = a.state.is_empty() || a.state.eq_ignore_ascii_case("open");
            let b_open = b.state.is_empty() || b.state.eq_ignore_ascii_case("open");
            b_open.cmp(&a_open).then_with(|| b.number.cmp(&a.number))
        });
        deduped.truncate(MAX_ISSUES_PER_REPO);
    }
    deduped.sort_by_key(|i| i.number);
    deduped
}

fn normalize_prs_vec(prs: Vec<CachedGithubPr>) -> Vec<CachedGithubPr> {
    let mut by_num: HashMap<u64, CachedGithubPr> = HashMap::new();
    for item in prs.into_iter().filter_map(sanitize_pr) {
        by_num.insert(item.number, item);
    }
    let mut deduped: Vec<CachedGithubPr> = by_num.into_values().collect();
    if deduped.len() > MAX_PRS_PER_REPO {
        deduped.sort_by(|a, b| {
            let a_open = a.state.is_empty() || a.state.eq_ignore_ascii_case("open");
            let b_open = b.state.is_empty() || b.state.eq_ignore_ascii_case("open");
            b_open.cmp(&a_open).then_with(|| b.number.cmp(&a.number))
        });
        deduped.truncate(MAX_PRS_PER_REPO);
    }
    deduped.sort_by_key(|p| p.number);
    deduped
}

fn merge_pr_preserving_missing_details(mut incoming: CachedGithubPr, existing: &CachedGithubPr) -> CachedGithubPr {
    if incoming.files.is_empty() && !existing.files.is_empty() {
        incoming.files = existing.files.clone();
    }
    if incoming.head_ref.is_empty() && !existing.head_ref.is_empty() {
        incoming.head_ref = existing.head_ref.clone();
    }
    if incoming.closes_issues.is_empty() && !existing.closes_issues.is_empty() {
        incoming.closes_issues = existing.closes_issues.clone();
    }
    incoming
}

fn evict_excess_repos(cache: &mut GithubWorkCache) {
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

/// Zero-subprocess bounded store for `_github_work_cache.json`.
#[derive(Debug, Clone)]
pub struct GithubWorkCacheStore {
    path: PathBuf,
}

impl GithubWorkCacheStore {
    pub fn new(state_dir: Option<&Path>) -> Self {
        let dir = resolve_state_dir(state_dir);
        Self {
            path: dir.join(GITHUB_WORK_CACHE_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_unlocked(&self) -> Option<GithubWorkCache> {
        let mut file = File::open(&self.path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_WORK_CACHE_BYTES {
            return None;
        }
        let mut raw = String::new();
        file.read_to_string(&mut raw).ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        let mut cache: GithubWorkCache = serde_json::from_str(&raw).ok()?;
        if cache.schema_version != 0 && cache.schema_version != WORK_CACHE_SCHEMA_VERSION {
            return None;
        }
        if cache.schema_version == 0 {
            cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        }
        Some(cache)
    }

    /// Fast, bounded, fail-open read of `_github_work_cache.json`. Never spawns subprocesses.
    pub fn load(&self) -> Option<GithubWorkCache> {
        self.load_unlocked()
    }

    /// Locked read-modify-write replacing cached issues and PRs for `repo`.
    pub fn upsert_repo(
        &self,
        repo: &str,
        issues: Vec<CachedGithubIssue>,
        prs: Vec<CachedGithubPr>,
    ) -> io::Result<GithubWorkCache> {
        let norm_repo = normalize_repo(repo).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid repository identifier")
        })?;
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "work cache lock busy")
        })?;
        let mut cache = self.load_unlocked().unwrap_or_default();
        let now = now_secs();
        let norm_issues = normalize_issues_vec(issues);
        let norm_prs = normalize_prs_vec(prs);

        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            entry.issues = norm_issues;
            entry.prs = norm_prs;
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoWorkSnapshot {
                repo: norm_repo,
                issues: norm_issues,
                prs: norm_prs,
                updated_at: now,
            });
            evict_excess_repos(&mut cache);
        }
        cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache)?;
        Ok(cache)
    }

    /// Non-blocking locked read-modify-write replacing cached issues for `repo` (preserving PRs).
    pub fn upsert_issues_nonblocking(&self, repo: &str, issues: Vec<CachedGithubIssue>) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let norm_issues = normalize_issues_vec(issues);
        if norm_issues.is_empty() {
            return false;
        }
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        let now = now_secs();
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            entry.issues = norm_issues;
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoWorkSnapshot {
                repo: norm_repo,
                issues: norm_issues,
                prs: Vec::new(),
                updated_at: now,
            });
            evict_excess_repos(&mut cache);
        }
        cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache).is_ok()
    }

    /// Non-blocking locked read-modify-write replacing cached PRs for `repo` (preserving issues
    /// and previously known PR file/head details when absent from incoming entries).
    pub fn upsert_prs_nonblocking(&self, repo: &str, prs: Vec<CachedGithubPr>) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let norm_prs = normalize_prs_vec(prs);
        if norm_prs.is_empty() {
            return false;
        }
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        let now = now_secs();
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            let existing_by_num: HashMap<u64, CachedGithubPr> = entry
                .prs
                .iter()
                .map(|p| (p.number, p.clone()))
                .collect();
            let merged: Vec<CachedGithubPr> = norm_prs
                .into_iter()
                .map(|p| match existing_by_num.get(&p.number) {
                    Some(prev) => merge_pr_preserving_missing_details(p, prev),
                    None => p,
                })
                .collect();
            entry.repo = norm_repo;
            entry.prs = normalize_prs_vec(merged);
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoWorkSnapshot {
                repo: norm_repo,
                issues: Vec::new(),
                prs: norm_prs,
                updated_at: now,
            });
            evict_excess_repos(&mut cache);
        }
        cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache).is_ok()
    }

    /// Non-blocking locked upsert of a single issue entry for synchronous `PostToolUse` hooks.
    pub fn upsert_single_issue_nonblocking(&self, repo: &str, issue: CachedGithubIssue) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let Some(clean) = sanitize_issue(issue) else {
            return false;
        };
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        let now = now_secs();
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            if let Some(existing) = entry.issues.iter_mut().find(|i| i.number == clean.number) {
                *existing = clean;
            } else {
                entry.issues.push(clean);
            }
            entry.issues = normalize_issues_vec(std::mem::take(&mut entry.issues));
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoWorkSnapshot {
                repo: norm_repo,
                issues: vec![clean],
                prs: Vec::new(),
                updated_at: now,
            });
            evict_excess_repos(&mut cache);
        }
        cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache).is_ok()
    }

    /// Non-blocking locked upsert of a single PR entry for synchronous `PostToolUse` hooks.
    pub fn upsert_single_pr_nonblocking(&self, repo: &str, pr: CachedGithubPr) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let Some(clean) = sanitize_pr(pr) else {
            return false;
        };
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let mut cache = self.load_unlocked().unwrap_or_default();
        let now = now_secs();
        if let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        {
            entry.repo = norm_repo;
            if let Some(existing) = entry.prs.iter_mut().find(|p| p.number == clean.number) {
                *existing = merge_pr_preserving_missing_details(clean, existing);
            } else {
                entry.prs.push(clean);
            }
            entry.prs = normalize_prs_vec(std::mem::take(&mut entry.prs));
            entry.updated_at = now;
        } else {
            cache.repos.push(RepoWorkSnapshot {
                repo: norm_repo,
                issues: Vec::new(),
                prs: vec![clean],
                updated_at: now,
            });
            evict_excess_repos(&mut cache);
        }
        cache.schema_version = WORK_CACHE_SCHEMA_VERSION;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache).is_ok()
    }

    fn upsert_pr_files_nonblocking(&self, repo: &str, pr_number: u64, files: Vec<String>) -> bool {
        let Some(norm_repo) = normalize_repo(repo) else {
            return false;
        };
        let clean_files = sanitize_file_list(files);
        if pr_number == 0 || clean_files.is_empty() {
            return false;
        }
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return false;
        };
        let Some(mut cache) = self.load_unlocked() else {
            return false;
        };
        let Some(entry) = cache
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&norm_repo))
        else {
            return false;
        };
        let Some(existing_pr) = entry.prs.iter_mut().find(|p| p.number == pr_number) else {
            return false;
        };
        existing_pr.files = clean_files;
        let now = now_secs();
        entry.updated_at = now;
        cache.updated_at = now;
        atomic_write_json(&self.path, &cache).is_ok()
    }

    pub fn clear(&self) -> io::Result<bool> {
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "work cache lock busy")
        })?;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Section 2: Passive PostToolUse Work Cache Updater (zero subprocesses)
// ---------------------------------------------------------------------------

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
        if !in_single && !in_double && ch.is_whitespace() {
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
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !k.as_bytes()[0].is_ascii_digit()
}

fn cmd_basename(tok: &str) -> &str {
    tok.rsplit(['/', '\\']).next().unwrap_or(tok)
}

fn is_redirect_operator(tok: &str) -> bool {
    matches!(tok, ">" | ">>" | "<" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>")
}

fn is_self_contained_redirect(tok: &str) -> bool {
    if matches!(tok, "2>&1" | "1>&2" | ">&2" | ">&1") {
        return true;
    }
    for prefix in ["2>>", "2>", "1>>", "1>", "&>>", "&>", ">>", ">", "<"] {
        if let Some(rest) = tok.strip_prefix(prefix) {
            if !rest.is_empty() {
                return true;
            }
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

fn is_owner_repo_placeholder(owner: &str, repo: &str) -> bool {
    let o = owner.to_ascii_lowercase();
    let r = repo.to_ascii_lowercase();
    matches!(o.as_str(), "{owner}" | ":owner") && matches!(r.as_str(), "{repo}" | ":repo")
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

fn extract_repo_flag_from_args(args: &[ShellToken]) -> Option<String> {
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "-R" || t == "--repo" {
            if let Some(val) = args.get(i + 1) {
                return normalize_repo(&val.text);
            }
            i += 2;
            continue;
        }
        if let Some(val) = t.strip_prefix("--repo=") {
            return normalize_repo(val);
        }
        if let Some(val) = t.strip_prefix("-R").filter(|v| !v.is_empty()) {
            return normalize_repo(val);
        }
        i += 1;
    }
    None
}

fn args_has_help_or_dry_run(args: &[ShellToken]) -> bool {
    args.iter()
        .any(|t| matches!(t.text.as_str(), "--help" | "-h" | "--dry-run"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GhWorkTarget {
    IssuesList { repo: Option<String>, split_prs: bool },
    PrsList { repo: Option<String> },
    SingleIssue { repo: Option<String> },
    SinglePr { repo: Option<String> },
    PrFilesList { repo: String, pr_number: u64 },
}

fn detect_gh_api_work_target(
    args: &[ShellToken],
    global_repo: Option<String>,
    default_repo: Option<&str>,
) -> Option<GhWorkTarget> {
    let mut explicit_method: Option<String> = None;
    let mut saw_field = false;
    let mut endpoint: Option<String> = None;
    let mut i = 0usize;

    while i < args.len() {
        let t = args[i].text.as_str();
        if matches!(t, "--help" | "-h" | "--dry-run") {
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

    let ep = endpoint?;
    let clean = ep
        .trim()
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() < 4 || parts[0] != "repos" {
        return None;
    }
    let fallback_repo = global_repo.as_deref().or(default_repo);
    let repo = resolve_endpoint_owner_repo(parts[1], parts[2], fallback_repo)?;

    match (parts.len(), parts[3]) {
        (4, "issues") => {
            if method == "GET" {
                Some(GhWorkTarget::IssuesList {
                    repo: Some(repo),
                    split_prs: true,
                })
            } else {
                Some(GhWorkTarget::SingleIssue { repo: Some(repo) })
            }
        }
        (5, "issues") => {
            if parts[4].bytes().all(|b| b.is_ascii_digit())
                && parts[4].parse::<u64>().ok().filter(|&n| n >= 1).is_some()
            {
                Some(GhWorkTarget::SingleIssue { repo: Some(repo) })
            } else {
                None
            }
        }
        (4, "pulls") => {
            if method == "GET" {
                Some(GhWorkTarget::PrsList { repo: Some(repo) })
            } else {
                Some(GhWorkTarget::SinglePr { repo: Some(repo) })
            }
        }
        (5, "pulls") => {
            if parts[4].bytes().all(|b| b.is_ascii_digit())
                && parts[4].parse::<u64>().ok().filter(|&n| n >= 1).is_some()
            {
                Some(GhWorkTarget::SinglePr { repo: Some(repo) })
            } else {
                None
            }
        }
        (6, "pulls") if parts[5] == "files" && method == "GET" => {
            let pr_number = parts[4].parse::<u64>().ok().filter(|&n| n >= 1)?;
            Some(GhWorkTarget::PrFilesList { repo, pr_number })
        }
        _ => None,
    }
}

fn detect_gh_work_target(segment: &str, default_repo: Option<&str>) -> Option<GhWorkTarget> {
    let (raw_tokens, idx, global_repo) = strip_gh_prefix_tokens(segment)?;
    let group = raw_tokens.get(idx).map(|t| t.text.as_str())?;
    if group == "api" {
        return detect_gh_api_work_target(&raw_tokens[idx + 1..], global_repo, default_repo);
    }

    let subcmd = raw_tokens.get(idx + 1).map(|t| t.text.as_str())?;
    let args = &raw_tokens[idx + 2..];
    if args_has_help_or_dry_run(args) {
        return None;
    }

    let resolved_repo = extract_repo_flag_from_args(args)
        .or(global_repo)
        .or_else(|| default_repo.and_then(normalize_repo));

    match (group, subcmd) {
        ("issue", "list") => Some(GhWorkTarget::IssuesList {
            repo: resolved_repo,
            split_prs: false,
        }),
        ("pr", "list") => Some(GhWorkTarget::PrsList {
            repo: resolved_repo,
        }),
        ("issue", "view") | ("issue", "create") | ("issue", "edit") => {
            Some(GhWorkTarget::SingleIssue {
                repo: resolved_repo,
            })
        }
        ("pr", "view") | ("pr", "create") | ("pr", "edit") => Some(GhWorkTarget::SinglePr {
            repo: resolved_repo,
        }),
        _ => None,
    }
}

fn extract_positive_u64(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => n.as_u64().filter(|&x| x >= 1),
        Value::String(s) => s.trim().parse::<u64>().ok().filter(|&x| x >= 1),
        _ => None,
    }
}

fn extract_labels_from_obj(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = obj.get("labels").and_then(|v| v.as_array()) {
        for item in arr {
            match item {
                Value::String(s) => out.push(s.clone()),
                Value::Object(m) => {
                    if let Some(name) = m.get("name").and_then(|v| v.as_str()) {
                        out.push(name.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn extract_assignees_from_obj(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = obj.get("assignees").and_then(|v| v.as_array()) {
        for item in arr {
            match item {
                Value::String(s) => out.push(s.clone()),
                Value::Object(m) => {
                    if let Some(login) = m
                        .get("login")
                        .or_else(|| m.get("name"))
                        .and_then(|v| v.as_str())
                    {
                        out.push(login.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    if out.is_empty() {
        if let Some(login) = obj
            .get("assignee")
            .and_then(|v| v.as_object())
            .and_then(|m| m.get("login"))
            .and_then(|v| v.as_str())
        {
            out.push(login.to_string());
        }
    }
    out
}

fn extract_milestone_num_from_obj(obj: &serde_json::Map<String, Value>) -> Option<u64> {
    if let Some(ms) = obj.get("milestone") {
        match ms {
            Value::Number(_) | Value::String(_) => {
                if let Some(n) = extract_positive_u64(ms) {
                    return Some(n);
                }
            }
            Value::Object(m) => {
                if let Some(n) = m.get("number").and_then(extract_positive_u64) {
                    return Some(n);
                }
            }
            _ => {}
        }
    }
    ["milestone_number", "milestoneNumber"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(extract_positive_u64))
}

fn extract_updated_at_from_obj(obj: &serde_json::Map<String, Value>) -> String {
    ["updated_at", "updatedAt"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
        .map(|s| truncate_chars(s.trim(), MAX_UPDATED_AT_CHARS))
        .unwrap_or_default()
}

fn extract_repo_from_item_obj(obj: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["html_url", "url", "repository_url"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            if let Some(repo) = normalize_repo(s) {
                return Some(repo);
            }
        }
    }
    None
}

fn parse_cached_issue_from_json(val: &Value) -> Option<CachedGithubIssue> {
    let obj = val.as_object()?;
    let number = obj.get("number").and_then(extract_positive_u64)?;
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let state = obj
        .get("state")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "open".to_string());

    sanitize_issue(CachedGithubIssue {
        number,
        title: title.to_string(),
        state,
        labels: extract_labels_from_obj(obj),
        assignees: extract_assignees_from_obj(obj),
        milestone_number: extract_milestone_num_from_obj(obj),
        updated_at: extract_updated_at_from_obj(obj),
    })
}

fn parse_cached_pr_from_json(val: &Value) -> Option<CachedGithubPr> {
    let obj = val.as_object()?;
    let number = obj.get("number").and_then(extract_positive_u64)?;
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let state = obj
        .get("state")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "open".to_string());
    let draft = obj
        .get("draft")
        .or_else(|| obj.get("isDraft"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let head_ref = obj
        .get("headRefName")
        .or_else(|| obj.get("head_ref"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            obj.get("head")
                .and_then(|v| v.as_object())
                .and_then(|h| h.get("ref"))
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let mut closes_issues = obj
        .get("body")
        .and_then(|v| v.as_str())
        .map(extract_closes_refs)
        .unwrap_or_default();
    if let Some(arr) = obj.get("closingIssuesReferences").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(n) = item.get("number").and_then(extract_positive_u64) {
                closes_issues.push(n);
            }
        }
    }

    let mut files = Vec::new();
    if let Some(arr) = obj.get("files").and_then(|v| v.as_array()) {
        for item in arr {
            match item {
                Value::String(s) => files.push(s.clone()),
                Value::Object(m) => {
                    if let Some(p) = m
                        .get("path")
                        .or_else(|| m.get("filename"))
                        .and_then(|v| v.as_str())
                    {
                        files.push(p.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    sanitize_pr(CachedGithubPr {
        number,
        title: title.to_string(),
        state,
        draft,
        head_ref,
        closes_issues,
        assignees: extract_assignees_from_obj(obj),
        labels: extract_labels_from_obj(obj),
        files,
        updated_at: extract_updated_at_from_obj(obj),
    })
}

fn looks_like_github_item_object(map: &serde_json::Map<String, Value>) -> bool {
    map.get("number").and_then(extract_positive_u64).is_some()
        && map
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
}

fn extract_work_json_payload(val: &Value) -> Option<Value> {
    match val {
        Value::Array(_) => Some(val.clone()),
        Value::String(raw) => extract_json_value_from_text(raw),
        Value::Object(map) => {
            if looks_like_github_item_object(map) {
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
                    if let Some(found) = extract_work_json_payload(inner) {
                        return Some(found);
                    }
                }
            }
            if let Some(items) = map.get("content").and_then(|v| v.as_array()) {
                for item in items {
                    if let Some(text_val) = item.get("text") {
                        if let Some(found) = extract_work_json_payload(text_val) {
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

fn is_pr_like_object(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.contains_key("pull_request")
        || obj.contains_key("headRefName")
        || obj.contains_key("isDraft")
        || obj.get("head").map(|v| v.is_object()).unwrap_or(false)
        || obj
            .get("url")
            .or_else(|| obj.get("html_url"))
            .and_then(|v| v.as_str())
            .and_then(parse_pr_url)
            .is_some()
}

/// Passively update `_github_work_cache.json` when a completed `gh` shell tool call
/// returns GitHub issues/PRs JSON. Resolves `{owner}/{repo}` / `:owner/:repo` and `-R`/`--repo`
/// against `default_repo`. Zero subprocesses; skips empty arrays `[]` to preserve populated cache.
pub fn maybe_update_work_cache_from_tool_call_with_repo(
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
    let Some(segments) = errexit_safe_and_segments(cmd) else {
        return false;
    };
    let Some(target) = segments
        .iter()
        .rev()
        .find_map(|seg| detect_gh_work_target(seg, default_repo))
    else {
        return false;
    };
    let Some(payload) = response.and_then(extract_work_json_payload) else {
        return false;
    };

    let store = GithubWorkCacheStore::new(state_dir);
    match target {
        GhWorkTarget::IssuesList { repo, split_prs } => {
            let Value::Array(items) = payload else {
                return false;
            };
            if items.is_empty() {
                return false;
            }
            let inferred_repo = repo.or_else(|| {
                items
                    .iter()
                    .find_map(|v| v.as_object().and_then(extract_repo_from_item_obj))
            });
            let Some(repo) = inferred_repo else {
                return false;
            };

            let mut issues = Vec::new();
            let mut prs = Vec::new();
            for item in &items {
                if split_prs && item.as_object().map(|m| m.contains_key("pull_request")).unwrap_or(false) {
                    if let Some(pr) = parse_cached_pr_from_json(item) {
                        prs.push(pr);
                    }
                } else if let Some(issue) = parse_cached_issue_from_json(item) {
                    issues.push(issue);
                }
            }
            let mut updated = false;
            if !issues.is_empty() {
                updated |= store.upsert_issues_nonblocking(&repo, issues);
            }
            if !prs.is_empty() {
                updated |= store.upsert_prs_nonblocking(&repo, prs);
            }
            updated
        }
        GhWorkTarget::PrsList { repo } => {
            let Value::Array(items) = payload else {
                return false;
            };
            if items.is_empty() {
                return false;
            }
            let inferred_repo = repo.or_else(|| {
                items
                    .iter()
                    .find_map(|v| v.as_object().and_then(extract_repo_from_item_obj))
            });
            let Some(repo) = inferred_repo else {
                return false;
            };
            let prs: Vec<CachedGithubPr> = items
                .iter()
                .filter_map(parse_cached_pr_from_json)
                .collect();
            if prs.is_empty() {
                return false;
            }
            store.upsert_prs_nonblocking(&repo, prs)
        }
        GhWorkTarget::SingleIssue { repo } => {
            let Value::Object(ref map) = payload else {
                return false;
            };
            let Some(repo) = repo.or_else(|| extract_repo_from_item_obj(map)) else {
                return false;
            };
            if is_pr_like_object(&payload) {
                let Some(pr) = parse_cached_pr_from_json(&payload) else {
                    return false;
                };
                return store.upsert_single_pr_nonblocking(&repo, pr);
            }
            let Some(issue) = parse_cached_issue_from_json(&payload) else {
                return false;
            };
            store.upsert_single_issue_nonblocking(&repo, issue)
        }
        GhWorkTarget::SinglePr { repo } => {
            let Value::Object(ref map) = payload else {
                return false;
            };
            let Some(repo) = repo.or_else(|| extract_repo_from_item_obj(map)) else {
                return false;
            };
            let Some(pr) = parse_cached_pr_from_json(&payload) else {
                return false;
            };
            store.upsert_single_pr_nonblocking(&repo, pr)
        }
        GhWorkTarget::PrFilesList { repo, pr_number } => {
            let Value::Array(items) = payload else {
                return false;
            };
            if items.is_empty() {
                return false;
            }
            let files: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    item.as_object()
                        .and_then(|m| m.get("filename").or_else(|| m.get("path")))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .collect();
            if files.is_empty() {
                return false;
            }
            store.upsert_pr_files_nonblocking(&repo, pr_number, files)
        }
    }
}

/// Passively update `_github_work_cache.json` without a `default_repo` fallback.
pub fn maybe_update_work_cache_from_tool_call(
    tool_name: &str,
    args: Option<&Value>,
    response: Option<&Value>,
    has_error: bool,
    state_dir: Option<&Path>,
) -> bool {
    maybe_update_work_cache_from_tool_call_with_repo(
        tool_name, args, response, has_error, state_dir, None,
    )
}

// ---------------------------------------------------------------------------
// Section 3: Pure-Rust Korean + English Similarity & Active-Work Matcher
// ---------------------------------------------------------------------------

fn strip_markdown_inactive_regions(text: &str) -> String {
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

/// Extract `#<n>` positive integer references outside markdown fenced code blocks,
/// inline code spans, and HTML comments. Ignores URL fragments (`foo#123`, `/#123`),
/// identifier suffixes (`a_#123`), CSS hex colors (`color:#123456`), and `#0`.
pub fn extract_hash_issue_refs(text: &str) -> Vec<u64> {
    let cleaned = strip_markdown_inactive_regions(text);
    let chars: Vec<(usize, char)> = cleaned.char_indices().collect();
    let mut refs = Vec::new();
    let mut idx = 0usize;

    while idx < chars.len() {
        let (_, ch) = chars[idx];
        if ch == '#' {
            let prev_blocked = if idx > 0 {
                let prev = chars[idx - 1].1;
                prev.is_ascii_alphanumeric() || matches!(prev, '/' | '_' | ':')
            } else {
                false
            };
            if !prev_blocked && idx + 1 < chars.len() && chars[idx + 1].1.is_ascii_digit() {
                let start_byte = chars[idx + 1].0;
                let mut end_idx = idx + 1;
                while end_idx < chars.len() && chars[end_idx].1.is_ascii_digit() {
                    end_idx += 1;
                }
                let next_blocked = end_idx < chars.len()
                    && (chars[end_idx].1.is_ascii_alphanumeric() || chars[end_idx].1 == '_');
                if !next_blocked {
                    let end_byte = if end_idx < chars.len() {
                        chars[end_idx].0
                    } else {
                        cleaned.len()
                    };
                    if let Ok(num) = cleaned[start_byte..end_byte].parse::<u64>() {
                        if num >= 1 {
                            refs.push(num);
                        }
                    }
                }
                idx = end_idx;
                continue;
            }
        }
        idx += 1;
    }

    refs.sort_unstable();
    refs.dedup();
    refs
}

fn is_hangul_syllable(ch: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&ch)
}

fn strip_conventional_prefixes(raw: &str) -> &str {
    const BRACKET_TAGS: &[&str] = &[
        "bug", "feat", "feature", "fix", "chore", "docs", "refactor", "test", "ci", "ops",
        "perf", "wip", "draft", "rfc", "p0", "p1", "p2", "p3", "epic", "hotfix", "security",
    ];
    const COMMIT_TYPES: &[&str] = &[
        "feat", "fix", "chore", "docs", "refactor", "test", "ci", "ops", "perf", "style",
        "build", "revert", "bug", "wip", "hotfix",
    ];

    let mut s = raw.trim();
    loop {
        let mut changed = false;

        // Strip leading `[tag]` like `[bug]`, `[feat]`, `[P0]`..`[P2]`.
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(close) = rest.find(']') {
                let tag = rest[..close].trim().to_ascii_lowercase();
                if BRACKET_TAGS.contains(&tag.as_str()) {
                    s = rest[close + 1..].trim_start();
                    changed = true;
                }
            }
        }

        // Strip leading `type:` or `type(scope):` or `type(scope)!:`.
        if let Some(colon) = s.find(':') {
            let head = &s[..colon];
            let head_no_bang = head.strip_suffix('!').unwrap_or(head);
            let type_part = match head_no_bang.split_once('(') {
                Some((t, scope_rest)) if scope_rest.ends_with(')') => Some(t.trim()),
                Some(_) => None,
                None => Some(head_no_bang.trim()),
            };
            if let Some(tp) = type_part {
                let lower = tp.to_ascii_lowercase();
                if COMMIT_TYPES.contains(&lower.as_str()) {
                    s = s[colon + 1..].trim_start();
                    changed = true;
                }
            }
        }

        if !changed {
            break;
        }
    }
    s
}

fn is_en_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "but"
            | "for"
            | "nor"
            | "on"
            | "at"
            | "to"
            | "from"
            | "by"
            | "in"
            | "of"
            | "with"
            | "without"
            | "as"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "will"
            | "would"
            | "should"
            | "could"
            | "can"
            | "may"
            | "might"
            | "must"
            | "this"
            | "that"
            | "these"
            | "those"
            | "it"
            | "its"
            | "into"
            | "onto"
            | "over"
            | "under"
            | "about"
            | "after"
            | "before"
            | "when"
            | "where"
            | "why"
            | "how"
            | "all"
            | "any"
            | "each"
            | "no"
            | "not"
            | "only"
            | "very"
            | "just"
            | "also"
            | "more"
            | "some"
            | "such"
            | "than"
            | "too"
            | "up"
            | "out"
            | "if"
            | "then"
            | "else"
            | "so"
            | "via"
            | "per"
    )
}

fn is_ko_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "및" | "등"
            | "대한"
            | "위한"
            | "관련"
            | "기반"
            | "통한"
            | "있는"
            | "없는"
            | "하는"
            | "되는"
            | "경우"
            | "또는"
            | "그리고"
            | "하지만"
            | "위해"
            | "대해"
            | "통해"
    )
}

fn strip_ko_particle(token: &str) -> &str {
    const PARTICLES: &[&str] = &[
        "에서", "으로", "까지", "부터", "은", "는", "이", "가", "을", "를", "의", "에", "로", "도",
        "와", "과",
    ];
    for p in PARTICLES {
        if let Some(stem) = token.strip_suffix(p) {
            let hangul_count = stem.chars().filter(|&c| is_hangul_syllable(c)).count();
            if hangul_count >= 2 {
                return stem;
            }
        }
    }
    token
}

fn has_camel_case_boundary(s: &str) -> bool {
    let mut prev_lower = false;
    let mut prev_upper = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_uppercase() {
            if prev_lower {
                return true;
            }
            if prev_upper {
                if let Some(&next) = chars.peek() {
                    if next.is_ascii_lowercase() {
                        return true;
                    }
                }
            }
            prev_upper = true;
            prev_lower = false;
        } else if ch.is_ascii_lowercase() {
            prev_lower = true;
            prev_upper = false;
        } else {
            prev_lower = false;
            prev_upper = false;
        }
    }
    false
}

fn split_camel_case_parts(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    for i in 0..chars.len() {
        let ch = chars[i];
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let next = chars.get(i + 1).copied();
        let split_before = if let Some(p) = prev {
            (p.is_ascii_lowercase() && ch.is_ascii_uppercase())
                || (p.is_ascii_uppercase()
                    && ch.is_ascii_uppercase()
                    && next.map(|n| n.is_ascii_lowercase()).unwrap_or(false))
        } else {
            false
        };
        if split_before && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn is_strong_ascii_identifier(token: &str) -> bool {
    let has_alpha = token.chars().any(|c| c.is_ascii_alphabetic());
    if !has_alpha {
        return false;
    }
    // File paths containing `/` with non-empty segments on both sides.
    if token.contains('/') {
        let parts: Vec<&str> = token.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            return true;
        }
    }
    // Dotted filenames / identifiers like `hooks.rs`, `Cargo.toml`.
    if token.contains('.') {
        let parts: Vec<&str> = token.split('.').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|p| p.chars().any(|c| c.is_ascii_alphanumeric()))
        {
            return true;
        }
    }
    // `snake_case` identifiers.
    if token.contains('_') {
        let parts: Vec<&str> = token.split('_').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            return true;
        }
    }
    // `camelCase` / `PascalCase` identifiers.
    has_camel_case_boundary(token)
}

fn emit_hangul_bigrams(run: &[char], ko_bigrams: &mut HashSet<String>) {
    if run.len() < 2 {
        return;
    }
    for win in run.windows(2) {
        let mut bg = String::with_capacity(6);
        bg.push(win[0]);
        bg.push(win[1]);
        ko_bigrams.insert(bg);
    }
}

/// Normalize Korean + English text into `(word_tokens, strong_id_tokens, ko_bigrams)`.
///
/// - Strips conventional prefixes (`[bug]`, `[feat]`, `[P0]`..`[P2]`, `fix:`, `feat(scope):`, etc.)
///   and common EN/KO stopwords.
/// - Preserves strong identifiers (paths with `/`, dotted filenames like `hooks.rs`,
///   `snake_case` / `camelCase` whole identifiers) AND splits compound ASCII identifiers
///   into sub-tokens (`>= 2` chars).
/// - Strips common trailing Korean particles when the remaining Hangul stem has `>= 2` chars
///   and builds Hangul character 2-grams across adjacent Hangul tokens (so `중복이슈` and
///   `중복 이슈` share bigrams accurately).
pub fn normalize_dup_tokens(
    text: &str,
) -> (HashSet<String>, HashSet<String>, HashSet<String>) {
    let stripped = strip_conventional_prefixes(text);
    let mut word_tokens = HashSet::new();
    let mut strong_id_tokens = HashSet::new();
    let mut ko_bigrams = HashSet::new();
    let mut hangul_run: Vec<char> = Vec::new();

    for raw_ws in stripped.split_whitespace() {
        let trimmed = raw_ws.trim_matches(|c: char| {
            !c.is_alphanumeric() && !matches!(c, '/' | '.' | '_' | '-')
        });
        let trimmed = trimmed
            .trim_start_matches("./")
            .trim_matches(|c: char| matches!(c, '.' | '/' | '-' | '_'));

        if trimmed.is_empty() {
            emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
            hangul_run.clear();
            continue;
        }

        // Split mixed tokens that contain punctuation other than `/`, `.`, `_`, `-`
        // (e.g., `foo(bar)` or `이슈·작업` or `이슈/PR`).
        let mut pieces: Vec<&str> = Vec::new();
        let mut seg_start: Option<usize> = None;
        for (i, ch) in trimmed.char_indices() {
            let keep = ch.is_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-');
            if keep {
                if seg_start.is_none() {
                    seg_start = Some(i);
                }
            } else if let Some(start) = seg_start.take() {
                pieces.push(&trimmed[start..i]);
            }
        }
        if let Some(start) = seg_start {
            pieces.push(&trimmed[start..]);
        }

        if pieces.len() > 1 {
            // Multiple sub-pieces separated by punctuation -> don't glue Hangul across punctuation.
            emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
            hangul_run.clear();
        }

        for piece in pieces {
            let piece = piece.trim_matches(|c: char| matches!(c, '.' | '/' | '-' | '_'));
            if piece.is_empty() {
                continue;
            }
            let has_hangul = piece.chars().any(is_hangul_syllable);
            let has_ascii_alnum = piece.chars().any(|c| c.is_ascii_alphanumeric());

            if has_hangul && !has_ascii_alnum {
                let mut cur_hangul = String::new();
                for ch in piece.chars() {
                    if is_hangul_syllable(ch) {
                        cur_hangul.push(ch);
                    } else if !cur_hangul.is_empty() {
                        let stem = strip_ko_particle(&cur_hangul);
                        if !is_ko_stopword(stem) {
                            if stem.chars().count() >= 2 {
                                word_tokens.insert(stem.to_string());
                            }
                            hangul_run.extend(stem.chars());
                        }
                        cur_hangul.clear();
                    }
                }
                if !cur_hangul.is_empty() {
                    let stem = strip_ko_particle(&cur_hangul);
                    if !is_ko_stopword(stem) {
                        if stem.chars().count() >= 2 {
                            word_tokens.insert(stem.to_string());
                        }
                        hangul_run.extend(stem.chars());
                    }
                }
                continue;
            }

            if has_hangul && has_ascii_alnum {
                // Mixed token like `PR중복검사` or `hooks.rs수정` -> split into ASCII and Hangul spans.
                emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
                hangul_run.clear();
                let mut ascii_buf = String::new();
                let mut ko_buf = String::new();
                let flush_ascii = |buf: &mut String,
                                   words: &mut HashSet<String>,
                                   strong: &mut HashSet<String>| {
                    let clean = buf.trim_matches(|c: char| matches!(c, '.' | '/' | '-' | '_'));
                    if !clean.is_empty() {
                        ingest_ascii_token(clean, words, strong);
                    }
                    buf.clear();
                };
                let flush_ko = |buf: &mut String,
                                words: &mut HashSet<String>,
                                run: &mut Vec<char>| {
                    if !buf.is_empty() {
                        let stem = strip_ko_particle(buf);
                        if !is_ko_stopword(stem) {
                            if stem.chars().count() >= 2 {
                                words.insert(stem.to_string());
                            }
                            run.extend(stem.chars());
                        }
                        buf.clear();
                    }
                };
                for ch in piece.chars() {
                    if is_hangul_syllable(ch) {
                        flush_ascii(&mut ascii_buf, &mut word_tokens, &mut strong_id_tokens);
                        ko_buf.push(ch);
                    } else {
                        flush_ko(&mut ko_buf, &mut word_tokens, &mut hangul_run);
                        ascii_buf.push(ch);
                    }
                }
                flush_ascii(&mut ascii_buf, &mut word_tokens, &mut strong_id_tokens);
                flush_ko(&mut ko_buf, &mut word_tokens, &mut hangul_run);
                continue;
            }

            // Pure ASCII token: flush any pending Hangul run first.
            emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
            hangul_run.clear();
            ingest_ascii_token(piece, &mut word_tokens, &mut strong_id_tokens);
        }

        // If the original whitespace token ended with sentence punctuation (`,`, `;`, `:`, `)`, etc.),
        // break the Hangul run so separate clauses don't form spurious cross-clause bigrams.
        if let Some(last_ch) = raw_ws.chars().last() {
            if !last_ch.is_alphanumeric() && !matches!(last_ch, '_' | '-') {
                emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
                hangul_run.clear();
            }
        }
    }

    emit_hangul_bigrams(&hangul_run, &mut ko_bigrams);
    (word_tokens, strong_id_tokens, ko_bigrams)
}

fn ingest_ascii_token(
    piece: &str,
    word_tokens: &mut HashSet<String>,
    strong_id_tokens: &mut HashSet<String>,
) {
    let lower = piece.to_ascii_lowercase();
    if lower.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }

    if is_strong_ascii_identifier(piece) {
        strong_id_tokens.insert(lower.clone());
        word_tokens.insert(lower.clone());

        // If this is a path ending in a dotted filename (e.g., `src/hooks.rs`),
        // also keep the basename (`hooks.rs`) as a strong identifier.
        if piece.contains('/') {
            if let Some(base) = piece.rsplit('/').next() {
                if base != piece && is_strong_ascii_identifier(base) {
                    let base_lower = base.to_ascii_lowercase();
                    strong_id_tokens.insert(base_lower.clone());
                    word_tokens.insert(base_lower);
                }
            }
        }
    }

    // Split compound ASCII identifiers on `/`, `.`, `_`, `-` and camelCase boundaries.
    for seg in piece.split(['/', '.', '_', '-']) {
        if seg.is_empty() {
            continue;
        }
        for sub in split_camel_case_parts(seg) {
            if sub.len() >= 2
                && !sub.bytes().all(|b| b.is_ascii_digit())
                && !is_en_stopword(&sub)
            {
                word_tokens.insert(sub);
            }
        }
    }
}

fn normalized_exact_title(text: &str) -> String {
    let stripped = strip_conventional_prefixes(text);
    collapse_single_line(stripped)
        .to_lowercase()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

/// Compute normalized text similarity in `[0.0, 1.0]` along with top shared terms.
pub fn compute_text_similarity(a: &str, b: &str) -> (f64, Vec<String>) {
    let (words_a, strong_a, ko_a) = normalize_dup_tokens(a);
    let (words_b, strong_b, ko_b) = normalize_dup_tokens(b);

    let norm_a = normalized_exact_title(a);
    let norm_b = normalized_exact_title(b);
    if norm_a.chars().count() >= 4 && norm_a == norm_b {
        let mut terms: Vec<String> = words_a.intersection(&words_b).cloned().collect();
        if terms.is_empty() {
            terms = ko_a.intersection(&ko_b).cloned().collect();
        }
        terms.sort();
        terms.truncate(8);
        return (1.0, terms);
    }

    let shared_words: Vec<String> = words_a.intersection(&words_b).cloned().collect();
    let word_score = if shared_words.len() >= 2 {
        let weight = |tok: &String| -> f64 {
            if strong_a.contains(tok) || strong_b.contains(tok) {
                2.0
            } else {
                1.0
            }
        };
        let inter_w: f64 = shared_words.iter().map(weight).sum();
        let sum_a: f64 = words_a.iter().map(weight).sum();
        let sum_b: f64 = words_b.iter().map(weight).sum();
        let union_w = sum_a + sum_b - inter_w;
        let jaccard = if union_w > 0.0 {
            inter_w / union_w
        } else {
            0.0
        };
        let dice = if (sum_a + sum_b) > 0.0 {
            (2.0 * inter_w) / (sum_a + sum_b)
        } else {
            0.0
        };
        let min_w = sum_a.min(sum_b);
        let contain = if min_w > 0.0 { inter_w / min_w } else { 0.0 };
        0.40 * jaccard + 0.40 * dice + 0.20 * contain
    } else {
        0.0
    };

    let shared_ko: Vec<String> = ko_a.intersection(&ko_b).cloned().collect();
    let ko_score = if !ko_a.is_empty() && !ko_b.is_empty() && shared_ko.len() >= 3 {
        let dice = (2.0 * shared_ko.len() as f64) / (ko_a.len() + ko_b.len()) as f64;
        0.88 * dice
    } else {
        0.0
    };

    let max_score = word_score.max(ko_score).clamp(0.0, 1.0);
    if max_score <= 0.0 {
        return (0.0, Vec::new());
    }

    let mut top_terms = if word_score >= ko_score && !shared_words.is_empty() {
        let mut sorted = shared_words;
        sorted.sort_by(|x, y| {
            let x_strong = strong_a.contains(x) || strong_b.contains(x);
            let y_strong = strong_a.contains(y) || strong_b.contains(y);
            y_strong
                .cmp(&x_strong)
                .then_with(|| y.len().cmp(&x.len()))
                .then_with(|| x.cmp(y))
        });
        sorted
    } else {
        let mut sorted = shared_ko;
        sorted.sort();
        sorted
    };
    top_terms.truncate(8);
    (max_score, top_terms)
}

/// Normalize a file path to a repo-relative POSIX path by replacing `\` with `/`,
/// stripping any matching workspace root prefix (longest match first), and trimming `./`.
pub fn normalize_repo_relative_path(raw: &str, workspace_paths: &[String]) -> String {
    let mut norm = raw.trim().replace('\\', "/");
    while norm.contains("//") {
        norm = norm.replace("//", "/");
    }
    let norm = norm.trim_end_matches('/');
    if norm.is_empty() {
        return String::new();
    }

    let mut stripped = norm.to_string();
    let mut best_ws_len = 0usize;
    let mut best_rel: Option<String> = None;

    for ws in workspace_paths {
        let mut ws_norm = ws.trim().replace('\\', "/");
        while ws_norm.contains("//") {
            ws_norm = ws_norm.replace("//", "/");
        }
        let ws_norm = ws_norm.trim_end_matches('/');
        if ws_norm.is_empty() {
            continue;
        }
        if let Some(rest) = stripped.strip_prefix(ws_norm) {
            if let Some(rel) = rest.strip_prefix('/') {
                if ws_norm.len() > best_ws_len {
                    best_ws_len = ws_norm.len();
                    best_rel = Some(rel.to_string());
                }
            }
        }
    }
    if let Some(rel) = best_rel {
        stripped = rel;
    }

    let mut slice = stripped.as_str();
    while let Some(rest) = slice.strip_prefix("./") {
        slice = rest;
    }
    slice.to_string()
}

// ---------------------------------------------------------------------------
// Section 4: Duplicate Query & Repo-Wide Audit APIs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKind {
    DuplicateWorkPr,
    FileOverlapPr,
    DuplicateIssue,
    DuplicatePr,
    ActiveClaim,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DuplicateCandidate {
    pub kind: DuplicateKind,
    pub number: u64,
    pub is_pr: bool,
    pub title: String,
    pub score: f64,
    pub reason: String,
    pub shared_terms: Vec<String>,
    pub shared_files: Vec<String>,
    pub closes_issues: Vec<u64>,
    pub assignees: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DuplicateQuery<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub issue_refs: &'a [u64],
    pub files: &'a [String],
    pub exclude_issue_numbers: &'a [u64],
    pub exclude_pr_numbers: &'a [u64],
    pub acked_numbers: &'a [u64],
    pub workspace_paths: &'a [String],
    pub min_score: f64,
}

fn pr_all_issue_refs(pr: &CachedGithubPr) -> Vec<u64> {
    let mut refs: Vec<u64> = pr.closes_issues.iter().copied().filter(|&n| n >= 1).collect();
    refs.extend(extract_hash_issue_refs(&pr.title));
    refs.extend(extract_hash_issue_refs(&pr.head_ref));
    refs.sort_unstable();
    refs.dedup();
    refs
}

fn has_in_progress_label(labels: &[String]) -> bool {
    labels.iter().any(|l| {
        let lower = l.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "in-progress" | "in progress" | "wip" | "claimed" | "working"
        )
    })
}

/// Check a prospective issue/PR/work item against a cached repository snapshot.
pub fn check_duplicates_against_snapshot(
    snapshot: &RepoWorkSnapshot,
    query: &DuplicateQuery<'_>,
) -> Vec<DuplicateCandidate> {
    let min_score = query.min_score.clamp(0.0, 1.0);
    let query_text = if !query.title.trim().is_empty() {
        query.title
    } else {
        query.body
    };

    let mut query_refs: HashSet<u64> = query.issue_refs.iter().copied().filter(|&n| n >= 1).collect();
    query_refs.extend(extract_hash_issue_refs(query.title));
    query_refs.extend(extract_hash_issue_refs(query.body));
    query_refs.extend(extract_closes_refs(query.title));
    query_refs.extend(extract_closes_refs(query.body));

    let query_files: HashSet<String> = query
        .files
        .iter()
        .map(|f| normalize_repo_relative_path(f, query.workspace_paths))
        .filter(|f| !f.is_empty())
        .collect();

    let mut candidates = Vec::new();

    for pr in snapshot.open_prs_iter() {
        if query.exclude_pr_numbers.contains(&pr.number) || query.acked_numbers.contains(&pr.number)
        {
            continue;
        }

        let pr_refs = pr_all_issue_refs(pr);
        let matched_refs: Vec<u64> = pr_refs
            .iter()
            .copied()
            .filter(|n| query_refs.contains(n))
            .collect();

        if !matched_refs.is_empty() {
            let refs_label = matched_refs
                .iter()
                .map(|n| format!("#{}", n))
                .collect::<Vec<_>>()
                .join(", ");
            let mut closes = pr.closes_issues.clone();
            closes.extend(matched_refs);
            closes.sort_unstable();
            closes.dedup();
            candidates.push(DuplicateCandidate {
                kind: DuplicateKind::DuplicateWorkPr,
                number: pr.number,
                is_pr: true,
                title: pr.title.clone(),
                score: 1.0,
                reason: format!("open PR #{} already targets {}", pr.number, refs_label),
                shared_terms: Vec::new(),
                shared_files: Vec::new(),
                closes_issues: closes,
                assignees: pr.assignees.clone(),
            });
            continue;
        }

        if !query_files.is_empty() && !pr.files.is_empty() {
            let mut shared_files: Vec<String> = pr
                .files
                .iter()
                .map(|f| normalize_repo_relative_path(f, query.workspace_paths))
                .filter(|f| !f.is_empty() && query_files.contains(f))
                .collect();
            shared_files.sort();
            shared_files.dedup();

            let file_hit =
                shared_files.len() >= 2 || (shared_files.len() == 1 && query_files.len() == 1);
            if file_hit {
                let ratio = shared_files.len() as f64 / query_files.len().max(1) as f64;
                let score = (0.75 + 0.24 * ratio).clamp(0.75, 0.99);
                candidates.push(DuplicateCandidate {
                    kind: DuplicateKind::FileOverlapPr,
                    number: pr.number,
                    is_pr: true,
                    title: pr.title.clone(),
                    score,
                    reason: format!(
                        "open PR #{} overlaps {} file(s): {}",
                        pr.number,
                        shared_files.len(),
                        shared_files.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                    ),
                    shared_terms: Vec::new(),
                    shared_files,
                    closes_issues: pr.closes_issues.clone(),
                    assignees: pr.assignees.clone(),
                });
                continue;
            }
        }

        if !query_text.trim().is_empty() {
            let (score, shared_terms) = compute_text_similarity(query_text, &pr.title);
            if score >= min_score {
                candidates.push(DuplicateCandidate {
                    kind: DuplicateKind::DuplicatePr,
                    number: pr.number,
                    is_pr: true,
                    title: pr.title.clone(),
                    score,
                    reason: format!("similar open PR #{} ({:.0}%)", pr.number, score * 100.0),
                    shared_terms,
                    shared_files: Vec::new(),
                    closes_issues: pr.closes_issues.clone(),
                    assignees: pr.assignees.clone(),
                });
            }
        }
    }

    for issue in snapshot.open_issues_iter() {
        if query.exclude_issue_numbers.contains(&issue.number)
            || query.acked_numbers.contains(&issue.number)
        {
            continue;
        }

        if query_refs.contains(&issue.number)
            && (!issue.assignees.is_empty() || has_in_progress_label(&issue.labels))
        {
            let claim_detail = if !issue.assignees.is_empty() {
                format!("assigned to {}", issue.assignees.join(", "))
            } else {
                "marked in-progress".to_string()
            };
            candidates.push(DuplicateCandidate {
                kind: DuplicateKind::ActiveClaim,
                number: issue.number,
                is_pr: false,
                title: issue.title.clone(),
                score: 0.90,
                reason: format!("issue #{} is actively claimed ({})", issue.number, claim_detail),
                shared_terms: Vec::new(),
                shared_files: Vec::new(),
                closes_issues: Vec::new(),
                assignees: issue.assignees.clone(),
            });
            continue;
        }

        if !query_text.trim().is_empty() {
            let (score, shared_terms) = compute_text_similarity(query_text, &issue.title);
            if score >= min_score {
                candidates.push(DuplicateCandidate {
                    kind: DuplicateKind::DuplicateIssue,
                    number: issue.number,
                    is_pr: false,
                    title: issue.title.clone(),
                    score,
                    reason: format!("similar open issue #{} ({:.0}%)", issue.number, score * 100.0),
                    shared_terms,
                    shared_files: Vec::new(),
                    closes_issues: Vec::new(),
                    assignees: issue.assignees.clone(),
                });
            }
        }
    }

    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.number.cmp(&b.number))
            .then_with(|| b.is_pr.cmp(&a.is_pr))
    });
    candidates
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DuplicatePair {
    pub kind: DuplicateKind,
    pub left_number: u64,
    pub left_title: String,
    pub right_number: u64,
    pub right_title: String,
    pub score: f64,
    pub reason: String,
    pub shared_terms: Vec<String>,
    pub shared_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RepoDuplicateAudit {
    pub repo: String,
    pub open_issues: usize,
    pub open_prs: usize,
    pub duplicate_issue_pairs: Vec<DuplicatePair>,
    pub duplicate_pr_pairs: Vec<DuplicatePair>,
    pub multi_pr_issue_collisions: Vec<DuplicatePair>,
}

impl RepoDuplicateAudit {
    pub fn is_clean(&self) -> bool {
        self.duplicate_issue_pairs.is_empty()
            && self.duplicate_pr_pairs.is_empty()
            && self.multi_pr_issue_collisions.is_empty()
    }
}

/// Audit all open issues and open PRs in a repository snapshot for duplicate pairs
/// and multi-PR collisions targeting the same issue.
pub fn audit_repo_work_duplicates(
    snapshot: &RepoWorkSnapshot,
    threshold: f64,
) -> RepoDuplicateAudit {
    let thresh = threshold.clamp(0.0, 1.0);
    let mut open_issues: Vec<&CachedGithubIssue> = snapshot.open_issues_iter().collect();
    open_issues.sort_by_key(|i| i.number);
    let mut open_prs: Vec<&CachedGithubPr> = snapshot.open_prs_iter().collect();
    open_prs.sort_by_key(|p| p.number);

    let mut duplicate_issue_pairs = Vec::new();
    for i in 0..open_issues.len() {
        for j in (i + 1)..open_issues.len() {
            let a = open_issues[i];
            let b = open_issues[j];
            let (score, shared_terms) = compute_text_similarity(&a.title, &b.title);
            if score >= thresh {
                duplicate_issue_pairs.push(DuplicatePair {
                    kind: DuplicateKind::DuplicateIssue,
                    left_number: a.number,
                    left_title: a.title.clone(),
                    right_number: b.number,
                    right_title: b.title.clone(),
                    score,
                    reason: format!(
                        "issues #{} and #{} have {:.0}% title similarity",
                        a.number,
                        b.number,
                        score * 100.0
                    ),
                    shared_terms,
                    shared_files: Vec::new(),
                });
            }
        }
    }

    let mut duplicate_pr_pairs = Vec::new();
    let mut multi_pr_issue_collisions = Vec::new();

    for i in 0..open_prs.len() {
        let a = open_prs[i];
        let a_refs: HashSet<u64> = pr_all_issue_refs(a).into_iter().collect();
        let a_files: HashSet<String> = a
            .files
            .iter()
            .map(|f| normalize_repo_relative_path(f, &[]))
            .filter(|f| !f.is_empty())
            .collect();

        for b in &open_prs[(i + 1)..] {
            let b_refs = pr_all_issue_refs(b);
            let shared_refs: Vec<u64> = b_refs
                .into_iter()
                .filter(|n| a_refs.contains(n))
                .collect();
            if !shared_refs.is_empty() {
                let ref_list = shared_refs
                    .iter()
                    .map(|n| format!("#{}", n))
                    .collect::<Vec<_>>()
                    .join(", ");
                multi_pr_issue_collisions.push(DuplicatePair {
                    kind: DuplicateKind::DuplicateWorkPr,
                    left_number: a.number,
                    left_title: a.title.clone(),
                    right_number: b.number,
                    right_title: b.title.clone(),
                    score: 1.0,
                    reason: format!(
                        "PR #{} and PR #{} both target {}",
                        a.number, b.number, ref_list
                    ),
                    shared_terms: Vec::new(),
                    shared_files: Vec::new(),
                });
            }

            let mut shared_files: Vec<String> = if !a_files.is_empty() && !b.files.is_empty() {
                b.files
                    .iter()
                    .map(|f| normalize_repo_relative_path(f, &[]))
                    .filter(|f| !f.is_empty() && a_files.contains(f))
                    .collect()
            } else {
                Vec::new()
            };
            shared_files.sort();
            shared_files.dedup();

            if shared_files.len() >= 2 {
                let denom = a_files.len().min(b.files.len()).max(1) as f64;
                let score = (0.75 + 0.24 * (shared_files.len() as f64 / denom)).clamp(0.75, 0.99);
                duplicate_pr_pairs.push(DuplicatePair {
                    kind: DuplicateKind::FileOverlapPr,
                    left_number: a.number,
                    left_title: a.title.clone(),
                    right_number: b.number,
                    right_title: b.title.clone(),
                    score,
                    reason: format!(
                        "PR #{} and PR #{} overlap {} files",
                        a.number,
                        b.number,
                        shared_files.len()
                    ),
                    shared_terms: Vec::new(),
                    shared_files,
                });
            } else {
                let (score, shared_terms) = compute_text_similarity(&a.title, &b.title);
                if score >= thresh {
                    duplicate_pr_pairs.push(DuplicatePair {
                        kind: DuplicateKind::DuplicatePr,
                        left_number: a.number,
                        left_title: a.title.clone(),
                        right_number: b.number,
                        right_title: b.title.clone(),
                        score,
                        reason: format!(
                            "PR #{} and PR #{} have {:.0}% title similarity",
                            a.number,
                            b.number,
                            score * 100.0
                        ),
                        shared_terms,
                        shared_files: Vec::new(),
                    });
                }
            }
        }
    }

    let sort_pairs = |pairs: &mut Vec<DuplicatePair>| {
        pairs.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.left_number.cmp(&b.left_number))
                .then_with(|| a.right_number.cmp(&b.right_number))
        });
    };
    sort_pairs(&mut duplicate_issue_pairs);
    sort_pairs(&mut duplicate_pr_pairs);
    sort_pairs(&mut multi_pr_issue_collisions);

    RepoDuplicateAudit {
        repo: snapshot.repo.clone(),
        open_issues: open_issues.len(),
        open_prs: open_prs.len(),
        duplicate_issue_pairs,
        duplicate_pr_pairs,
        multi_pr_issue_collisions,
    }
}

// ---------------------------------------------------------------------------
// Section 5: Hook Directive & Stop Gate Helpers
// ---------------------------------------------------------------------------

/// Return `true` when the user prompt explicitly mentions creating/filing/opening
/// a GitHub issue or pull request (English or Korean).
pub fn prompt_mentions_issue_or_pr_creation(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    const PATTERNS: &[&str] = &[
        "gh issue create",
        "gh pr create",
        "create_issue",
        "create issue",
        "create an issue",
        "file issue",
        "file an issue",
        "open issue",
        "open an issue",
        "new issue",
        "create pr",
        "create a pr",
        "open pr",
        "open a pr",
        "create pull request",
        "open pull request",
        "new pull request",
        "check-dup",
        "이슈 생성",
        "이슈 등록",
        "이슈 작성",
        "이슈 만들",
        "이슈 열",
        "이슈 올려",
        "새 이슈",
        "이슈를 생성",
        "이슈를 등록",
        "이슈를 만들",
        "이슈를 열",
        "pr 생성",
        "pr 작성",
        "pr 만들",
        "pr 열",
        "pr 올",
        "pr을 생성",
        "pr을 열",
        "pr을 올",
        "풀 리퀘스트",
        "풀리퀘",
        "중복 이슈",
        "중복이슈",
        "중복 작업",
        "중복작업",
    ];
    PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn kind_short_tag(kind: DuplicateKind) -> &'static str {
    match kind {
        DuplicateKind::DuplicateWorkPr => "work-collision",
        DuplicateKind::FileOverlapPr => "file-overlap",
        DuplicateKind::DuplicateIssue => "dup-issue",
        DuplicateKind::DuplicatePr => "dup-pr",
        DuplicateKind::ActiveClaim => "active-claim",
    }
}

/// Format a compact single-line `[github-dup]` hook directive (`<= 360` chars)
/// summarizing the top 3 duplicate/collision candidates.
pub fn format_duplicate_directive_hint(
    repo: &str,
    candidates: &[DuplicateCandidate],
    is_stale: bool,
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let clean_repo = truncate_chars(&collapse_single_line(repo), 80);
    let stale_tag = if is_stale { " (stale)" } else { "" };
    let prefix = if clean_repo.is_empty() {
        format!("[github-dup]{} ", stale_tag)
    } else {
        format!("[github-dup] {}{}: ", clean_repo, stale_tag)
    };
    let suffix = if is_stale {
        " — run 'agentwf issue check-dup --refresh'"
    } else {
        " — run 'agentwf issue check-dup'"
    };

    let budget = MAX_DIRECTIVE_CHARS.saturating_sub(prefix.chars().count() + suffix.chars().count());
    let mut parts = Vec::new();
    let mut used = 0usize;

    for cand in candidates.iter().take(3) {
        let ref_tag = if cand.is_pr {
            format!("PR#{}", cand.number)
        } else {
            format!("#{}", cand.number)
        };
        let title_snip = truncate_chars(&collapse_single_line(&cand.title), 36);
        let item = format!(
            "{}({}) \"{}\" {:.0}%",
            ref_tag,
            kind_short_tag(cand.kind),
            title_snip,
            cand.score * 100.0
        );
        let sep_len = if parts.is_empty() { 0 } else { 2 };
        let item_len = item.chars().count();
        if used + sep_len + item_len <= budget {
            used += sep_len + item_len;
            parts.push(item);
        } else if parts.is_empty() && budget > 8 {
            parts.push(truncate_chars(&item, budget));
            break;
        } else {
            break;
        }
    }

    let line = format!("{}{}{}", prefix, parts.join(", "), suffix);
    Some(truncate_chars(&line, MAX_DIRECTIVE_CHARS))
}

/// Format a compact cold-cache directive hint (`<= 360` chars) when no work cache exists yet.
pub fn format_duplicate_cold_hint(repo: &str) -> String {
    let clean_repo = truncate_chars(&collapse_single_line(repo), 80);
    let line = format!(
        "[github-dup] work cache missing for {} — run 'agentwf issue sync' or 'agentwf issue check-dup --refresh' before filing issues/PRs",
        clean_repo
    );
    truncate_chars(&line, MAX_DIRECTIVE_CHARS)
}

#[derive(Debug, Clone)]
pub struct DuplicateGateContext<'a> {
    pub issues: &'a IssueTracking,
    pub pr_state: &'a str,
    pub pr_number: Option<u64>,
    pub dirty_files: &'a [&'a str],
    pub workspace_paths: &'a [String],
    pub snapshot: &'a RepoWorkSnapshot,
    pub require_no_duplicates: Option<bool>,
    pub repo_hint: Option<&'a str>,
}

/// Evaluate duplicate work / duplicate issue Stop gate invariants against the cached snapshot.
/// Returns `Some(reason)` when a blocking collision or pre-existing duplicate issue is detected.
pub fn evaluate_duplicate_gate(ctx: &DuplicateGateContext<'_>) -> Option<String> {
    if ctx.require_no_duplicates == Some(false) {
        return None;
    }

    let pr_terminal = ctx.pr_state.eq_ignore_ascii_case("MERGED")
        || ctx.pr_state.eq_ignore_ascii_case("CLOSED");
    let strict = ctx.require_no_duplicates == Some(true);
    let dup_threshold = if strict { 0.60 } else { 0.72 };
    let acked = &ctx.issues.acked_duplicate_numbers;

    let mut violations: Vec<String> = Vec::new();
    let mut ack_numbers: Vec<u64> = Vec::new();

    if !pr_terminal {
        // Target issues referenced by this conversation (PR closing refs + linked issues).
        let mut target_issues: HashSet<u64> = ctx
            .issues
            .pr_closes_refs
            .iter()
            .copied()
            .filter(|&n| n >= 1)
            .collect();
        for linked in &ctx.issues.linked {
            if linked.number >= 1 {
                target_issues.insert(linked.number);
            }
        }

        let norm_dirty: HashSet<String> = ctx
            .dirty_files
            .iter()
            .map(|f| normalize_repo_relative_path(f, ctx.workspace_paths))
            .filter(|f| !f.is_empty())
            .collect();

        for other_pr in ctx.snapshot.open_prs_iter() {
            if Some(other_pr.number) == ctx.pr_number || acked.contains(&other_pr.number) {
                continue;
            }

            // Check 1: Another open PR already closes one of our target issues.
            if !target_issues.is_empty() && !other_pr.closes_issues.is_empty() {
                let mut hit_issues: Vec<u64> = other_pr
                    .closes_issues
                    .iter()
                    .copied()
                    .filter(|n| target_issues.contains(n))
                    .collect();
                hit_issues.sort_unstable();
                hit_issues.dedup();
                if !hit_issues.is_empty() {
                    let refs_str = hit_issues
                        .iter()
                        .map(|n| format!("#{}", n))
                        .collect::<Vec<_>>()
                        .join(", ");
                    violations.push(format!(
                        "open PR #{} (\"{}\") already closes {}",
                        other_pr.number,
                        truncate_chars(&other_pr.title, 60),
                        refs_str
                    ));
                    ack_numbers.push(other_pr.number);
                }
            }

            // Check 2: Another open PR shares >= 2 normalized repo-relative files with dirty_files.
            if norm_dirty.len() >= 2 && !other_pr.files.is_empty() {
                let mut overlap: Vec<String> = other_pr
                    .files
                    .iter()
                    .map(|f| normalize_repo_relative_path(f, ctx.workspace_paths))
                    .filter(|f| !f.is_empty() && norm_dirty.contains(f))
                    .collect();
                overlap.sort();
                overlap.dedup();
                if overlap.len() >= 2 {
                    let preview = overlap
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    violations.push(format!(
                        "open PR #{} overlaps {} dirty files ({})",
                        other_pr.number,
                        overlap.len(),
                        preview
                    ));
                    ack_numbers.push(other_pr.number);
                }
            }
        }
    }

    // Check 3: Linked issue matches an older pre-existing open issue in the snapshot.
    for linked in &ctx.issues.linked {
        if linked.number == 0
            || linked.title.trim().is_empty()
            || acked.contains(&linked.number)
        {
            continue;
        }
        let mut best_match: Option<(&CachedGithubIssue, f64)> = None;
        for older in ctx.snapshot.open_issues_iter() {
            if older.number >= linked.number || acked.contains(&older.number) {
                continue;
            }
            let (score, _) = compute_text_similarity(&linked.title, &older.title);
            if score >= dup_threshold {
                if best_match.map(|(_, s)| score > s).unwrap_or(true) {
                    best_match = Some((older, score));
                }
            }
        }
        if let Some((older, score)) = best_match {
            violations.push(format!(
                "linked issue #{} (\"{}\") duplicates older open issue #{} (\"{}\", {:.0}%)",
                linked.number,
                truncate_chars(&linked.title, 48),
                older.number,
                truncate_chars(&older.title, 48),
                score * 100.0
            ));
            ack_numbers.push(older.number);
        }
    }

    if violations.is_empty() {
        return None;
    }

    ack_numbers.sort_unstable();
    ack_numbers.dedup();
    let repo_label = ctx
        .repo_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let s = ctx.snapshot.repo.trim();
            if s.is_empty() { None } else { Some(s) }
        });
    let ack_hint = ack_numbers
        .first()
        .map(|n| format!("agentwf issue ack-dup -c <id> --number {}", n))
        .unwrap_or_else(|| "agentwf issue ack-dup -c <id> --number <n>".to_string());

    let header = match repo_label {
        Some(r) => format!("Duplicate work/issue detected in {}: ", r),
        None => "Duplicate work/issue detected: ".to_string(),
    };
    Some(format!(
        "{}{}. Coordinate/deduplicate or acknowledge with `{}`.",
        header,
        violations.join("; "),
        ack_hint
    ))
}

// ---------------------------------------------------------------------------
// Section 6: CLI-Only GitHub Sync Helper (NEVER called in hooks)
// ---------------------------------------------------------------------------

/// CLI-only helper (NEVER call in hooks): fetch open issues and open PRs via `gh api`.
/// When `with_files` is `true`, also fetches changed file paths for up to 25 open PRs.
pub fn fetch_repo_work_snapshot_via_gh(
    repo: &str,
    with_files: bool,
    gh_bin: Option<&str>,
) -> Result<(Vec<CachedGithubIssue>, Vec<CachedGithubPr>), String> {
    let norm_repo =
        normalize_repo(repo).ok_or_else(|| format!("invalid GitHub repository: {:?}", repo))?;
    let bin = gh_bin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");

    let issues_endpoint = format!("repos/{}/issues?state=open&per_page=100", norm_repo);
    let issues_out = Command::new(bin)
        .args(["api", &issues_endpoint])
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !issues_out.status.success() {
        let stderr = String::from_utf8_lossy(&issues_out.stderr);
        return Err(format!(
            "`{} api {}` failed (exit {:?}): {}",
            bin,
            issues_endpoint,
            issues_out.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let issues_val: Value = serde_json::from_slice(&issues_out.stdout)
        .map_err(|e| format!("invalid JSON from `{} api {}`: {}", bin, issues_endpoint, e))?;
    let issues_arr = issues_val
        .as_array()
        .ok_or_else(|| "expected JSON array from issues API".to_string())?;
    let issues: Vec<CachedGithubIssue> = issues_arr
        .iter()
        .filter(|item| {
            !item
                .as_object()
                .map(|m| m.contains_key("pull_request"))
                .unwrap_or(false)
        })
        .filter_map(parse_cached_issue_from_json)
        .collect();

    let pulls_endpoint = format!("repos/{}/pulls?state=open&per_page=100", norm_repo);
    let pulls_out = Command::new(bin)
        .args(["api", &pulls_endpoint])
        .output()
        .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
    if !pulls_out.status.success() {
        let stderr = String::from_utf8_lossy(&pulls_out.stderr);
        return Err(format!(
            "`{} api {}` failed (exit {:?}): {}",
            bin,
            pulls_endpoint,
            pulls_out.status.code(),
            truncate_chars(stderr.trim(), 240)
        ));
    }
    let pulls_val: Value = serde_json::from_slice(&pulls_out.stdout)
        .map_err(|e| format!("invalid JSON from `{} api {}`: {}", bin, pulls_endpoint, e))?;
    let pulls_arr = pulls_val
        .as_array()
        .ok_or_else(|| "expected JSON array from pulls API".to_string())?;
    let mut prs: Vec<CachedGithubPr> = pulls_arr
        .iter()
        .filter_map(parse_cached_pr_from_json)
        .collect();
    prs = normalize_prs_vec(prs);

    if with_files {
        for pr in prs.iter_mut().take(MAX_PRS_FOR_FILE_FETCH) {
            let files_endpoint = format!(
                "repos/{}/pulls/{}/files?per_page=100",
                norm_repo, pr.number
            );
            let files_out = Command::new(bin)
                .args(["api", &files_endpoint])
                .output()
                .map_err(|e| format!("failed to execute `{}`: {}", bin, e))?;
            if !files_out.status.success() {
                continue;
            }
            if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&files_out.stdout) {
                let files: Vec<String> = arr
                    .iter()
                    .filter_map(|item| {
                        item.as_object()
                            .and_then(|m| m.get("filename").or_else(|| m.get("path")))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .collect();
                pr.files = sanitize_file_list(files);
            }
        }
    }

    Ok((normalize_issues_vec(issues), prs))
}

// ---------------------------------------------------------------------------
// Section 7: Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::LinkedIssue;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agentwf_dup_test_{}_{}_{}",
                prefix,
                std::process::id(),
                seq
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn korean_compound_2gram_similarity_matches_spacing_variants() {
        let (score, shared) = compute_text_similarity("중복이슈 검사", "중복 이슈 점검");
        assert!(
            score >= 0.50,
            "expected Korean compound 2-gram match >= 0.50, got {} (shared={:?})",
            score,
            shared
        );
        assert!(shared.iter().any(|t| t == "중복"));
        assert!(shared.iter().any(|t| t == "이슈"));

        let (strong_ko, _) = compute_text_similarity(
            "feat(dup): 중복이슈 검사 기능을 추가",
            "[feat] 중복 이슈 검사 기능 구현",
        );
        assert!(
            strong_ko >= 0.65,
            "expected high Korean similarity >= 0.65, got {}",
            strong_ko
        );
    }

    #[test]
    fn english_identifier_similarity_and_single_word_false_positive_rejection() {
        let (id_score, terms) = compute_text_similarity(
            "fix(hooks): timeout in src/hooks.rs evaluate_duplicate_gate",
            "Harden hooks.rs evaluate_duplicate_gate timeout handling",
        );
        assert!(
            id_score >= 0.72,
            "expected strong EN identifier match >= 0.72, got {} (terms={:?})",
            id_score,
            terms
        );
        assert!(terms.iter().any(|t| t == "evaluate_duplicate_gate" || t == "hooks.rs"));

        // Single shared word must be rejected as 0.0 to prevent false positives.
        let (fp_score, fp_terms) = compute_text_similarity(
            "Add telemetry metrics for parser",
            "Refactor authentication middleware for parser",
        );
        assert_eq!(fp_score, 0.0, "1-word overlap should be rejected: {:?}", fp_terms);
        assert!(fp_terms.is_empty());
    }

    #[test]
    fn extract_hash_issue_refs_skips_code_and_urls() {
        let text = "Working on #12 and (#34).\n```md\nIgnore #99\n```\nInline `#88` and https://example.com/#77 color:#123456 foo#55 a_#66 #0 #42번 이슈";
        let refs = extract_hash_issue_refs(text);
        assert_eq!(refs, vec![12, 34, 42]);
    }

    #[test]
    fn pr_hash_collision_and_file_overlap_with_abs_vs_relative_paths() {
        let snapshot = RepoWorkSnapshot {
            repo: "acme/demo".to_string(),
            issues: vec![CachedGithubIssue {
                number: 42,
                title: "Add duplicate check".to_string(),
                state: "open".to_string(),
                assignees: vec!["alice".to_string()],
                ..Default::default()
            }],
            prs: vec![
                CachedGithubPr {
                    number: 101,
                    title: "Implement feature for #42".to_string(),
                    state: "open".to_string(),
                    head_ref: "feat/issue-42".to_string(),
                    closes_issues: vec![42],
                    files: vec!["src/dup.rs".to_string(), "src/lib.rs".to_string()],
                    ..Default::default()
                },
                CachedGithubPr {
                    number: 102,
                    title: "Unrelated refactor".to_string(),
                    state: "open".to_string(),
                    files: vec![
                        "./src/hooks.rs".to_string(),
                        "src\\config.rs".to_string(),
                    ],
                    ..Default::default()
                },
            ],
            updated_at: now_secs(),
        };

        let ws = vec!["/workspace/demo".to_string()];
        let query_files = vec![
            "/workspace/demo/src/hooks.rs".to_string(),
            "/workspace/demo/src/config.rs".to_string(),
        ];
        let query = DuplicateQuery {
            title: "Work on #42",
            body: "",
            issue_refs: &[],
            files: &query_files,
            exclude_issue_numbers: &[],
            exclude_pr_numbers: &[],
            acked_numbers: &[],
            workspace_paths: &ws,
            min_score: 0.55,
        };

        let cands = check_duplicates_against_snapshot(&snapshot, &query);
        assert!(cands
            .iter()
            .any(|c| c.kind == DuplicateKind::DuplicateWorkPr && c.number == 101 && c.score == 1.0));
        assert!(cands.iter().any(|c| {
            c.kind == DuplicateKind::FileOverlapPr
                && c.number == 102
                && c.score >= 0.75
                && c.shared_files == vec!["src/config.rs", "src/hooks.rs"]
        }));
        assert!(cands
            .iter()
            .any(|c| c.kind == DuplicateKind::ActiveClaim && c.number == 42 && c.score == 0.90));
    }

    #[test]
    fn passive_cache_update_handles_headers_placeholders_and_preserves_on_empty_array() {
        let dir = TempDirGuard::new("passive");
        let store = GithubWorkCacheStore::new(Some(&dir.path));

        // 1. `gh api repos/{owner}/{repo}/issues` with `Command output:` header splits issues & PRs.
        let args = json!({
            "CommandLine": "gh api repos/{owner}/{repo}/issues?state=open"
        });
        let resp = json!({
            "output": "Command output:\n[\n  {\"number\": 10, \"title\": \"First issue\", \"state\": \"open\", \"labels\": [{\"name\": \"bug\"}], \"assignees\": [{\"login\": \"dev1\"}], \"milestone\": {\"number\": 3}},\n  {\"number\": 11, \"title\": \"Open PR stub\", \"state\": \"open\", \"pull_request\": {\"url\": \"https://api.github.com/repos/acme/demo/pulls/11\"}}\n]"
        });
        assert!(maybe_update_work_cache_from_tool_call_with_repo(
            "run_command",
            Some(&args),
            Some(&resp),
            false,
            Some(&dir.path),
            Some("acme/demo"),
        ));

        let cache = store.load().expect("cache should exist");
        let snap = cache.find_repo("acme/demo").expect("repo snapshot");
        assert_eq!(snap.issues.len(), 1);
        assert_eq!(snap.issues[0].number, 10);
        assert_eq!(snap.issues[0].milestone_number, Some(3));
        assert_eq!(snap.prs.len(), 1);
        assert_eq!(snap.prs[0].number, 11);

        // 2. Empty `[]` response must NOT wipe populated cache.
        let empty_args = json!({
            "CommandLine": "gh issue list -R acme/demo --label nonexistent --json number,title,state"
        });
        let empty_resp = json!({ "stdout": "[]" });
        assert!(!maybe_update_work_cache_from_tool_call(
            "bash",
            Some(&empty_args),
            Some(&empty_resp),
            false,
            Some(&dir.path),
        ));
        let after_empty = store.load().expect("cache still intact");
        assert_eq!(
            after_empty.find_repo("acme/demo").unwrap().issues.len(),
            1
        );

        // 3. `gh pr view` single object updates PR with headRefName, closes_issues, and files.
        let pr_view_args = json!({
            "command": "gh pr view 11 -R acme/demo --json number,title,state,isDraft,headRefName,body,files"
        });
        let pr_view_resp = json!({
            "content": [{
                "text": "Output:\n{\"number\": 11, \"title\": \"Open PR stub\", \"state\": \"OPEN\", \"isDraft\": false, \"headRefName\": \"feat/10\", \"body\": \"Closes #10\", \"files\": [{\"path\": \"src/dup.rs\"}]}"
            }]
        });
        assert!(maybe_update_work_cache_from_tool_call(
            "exec_command",
            Some(&pr_view_args),
            Some(&pr_view_resp),
            false,
            Some(&dir.path),
        ));
        let after_pr = store.load().expect("cache updated");
        let pr11 = &after_pr.find_repo("acme/demo").unwrap().prs[0];
        assert_eq!(pr11.head_ref, "feat/10");
        assert_eq!(pr11.closes_issues, vec![10]);
        assert_eq!(pr11.files, vec!["src/dup.rs"]);

        // 4. Corrupt cache fails open cleanly.
        fs::write(store.path(), "{not valid json").expect("write corrupt");
        assert!(store.load().is_none());
    }

    #[test]
    fn evaluate_duplicate_gate_covers_collision_older_dup_self_ack_and_opt_out() {
        let snapshot = RepoWorkSnapshot {
            repo: "acme/demo".to_string(),
            issues: vec![
                CachedGithubIssue {
                    number: 5,
                    title: "Duplicate issue check in hooks.rs".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                },
                CachedGithubIssue {
                    number: 20,
                    title: "Duplicate issue check in hooks.rs".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                },
            ],
            prs: vec![
                CachedGithubPr {
                    number: 50,
                    title: "Other PR closing #12".to_string(),
                    state: "open".to_string(),
                    closes_issues: vec![12],
                    files: vec!["src/dup.rs".to_string(), "src/lib.rs".to_string()],
                    ..Default::default()
                },
                CachedGithubPr {
                    number: 60,
                    title: "Self PR".to_string(),
                    state: "open".to_string(),
                    closes_issues: vec![12],
                    files: vec!["src/dup.rs".to_string(), "src/lib.rs".to_string()],
                    ..Default::default()
                },
            ],
            updated_at: now_secs(),
        };

        let mut issues = IssueTracking {
            linked: vec![LinkedIssue {
                number: 20,
                repo: "acme/demo".to_string(),
                url: String::new(),
                title: "Duplicate issue check in hooks.rs".to_string(),
                status: "open".to_string(),
                board_added: false,
                milestone: String::new(),
                milestone_number: None,
                labels: Vec::new(),
                updated_at: 0.0,
            }],
            pr_closes_refs: vec![12],
            ..Default::default()
        };
        let ws = vec!["/repo".to_string()];
        let dirty = ["/repo/src/dup.rs", "/repo/src/lib.rs"];

        // Active collision (PR #50) + older duplicate issue (#5) blocked; self PR #60 excluded.
        let msg = evaluate_duplicate_gate(&DuplicateGateContext {
            issues: &issues,
            pr_state: "OPEN",
            pr_number: Some(60),
            dirty_files: &dirty,
            workspace_paths: &ws,
            snapshot: &snapshot,
            require_no_duplicates: None,
            repo_hint: Some("acme/demo"),
        })
        .expect("should block on PR #50 collision and older issue #5");
        assert!(msg.contains("PR #50"), "msg={}", msg);
        assert!(!msg.contains("PR #60"), "self PR must be excluded: {}", msg);
        assert!(msg.contains("#5"), "older issue #5 expected: {}", msg);
        assert!(msg.contains("agentwf issue ack-dup"), "msg={}", msg);

        // Opt-out via `Some(false)` returns None immediately.
        assert!(evaluate_duplicate_gate(&DuplicateGateContext {
            issues: &issues,
            pr_state: "OPEN",
            pr_number: Some(60),
            dirty_files: &dirty,
            workspace_paths: &ws,
            snapshot: &snapshot,
            require_no_duplicates: Some(false),
            repo_hint: Some("acme/demo"),
        })
        .is_none());

        // Acking PR #50 and older issue #5 clears the gate.
        issues.acked_duplicate_numbers = vec![5, 50];
        assert!(evaluate_duplicate_gate(&DuplicateGateContext {
            issues: &issues,
            pr_state: "OPEN",
            pr_number: Some(60),
            dirty_files: &dirty,
            workspace_paths: &ws,
            snapshot: &snapshot,
            require_no_duplicates: Some(true),
            repo_hint: Some("acme/demo"),
        })
        .is_none());

        // Merged PR skips PR-collision checks (still checks linked issue dup unless acked).
        issues.acked_duplicate_numbers = vec![5];
        assert!(evaluate_duplicate_gate(&DuplicateGateContext {
            issues: &issues,
            pr_state: "MERGED",
            pr_number: Some(60),
            dirty_files: &dirty,
            workspace_paths: &ws,
            snapshot: &snapshot,
            require_no_duplicates: None,
            repo_hint: Some("acme/demo"),
        })
        .is_none());
    }

    #[test]
    fn audit_repo_work_duplicates_detects_issue_dups_pr_overlaps_and_multi_pr_collisions() {
        let snapshot = RepoWorkSnapshot {
            repo: "acme/demo".to_string(),
            issues: vec![
                CachedGithubIssue {
                    number: 1,
                    title: "Fix stop hook timeout in src/hooks.rs".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                },
                CachedGithubIssue {
                    number: 2,
                    title: "Resolve stop hook timeout in src/hooks.rs".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                },
                CachedGithubIssue {
                    number: 3,
                    title: "Add dark mode theme toggle".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                },
            ],
            prs: vec![
                CachedGithubPr {
                    number: 10,
                    title: "Fix #1 timeout".to_string(),
                    state: "open".to_string(),
                    closes_issues: vec![1],
                    files: vec!["src/hooks.rs".to_string(), "src/config.rs".to_string()],
                    ..Default::default()
                },
                CachedGithubPr {
                    number: 11,
                    title: "Alternative patch for #1".to_string(),
                    state: "open".to_string(),
                    closes_issues: vec![1],
                    files: vec!["src/hooks.rs".to_string(), "src/config.rs".to_string()],
                    ..Default::default()
                },
            ],
            updated_at: now_secs(),
        };

        let audit = audit_repo_work_duplicates(&snapshot, 0.65);
        assert!(!audit.is_clean());
        assert_eq!(audit.open_issues, 3);
        assert_eq!(audit.open_prs, 2);
        assert_eq!(audit.duplicate_issue_pairs.len(), 1);
        assert_eq!(audit.duplicate_issue_pairs[0].left_number, 1);
        assert_eq!(audit.duplicate_issue_pairs[0].right_number, 2);
        assert_eq!(audit.multi_pr_issue_collisions.len(), 1);
        assert_eq!(audit.duplicate_pr_pairs.len(), 1);
        assert_eq!(audit.duplicate_pr_pairs[0].kind, DuplicateKind::FileOverlapPr);
    }

    #[test]
    fn directive_helpers_respect_length_bounds_and_prompt_detection() {
        assert!(prompt_mentions_issue_or_pr_creation("새 이슈 생성해줘"));
        assert!(prompt_mentions_issue_or_pr_creation("Please open a PR for this"));
        assert!(!prompt_mentions_issue_or_pr_creation("What does src/dup.rs do?"));

        let cold = format_duplicate_cold_hint("acme/demo");
        assert!(cold.starts_with("[github-dup]"));
        assert!(cold.chars().count() <= 360);
        assert!(cold.contains("agentwf issue sync"));

        let cands = vec![DuplicateCandidate {
            kind: DuplicateKind::DuplicateWorkPr,
            number: 77,
            is_pr: true,
            title: "Very long title ".repeat(20),
            score: 1.0,
            reason: "collision".to_string(),
            shared_terms: Vec::new(),
            shared_files: Vec::new(),
            closes_issues: vec![12],
            assignees: Vec::new(),
        }];
        let hint = format_duplicate_directive_hint("acme/demo", &cands, true).unwrap();
        assert!(hint.starts_with("[github-dup]"));
        assert!(hint.contains("(stale)"));
        assert!(hint.contains("agentwf issue check-dup"));
        assert!(hint.chars().count() <= 360);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_repo_work_snapshot_via_gh_offline_with_and_without_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard::new("fake_gh");
        let fake_gh = dir.path.join("gh");
        let script = r#"#!/bin/sh
case "$2" in
  repos/acme/demo/issues*)
    cat <<'EOF'
[
  {"number": 1, "title": "Real issue", "state": "open", "labels": [{"name": "bug"}], "assignees": [{"login": "u1"}], "milestone": {"number": 2}, "updated_at": "2026-01-01T00:00:00Z"},
  {"number": 2, "title": "PR returned by issues endpoint", "state": "open", "pull_request": {"url": "https://api.github.com/repos/acme/demo/pulls/2"}}
]
EOF
    ;;
  repos/acme/demo/pulls/2/files*)
    cat <<'EOF'
[
  {"filename": "src/dup.rs"},
  {"filename": "src/lib.rs"}
]
EOF
    ;;
  repos/acme/demo/pulls*)
    cat <<'EOF'
[
  {"number": 2, "title": "Fix real issue", "state": "open", "draft": false, "head": {"ref": "fix/1"}, "body": "Closes #1", "assignees": [{"login": "u2"}], "labels": [{"name": "enhancement"}], "updated_at": "2026-01-02T00:00:00Z"}
]
EOF
    ;;
  *)
    echo "unexpected endpoint: $2" >&2
    exit 1
    ;;
esac
"#;
        fs::write(&fake_gh, script).expect("write fake gh");
        let mut perms = fs::metadata(&fake_gh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_gh, perms).unwrap();

        let gh_str = fake_gh.to_str().unwrap();

        // Without files
        let (issues, prs) =
            fetch_repo_work_snapshot_via_gh("acme/demo", false, Some(gh_str)).expect("sync ok");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 1);
        assert_eq!(issues[0].milestone_number, Some(2));
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 2);
        assert_eq!(prs[0].head_ref, "fix/1");
        assert_eq!(prs[0].closes_issues, vec![1]);
        assert!(prs[0].files.is_empty());

        // With files
        let (issues_f, prs_f) =
            fetch_repo_work_snapshot_via_gh("acme/demo", true, Some(gh_str)).expect("sync files ok");
        assert_eq!(issues_f.len(), 1);
        assert_eq!(prs_f.len(), 1);
        assert_eq!(prs_f[0].files, vec!["src/dup.rs", "src/lib.rs"]);
    }

    #[test]
    fn store_upsert_clear_staleness_and_legacy_issue_tracking_compat() {
        let dir = TempDirGuard::new("store");
        let store = GithubWorkCacheStore::new(Some(&dir.path));
        assert!(store.load().is_none());
        assert!(!store.clear().expect("clear missing"));

        let cache = store
            .upsert_repo(
                "Acme/Demo",
                vec![CachedGithubIssue {
                    number: 1,
                    title: "Initial issue".to_string(),
                    state: "open".to_string(),
                    ..Default::default()
                }],
                vec![CachedGithubPr {
                    number: 2,
                    title: "Initial PR".to_string(),
                    state: "open".to_string(),
                    files: vec!["src/lib.rs".to_string()],
                    ..Default::default()
                }],
            )
            .expect("upsert repo");
        let snap = cache.find_repo("acme/demo").expect("found repo");
        assert!(!snap.is_stale(snap.updated_at + 10.0, 60));
        assert!(snap.is_stale(snap.updated_at + 120.0, 60));

        // Single-file exact overlap triggers FileOverlapPr when query has 1 file.
        let one_file = vec!["./src/lib.rs".to_string()];
        let q = DuplicateQuery {
            title: "",
            body: "",
            issue_refs: &[],
            files: &one_file,
            exclude_issue_numbers: &[],
            exclude_pr_numbers: &[],
            acked_numbers: &[],
            workspace_paths: &[],
            min_score: 0.70,
        };
        let hits = check_duplicates_against_snapshot(snap, &q);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, DuplicateKind::FileOverlapPr);
        assert!(hits[0].score >= 0.75);

        // Passive `pulls/<n>/files` updates cached PR files; `has_error = true` is ignored.
        let files_args = json!({ "CommandLine": "gh api repos/:owner/:repo/pulls/2/files" });
        let files_resp = json!({ "stdout": "[{\"filename\": \"src/dup.rs\"}, {\"filename\": \"src/lib.rs\"}]" });
        assert!(!maybe_update_work_cache_from_tool_call_with_repo(
            "run_command",
            Some(&files_args),
            Some(&files_resp),
            true,
            Some(&dir.path),
            Some("acme/demo"),
        ));
        assert!(maybe_update_work_cache_from_tool_call_with_repo(
            "run_command",
            Some(&files_args),
            Some(&files_resp),
            false,
            Some(&dir.path),
            Some("acme/demo"),
        ));
        let updated = store.load().unwrap();
        assert_eq!(
            updated.find_repo("acme/demo").unwrap().prs[0].files,
            vec!["src/dup.rs", "src/lib.rs"]
        );

        assert!(store.clear().expect("clear existing"));
        assert!(store.load().is_none());

        // Legacy IssueTracking JSON without `acked_duplicate_numbers` deserializes cleanly.
        let legacy: IssueTracking =
            serde_json::from_str(r#"{"linked":[],"pr_closes_refs":[7],"milestone":""}"#)
                .expect("legacy IssueTracking deserializes");
        assert!(legacy.acked_duplicate_numbers.is_empty());
        assert_eq!(legacy.pr_closes_refs, vec![7]);
    }
}
