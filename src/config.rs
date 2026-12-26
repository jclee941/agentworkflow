//! Per-project `.agentworkflow.json` override configuration loader and matchers.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::state::{acquire_lock, atomic_write_json};

pub const PROJECT_CONFIG_FILE: &str = ".agentworkflow.json";
pub const GLOBAL_CONFIG_FILE: &str = "config.json";
pub const DEFAULT_MILESTONE_CACHE_TTL_SECS: u64 = 21_600;
pub const DEFAULT_WORK_CACHE_TTL_SECS: u64 = 3_600;
pub const DEFAULT_CONTEXT_ROT_STEPS: usize = 40;
pub const DEFAULT_CONTEXT_ROT_BYTES: u64 = 512 * 1024;
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

fn default_true() -> bool {
    true
}

fn default_milestone_exclude_labels() -> Vec<String> {
    vec![
        "improvement-loop-ledger".to_string(),
        "improvement-loop-state".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProjectConfig {
    pub disabled: bool,
    pub max_continuations: Option<usize>,
    pub extra_verify_commands: Vec<String>,
    pub ignore_dirty_paths: Vec<String>,
    pub require_peer_review: bool,
    pub require_pr_merged: bool,
    pub require_issue_link: bool,
    #[serde(default = "default_true")]
    pub inject_github_templates: bool,
    pub check_comment_slop: bool,
    pub disable_quality_guard: bool,
    pub require_swarm_verifier: bool,
    pub require_milestone: Option<bool>,
    #[serde(default = "default_true")]
    pub inject_github_milestones: bool,
    pub milestone_exclude_issues: Vec<u64>,
    #[serde(default = "default_milestone_exclude_labels")]
    pub milestone_exclude_labels: Vec<String>,
    pub milestone_cache_ttl_secs: Option<u64>,
    #[serde(default = "default_true")]
    pub check_github_duplicates: bool,
    pub require_no_duplicates: Option<bool>,
    pub work_cache_ttl_secs: Option<u64>,
    #[serde(default = "default_true")]
    pub pre_tool_guards: bool,
    #[serde(default = "default_true")]
    pub inject_workspace_context: bool,
    #[serde(default = "default_true")]
    pub auto_promote_on_edit: bool,
    pub context_rot_step_threshold: Option<usize>,
    pub context_rot_bytes_threshold: Option<u64>,
    pub routing: crate::routing::RoutingOverride,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            disabled: false,
            max_continuations: None,
            extra_verify_commands: Vec::new(),
            ignore_dirty_paths: Vec::new(),
            require_peer_review: false,
            require_pr_merged: false,
            require_issue_link: false,
            inject_github_templates: true,
            check_comment_slop: false,
            disable_quality_guard: false,
            require_swarm_verifier: false,
            require_milestone: None,
            inject_github_milestones: true,
            milestone_exclude_issues: Vec::new(),
            milestone_exclude_labels: default_milestone_exclude_labels(),
            milestone_cache_ttl_secs: None,
            check_github_duplicates: true,
            require_no_duplicates: None,
            work_cache_ttl_secs: None,
            pre_tool_guards: true,
            inject_workspace_context: true,
            auto_promote_on_edit: true,
            context_rot_step_threshold: None,
            context_rot_bytes_threshold: None,
            routing: crate::routing::RoutingOverride::default(),
        }
    }
}

/// Sparse configuration overrides shared by global `~/.config/agentworkflow/config.json`
/// and per-project `.agentworkflow.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConfigOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_continuations: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_verify_commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_dirty_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_peer_review: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_pr_merged: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_issue_link: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_github_templates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_comment_slop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_quality_guard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_swarm_verifier: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_milestone: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_github_milestones: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone_exclude_issues: Option<Vec<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone_exclude_labels: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone_cache_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_github_duplicates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_no_duplicates: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_cache_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_tool_guards: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_workspace_context: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_promote_on_edit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_rot_step_threshold: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_rot_bytes_threshold: Option<u64>,
    #[serde(skip_serializing_if = "crate::routing::RoutingOverride::is_empty")]
    pub routing: crate::routing::RoutingOverride,
}

fn merge_routing_override(
    dst: &mut crate::routing::RoutingOverride,
    src: &crate::routing::RoutingOverride,
) {
    if src.mode.is_some() {
        dst.mode = src.mode.clone();
    }
    if src.deepseek_enabled.is_some() {
        dst.deepseek_enabled = src.deepseek_enabled;
    }
    if src.deepseek_driver.is_some() {
        dst.deepseek_driver = src.deepseek_driver.clone();
    }
    if src.deepseek_provider_instance.is_some() {
        dst.deepseek_provider_instance = src.deepseek_provider_instance.clone();
    }
    if src.deepseek_preferred_prefixes.is_some() {
        dst.deepseek_preferred_prefixes = src.deepseek_preferred_prefixes.clone();
    }
    if src.deepseek_models.deep.is_some() {
        dst.deepseek_models.deep = src.deepseek_models.deep.clone();
    }
    if src.deepseek_models.fast.is_some() {
        dst.deepseek_models.fast = src.deepseek_models.fast.clone();
    }
    if src.gemini_models.quick.is_some() {
        dst.gemini_models.quick = src.gemini_models.quick.clone();
    }
    if src.gemini_models.research.is_some() {
        dst.gemini_models.research = src.gemini_models.research.clone();
    }
    if src.gemini_models.ops.is_some() {
        dst.gemini_models.ops = src.gemini_models.ops.clone();
    }
    if src.gemini_models.visual.is_some() {
        dst.gemini_models.visual = src.gemini_models.visual.clone();
    }
    if src.gemini_models.deep.is_some() {
        dst.gemini_models.deep = src.gemini_models.deep.clone();
    }
    if src.gemini_models.xhigh.is_some() {
        dst.gemini_models.xhigh = src.gemini_models.xhigh.clone();
    }
    if src.gemini_models.verifier.is_some() {
        dst.gemini_models.verifier = src.gemini_models.verifier.clone();
    }
    if src.category_providers.quick.is_some() {
        dst.category_providers.quick = src.category_providers.quick.clone();
    }
    if src.category_providers.research.is_some() {
        dst.category_providers.research = src.category_providers.research.clone();
    }
    if src.category_providers.ops.is_some() {
        dst.category_providers.ops = src.category_providers.ops.clone();
    }
    if src.category_providers.visual.is_some() {
        dst.category_providers.visual = src.category_providers.visual.clone();
    }
    if src.category_providers.deep.is_some() {
        dst.category_providers.deep = src.category_providers.deep.clone();
    }
    if src.cache_ttl_secs.is_some() {
        dst.cache_ttl_secs = src.cache_ttl_secs;
    }
    dst.normalize();
}

impl ConfigOverride {
    pub fn normalize(&mut self) {
        if self.max_continuations == Some(0) {
            self.max_continuations = None;
        }
        if let Some(cmds) = self.extra_verify_commands.as_mut() {
            *cmds = cmds
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(paths) = self.ignore_dirty_paths.as_mut() {
            *paths = paths
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(issues) = self.milestone_exclude_issues.as_mut() {
            issues.retain(|&n| n > 0);
            issues.sort_unstable();
            issues.dedup();
        }
        if let Some(labels) = self.milestone_exclude_labels.as_mut() {
            *labels = labels
                .iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            labels.sort();
            labels.dedup();
        }
        if self.milestone_cache_ttl_secs == Some(0) {
            self.milestone_cache_ttl_secs = None;
        }
        if self.work_cache_ttl_secs == Some(0) {
            self.work_cache_ttl_secs = None;
        }
        self.routing.normalize();
    }

    pub fn apply_to(&self, cfg: &mut ProjectConfig) {
        let mut norm = self.clone();
        norm.normalize();

        if let Some(v) = norm.disabled {
            cfg.disabled = v;
        }
        if let Some(v) = norm.max_continuations {
            cfg.max_continuations = Some(v);
        }
        if let Some(v) = norm.extra_verify_commands {
            cfg.extra_verify_commands = v;
        }
        if let Some(v) = norm.ignore_dirty_paths {
            cfg.ignore_dirty_paths = v;
        }
        if let Some(v) = norm.require_peer_review {
            cfg.require_peer_review = v;
        }
        if let Some(v) = norm.require_pr_merged {
            cfg.require_pr_merged = v;
        }
        if let Some(v) = norm.require_issue_link {
            cfg.require_issue_link = v;
        }
        if let Some(v) = norm.inject_github_templates {
            cfg.inject_github_templates = v;
        }
        if let Some(v) = norm.check_comment_slop {
            cfg.check_comment_slop = v;
        }
        if let Some(v) = norm.disable_quality_guard {
            cfg.disable_quality_guard = v;
        }
        if let Some(v) = norm.require_swarm_verifier {
            cfg.require_swarm_verifier = v;
        }
        if let Some(v) = norm.require_milestone {
            cfg.require_milestone = Some(v);
        }
        if let Some(v) = norm.inject_github_milestones {
            cfg.inject_github_milestones = v;
        }
        if let Some(v) = norm.milestone_exclude_issues {
            cfg.milestone_exclude_issues = v;
        }
        if let Some(v) = norm.milestone_exclude_labels {
            cfg.milestone_exclude_labels = v;
        }
        if let Some(v) = norm.milestone_cache_ttl_secs {
            cfg.milestone_cache_ttl_secs = Some(v);
        }
        if let Some(v) = norm.check_github_duplicates {
            cfg.check_github_duplicates = v;
        }
        if let Some(v) = norm.require_no_duplicates {
            cfg.require_no_duplicates = Some(v);
        }
        if let Some(v) = norm.work_cache_ttl_secs {
            cfg.work_cache_ttl_secs = Some(v);
        }
        if let Some(v) = norm.pre_tool_guards {
            cfg.pre_tool_guards = v;
        }
        if let Some(v) = norm.inject_workspace_context {
            cfg.inject_workspace_context = v;
        }
        if let Some(v) = norm.auto_promote_on_edit {
            cfg.auto_promote_on_edit = v;
        }
        if let Some(v) = norm.context_rot_step_threshold {
            cfg.context_rot_step_threshold = Some(v);
        }
        if let Some(v) = norm.context_rot_bytes_threshold {
            cfg.context_rot_bytes_threshold = Some(v);
        }
        if !norm.routing.is_empty() {
            merge_routing_override(&mut cfg.routing, &norm.routing);
        }
    }
}

fn resolve_global_config_path_from(
    env_config: Option<&str>,
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> PathBuf {
    if let Some(trimmed) = env_config.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(trimmed);
    }
    if let Some(trimmed) = xdg_config_home.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed)
                .join("agentworkflow")
                .join(GLOBAL_CONFIG_FILE);
        }
    }
    let home_dir = home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    PathBuf::from(home_dir)
        .join(".config")
        .join("agentworkflow")
        .join(GLOBAL_CONFIG_FILE)
}

/// Resolve global config path:
/// `AGENTWORKFLOW_CONFIG` > absolute `XDG_CONFIG_HOME/agentworkflow/config.json` > `HOME/.config/agentworkflow/config.json`.
pub fn resolve_global_config_path() -> PathBuf {
    let env_config = env::var("AGENTWORKFLOW_CONFIG").ok();
    let xdg_config_home = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    resolve_global_config_path_from(
        env_config.as_deref(),
        xdg_config_home.as_deref(),
        home.as_deref(),
    )
}

enum OverrideReadOutcome {
    Missing,
    Invalid,
    Valid(ConfigOverride),
}

fn parse_override_str(raw: &str) -> Option<ConfigOverride> {
    if raw.trim().is_empty() {
        return Some(ConfigOverride::default());
    }
    let val = serde_json::from_str::<Value>(raw).ok()?;
    if !val.is_object() {
        return None;
    }
    let mut ov = serde_json::from_value::<ConfigOverride>(val).ok()?;
    ov.normalize();
    Some(ov)
}

#[cfg(test)]
fn parse_config_str(raw: &str) -> ProjectConfig {
    let mut cfg = ProjectConfig::default();
    if let Some(ov) = parse_override_str(raw) {
        ov.apply_to(&mut cfg);
    }
    cfg
}

fn read_override_file(path: &Path) -> OverrideReadOutcome {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return OverrideReadOutcome::Missing,
        Err(_) => return OverrideReadOutcome::Invalid,
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(_) => return OverrideReadOutcome::Invalid,
    };
    // Guard against directories, FIFOs, or unexpectedly huge files hanging hooks.
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return OverrideReadOutcome::Invalid;
    }
    let mut raw = String::new();
    if file.read_to_string(&mut raw).is_err() {
        return OverrideReadOutcome::Invalid;
    }
    match parse_override_str(&raw) {
        Some(ov) => OverrideReadOutcome::Valid(ov),
        None => OverrideReadOutcome::Invalid,
    }
}

fn read_override_file_strict(path: &Path) -> io::Result<ConfigOverride> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ConfigOverride::default()),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("config path is not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "config exceeds {} bytes: {}",
                MAX_CONFIG_BYTES,
                path.display()
            ),
        ));
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    if raw.trim().is_empty() {
        return Ok(ConfigOverride::default());
    }
    let val = serde_json::from_str::<Value>(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt config {}: {}", path.display(), e),
        )
    })?;
    if !val.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("config root must be a JSON object: {}", path.display()),
        ));
    }
    let mut ov = serde_json::from_value::<ConfigOverride>(val).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid config fields in {}: {}", path.display(), e),
        )
    })?;
    ov.normalize();
    Ok(ov)
}

/// Persist updates to the global (or explicit) `config.json` atomically under lock.
/// Refuses to overwrite corrupt, non-object, or oversized existing configs.
pub fn save_global_config_override(
    path_override: Option<&Path>,
    update: impl FnOnce(&mut ConfigOverride),
) -> io::Result<(PathBuf, ConfigOverride)> {
    let path = path_override
        .map(Path::to_path_buf)
        .unwrap_or_else(resolve_global_config_path);
    let _lock = acquire_lock(&path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "config lock busy"))?;
    let mut ov = read_override_file_strict(&path)?;
    update(&mut ov);
    ov.normalize();
    atomic_write_json(&path, &ov)?;
    Ok((path, ov))
}

fn resolve_start_dir(workspace_paths: &[String], cwd: Option<&str>) -> Option<PathBuf> {
    let candidate = workspace_paths
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .or_else(|| cwd.map(str::trim).filter(|s| !s.is_empty()))?;
    let path = PathBuf::from(candidate);
    if path.is_file() {
        path.parent().map(Path::to_path_buf)
    } else {
        Some(path)
    }
}

/// Load merged project config: defaults -> global `config.json` -> nearest `.agentworkflow.json`.
/// If the nearest `.agentworkflow.json` is corrupt/invalid, fails open to global+defaults
/// without falling through to outer directories.
pub fn load_project_config_with_global_path(
    workspace_paths: &[String],
    cwd: Option<&str>,
    global_path: Option<&Path>,
) -> ProjectConfig {
    let mut cfg = ProjectConfig::default();
    if let Some(gp) = global_path {
        if let OverrideReadOutcome::Valid(global_ov) = read_override_file(gp) {
            global_ov.apply_to(&mut cfg);
        }
    }
    let Some(mut dir) = resolve_start_dir(workspace_paths, cwd) else {
        return cfg;
    };
    loop {
        let cfg_path = dir.join(PROJECT_CONFIG_FILE);
        match read_override_file(&cfg_path) {
            OverrideReadOutcome::Valid(project_ov) => {
                project_ov.apply_to(&mut cfg);
                return cfg;
            }
            OverrideReadOutcome::Invalid => {
                // Fail open to global+default without falling through to outer directories.
                return cfg;
            }
            OverrideReadOutcome::Missing => {}
        }
        // Handle both `.git/` directories and `.git` worktree/submodule files.
        if fs::symlink_metadata(dir.join(".git")).is_ok() {
            break;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => break,
        }
    }
    cfg
}

/// Walk up from the first non-empty workspace path (or `cwd`) looking for
/// `.agentworkflow.json`, layering over global `config.json` and stopping at the
/// `.git` root (after checking that directory) or filesystem root.
pub fn load_project_config(workspace_paths: &[String], cwd: Option<&str>) -> ProjectConfig {
    #[cfg(test)]
    {
        load_project_config_with_global_path(workspace_paths, cwd, None)
    }
    #[cfg(not(test))]
    {
        let global_path = resolve_global_config_path();
        load_project_config_with_global_path(workspace_paths, cwd, Some(&global_path))
    }
}

/// Normalize path separators (`\` -> `/`), collapse duplicate `/`, and strip `./` segments.
/// Preserves a leading `/` (for absolute paths) and trailing `/` (for directory prefixes).
fn normalize_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let is_abs = replaced.starts_with('/');
    let is_dir = replaced.ends_with('/');
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    let mut out = String::new();
    if is_abs {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if is_dir && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn path_basename(norm_path: &str) -> &str {
    let trimmed = norm_path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// Iterative O(N+M) typical / zero-recursion Unicode-safe `*` glob matcher.
fn glob_match_chars(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat_chars: Vec<char> = pattern.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    glob_match_chars(&pat_chars, &text_chars)
}

fn match_relative_glob(pattern: &str, norm_path: &str) -> bool {
    let mut candidates = vec![pattern];
    let mut cur = pattern;
    while let Some(rest) = cur.strip_prefix("**/") {
        candidates.push(rest);
        cur = rest;
    }

    for pat in candidates {
        if glob_matches(pat, norm_path) {
            return true;
        }
        if !pat.contains('/') {
            if glob_matches(pat, path_basename(norm_path)) {
                return true;
            }
            continue;
        }
        for (idx, ch) in norm_path.char_indices() {
            if ch == '/' {
                let suffix = &norm_path[idx + ch.len_utf8()..];
                if !suffix.is_empty() && glob_matches(pat, suffix) {
                    return true;
                }
            }
        }
    }
    false
}

fn path_matches_pattern(norm_path: &str, raw_pattern: &str) -> bool {
    let pat = normalize_path(raw_pattern);
    if pat.is_empty() || pat == "/" {
        return false;
    }
    if pat.contains('*') {
        if !pat.contains('/') {
            return glob_matches(&pat, path_basename(norm_path));
        }
        if pat.starts_with('/') {
            return glob_matches(&pat, norm_path);
        }
        return match_relative_glob(&pat, norm_path);
    }
    if pat.ends_with('/') {
        if pat.starts_with('/') {
            return norm_path.starts_with(&pat);
        }
        return norm_path.starts_with(&pat) || norm_path.contains(&format!("/{}", pat));
    }
    if pat.starts_with('.') && !pat.contains('/') {
        return !norm_path.ends_with('/') && norm_path.ends_with(&pat);
    }
    if pat.contains('/') {
        if pat.starts_with('/') {
            return norm_path == pat;
        }
        return norm_path == pat || norm_path.ends_with(&format!("/{}", pat));
    }
    path_basename(norm_path) == pat
}

use crate::hooks::final_clause_verification_segments;

fn tokenize_command(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut had_quote = false;

    for ch in input.chars() {
        if escaped {
            buf.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            had_quote = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            had_quote = true;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if !buf.is_empty() || had_quote {
                tokens.push(std::mem::take(&mut buf));
                had_quote = false;
            }
            continue;
        }
        buf.push(ch);
    }
    if !buf.is_empty() || had_quote {
        tokens.push(buf);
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

fn is_wrapper_cmd(tok: &str) -> bool {
    matches!(cmd_basename(tok).as_str(), "env" | "command" | "exec")
}

fn strip_leading_env_and_wrappers(tokens: &[String]) -> &[String] {
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if is_env_assignment(tok) || is_wrapper_cmd(tok) {
            idx += 1;
            continue;
        }
        break;
    }
    &tokens[idx..]
}

fn is_non_execution_flag(tok: &str) -> bool {
    if matches!(tok, "-h" | "-V") {
        return true;
    }
    let lower = tok.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "--help"
            | "--version"
            | "--dry-run"
            | "--no-run"
            | "--collect-only"
            | "--co"
            | "--list"
            | "--list-tests"
            | "--listtests"
            | "--show-config"
            | "--showconfig"
            | "--print-config"
    )
}

fn pattern_explicitly_allows_flag(pattern_tokens: &[String], tok: &str) -> bool {
    if tok.starts_with("--") {
        pattern_tokens.iter().any(|p| p.eq_ignore_ascii_case(tok))
    } else {
        pattern_tokens.iter().any(|p| p == tok)
    }
}

fn segment_matches_pattern(segment_tokens: &[String], pattern_tokens: &[String]) -> bool {
    if pattern_tokens.is_empty() || segment_tokens.is_empty() {
        return false;
    }
    let pat_has_prefix =
        is_env_assignment(&pattern_tokens[0]) || is_wrapper_cmd(&pattern_tokens[0]);
    let seg = if pat_has_prefix {
        segment_tokens
    } else {
        strip_leading_env_and_wrappers(segment_tokens)
    };
    if seg.len() < pattern_tokens.len() {
        return false;
    }

    let first_matches = if pat_has_prefix {
        seg[0] == pattern_tokens[0]
    } else if pattern_tokens[0].contains('/') {
        let norm_pat = normalize_path(&pattern_tokens[0]);
        let norm_seg = normalize_path(&seg[0]);
        norm_seg == norm_pat
    } else {
        cmd_basename(&seg[0]) == pattern_tokens[0].to_ascii_lowercase()
    };
    if !first_matches {
        return false;
    }
    if !seg[1..pattern_tokens.len()]
        .iter()
        .zip(pattern_tokens[1..].iter())
        .all(|(s, p)| s == p)
    {
        return false;
    }
    !seg[pattern_tokens.len()..]
        .iter()
        .any(|tok| is_non_execution_flag(tok) && !pattern_explicitly_allows_flag(pattern_tokens, tok))
}

impl ProjectConfig {
    /// Returns whether milestone enforcement is active (`Some(v)` overrides; `None` auto-enforces
    /// whenever the repository has open milestones in `_milestones_cache.json`).
    pub fn effective_require_milestone(&self, has_cached_open_milestones: bool) -> bool {
        self.require_milestone.unwrap_or(has_cached_open_milestones)
    }

    /// Returns the effective milestone cache TTL in seconds (`DEFAULT_MILESTONE_CACHE_TTL_SECS`
    /// when unset or zero).
    pub fn effective_milestone_cache_ttl_secs(&self) -> u64 {
        self.milestone_cache_ttl_secs
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_MILESTONE_CACHE_TTL_SECS)
    }

    /// Returns the effective GitHub work cache TTL in seconds (`DEFAULT_WORK_CACHE_TTL_SECS`
    /// when unset or zero).
    pub fn effective_work_cache_ttl_secs(&self) -> u64 {
        self.work_cache_ttl_secs
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_WORK_CACHE_TTL_SECS)
    }

    /// Returns the effective context-rot step threshold (`None` when unset => `Some(40)`,
    /// `Some(0)` => `None` disabled, `Some(n)` => `Some(n)`).
    pub fn effective_context_rot_steps(&self) -> Option<usize> {
        match self.context_rot_step_threshold {
            None => Some(DEFAULT_CONTEXT_ROT_STEPS),
            Some(0) => None,
            Some(n) => Some(n),
        }
    }

    /// Returns the effective context-rot byte threshold (`None` when unset => `Some(512 KiB)`,
    /// `Some(0)` => `None` disabled, `Some(n)` => `Some(n)`).
    pub fn effective_context_rot_bytes(&self) -> Option<u64> {
        match self.context_rot_bytes_threshold {
            None => Some(DEFAULT_CONTEXT_ROT_BYTES),
            Some(0) => None,
            Some(n) => Some(n),
        }
    }

    /// Returns `true` if `path` matches any configured entry in `ignore_dirty_paths`
    /// (normalized directory prefix like `"docs/"`, extension/suffix like `".md"`,
    /// exact basename like `"CHANGELOG.md"`, relative subpath, or simple `*` glob).
    pub fn is_path_ignored(&self, path: &str) -> bool {
        if self.ignore_dirty_paths.is_empty() {
            return false;
        }
        let norm_path = normalize_path(path);
        if norm_path.is_empty() {
            return false;
        }
        self.ignore_dirty_paths
            .iter()
            .any(|pattern| path_matches_pattern(&norm_path, pattern))
    }

    /// Returns `true` if `cmd`'s final `;`/`\n` clause consists solely of safe
    /// `&&`-chained segments (allowing `|` only when `set -o pipefail` is active;
    /// rejecting `||`, unguarded `|`, background `&` except redirections like
    /// `2>&1`/`&>`, and `!` negation) and at least one segment matches an entry
    /// in `extra_verify_commands` on token boundaries.
    pub fn matches_extra_verify_command(&self, cmd: &str) -> bool {
        if self.extra_verify_commands.is_empty() || cmd.trim().is_empty() {
            return false;
        }
        let Some(segments) = final_clause_verification_segments(cmd) else {
            return false;
        };
        let parsed_patterns: Vec<Vec<String>> = self
            .extra_verify_commands
            .iter()
            .map(|p| tokenize_command(p.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        if parsed_patterns.is_empty() {
            return false;
        }
        for seg in segments {
            let seg_tokens = tokenize_command(&seg);
            if parsed_patterns
                .iter()
                .any(|pat| segment_matches_pattern(&seg_tokens, pat))
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = env::temp_dir().join(format!(
                "agentwf-config-{}-{}-{}-{}",
                label,
                std::process::id(),
                nanos,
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
    fn load_walks_up_and_stops_at_git_root() {
        let td = TestDir::new("walk");
        let outer_cfg = td.0.join(PROJECT_CONFIG_FILE);
        fs::write(&outer_cfg, r#"{"disabled": true}"#).unwrap();

        let repo = td.0.join("repo");
        let nested = repo.join("src").join("deep");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();

        // Must stop at repo/.git and NOT load outer_cfg above it.
        let cfg = load_project_config(&[nested.to_string_lossy().into_owned()], None);
        assert_eq!(cfg, ProjectConfig::default());

        // Config at .git root itself IS loaded.
        fs::write(
            repo.join(PROJECT_CONFIG_FILE),
            r#"{
                "disabled": false,
                "max_continuations": 5,
                "extra_verify_commands": ["  just test  ", ""],
                "ignore_dirty_paths": ["docs/", "  *.snap "],
                "require_peer_review": true,
                "require_pr_merged": true
            }"#,
        )
        .unwrap();
        let cfg = load_project_config(&[nested.to_string_lossy().into_owned()], None);
        assert_eq!(cfg.max_continuations, Some(5));
        assert_eq!(cfg.extra_verify_commands, vec!["just test"]);
        assert_eq!(cfg.ignore_dirty_paths, vec!["docs/", "*.snap"]);
        assert!(cfg.require_peer_review);
        assert!(cfg.require_pr_merged);

        // Nearest override in nested directory takes precedence over repo root.
        fs::write(
            nested.join(PROJECT_CONFIG_FILE),
            r#"{"max_continuations": 2}"#,
        )
        .unwrap();
        let nested_cfg = load_project_config(&["".to_string()], Some(&nested.to_string_lossy()));
        assert_eq!(nested_cfg.max_continuations, Some(2));
        assert!(!nested_cfg.require_peer_review);
    }

    #[test]
    fn load_stops_at_git_file_worktree_and_accepts_file_start_path() {
        let td = TestDir::new("worktree");
        fs::write(td.0.join(PROJECT_CONFIG_FILE), r#"{"disabled": true}"#).unwrap();

        let wt = td.0.join("wt");
        let sub = wt.join("src");
        fs::create_dir_all(&sub).unwrap();
        fs::write(wt.join(".git"), "gitdir: /some/other/place\n").unwrap();
        let file = sub.join("lib.rs");
        fs::write(&file, "").unwrap();

        let cfg = load_project_config(&[file.to_string_lossy().into_owned()], None);
        assert_eq!(cfg, ProjectConfig::default());
    }

    #[test]
    fn load_fails_open_on_missing_malformed_non_object_and_zero_max_continuations() {
        let td = TestDir::new("fail-open");
        assert_eq!(
            load_project_config(&[], None),
            ProjectConfig::default()
        );
        assert_eq!(
            load_project_config(&[td.0.to_string_lossy().into_owned()], None),
            ProjectConfig::default()
        );

        let cfg_path = td.0.join(PROJECT_CONFIG_FILE);
        for raw in ["", "   ", "{bad json", "[1, 2]", "\"str\"", "123", "null", "true"] {
            fs::write(&cfg_path, raw).unwrap();
            assert_eq!(
                load_project_config(&[td.0.to_string_lossy().into_owned()], None),
                ProjectConfig::default(),
                "input should fail open: {:?}",
                raw
            );
        }

        // Nearest corrupt config must NOT fall through to parent config.
        let child = td.0.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(&cfg_path, r#"{"disabled": true}"#).unwrap();
        fs::write(child.join(PROJECT_CONFIG_FILE), "{corrupt").unwrap();
        assert_eq!(
            load_project_config(&[child.to_string_lossy().into_owned()], None),
            ProjectConfig::default()
        );

        // max_continuations: 0 must be normalized to None.
        fs::write(
            &cfg_path,
            r#"{"max_continuations": 0, "require_peer_review": true}"#,
        )
        .unwrap();
        let cfg = load_project_config(&[td.0.to_string_lossy().into_owned()], None);
        assert_eq!(cfg.max_continuations, None);
        assert!(cfg.require_peer_review);

        // Wrong field type fails open to default.
        fs::write(&cfg_path, r#"{"max_continuations": "three"}"#).unwrap();
        assert_eq!(
            load_project_config(&[td.0.to_string_lossy().into_owned()], None),
            ProjectConfig::default()
        );

        // Directory in place of config file fails open.
        let dir_case = td.0.join("dir-case");
        fs::create_dir_all(dir_case.join(PROJECT_CONFIG_FILE)).unwrap();
        assert_eq!(
            load_project_config(&[dir_case.to_string_lossy().into_owned()], None),
            ProjectConfig::default()
        );

        // Oversized config file fails open.
        let big_case = td.0.join("big-case");
        fs::create_dir_all(&big_case).unwrap();
        fs::write(
            big_case.join(PROJECT_CONFIG_FILE),
            " ".repeat(MAX_CONFIG_BYTES as usize + 1),
        )
        .unwrap();
        assert_eq!(
            load_project_config(&[big_case.to_string_lossy().into_owned()], None),
            ProjectConfig::default()
        );
    }

    #[test]
    fn is_path_ignored_covers_prefix_suffix_basename_subpath_and_globs() {
        let cfg = ProjectConfig {
            ignore_dirty_paths: vec![
                "docs/".to_string(),
                "/abs/skip/".to_string(),
                ".md".to_string(),
                "CHANGELOG.md".to_string(),
                "Makefile".to_string(),
                "src/gen/out.rs".to_string(),
                "*.snap".to_string(),
                "temp*".to_string(),
                "fixtures/*.json".to_string(),
                "**/generated/*.rs".to_string(),
                "문서/".to_string(),
                "*.한글".to_string(),
                "   ".to_string(),
            ],
            ..ProjectConfig::default()
        };

        // Directory prefix
        assert!(cfg.is_path_ignored("docs/guide.txt"));
        assert!(cfg.is_path_ignored("./docs/sub/guide.txt"));
        assert!(cfg.is_path_ignored("/home/user/repo/docs/guide.txt"));
        assert!(cfg.is_path_ignored("C:\\repo\\docs\\guide.txt"));
        assert!(!cfg.is_path_ignored("/home/user/repo/my-docs/guide.txt"));
        assert!(cfg.is_path_ignored("/abs/skip/file.rs"));
        assert!(!cfg.is_path_ignored("/repo/abs/skip/file.rs"));

        // Extension / suffix
        assert!(cfg.is_path_ignored("README.md"));
        assert!(cfg.is_path_ignored("/repo/notes/plan.md"));
        assert!(!cfg.is_path_ignored("/repo/notes/plan.mdx"));
        assert!(!cfg.is_path_ignored("/repo/notes.md/"));

        // Exact basename
        assert!(cfg.is_path_ignored("CHANGELOG.md"));
        assert!(cfg.is_path_ignored("/repo/Makefile"));
        assert!(cfg.is_path_ignored("sub/Makefile"));
        assert!(!cfg.is_path_ignored("/repo/Makefile.bak"));
        assert!(!cfg.is_path_ignored("/repo/MyMakefile"));

        // Relative subpath
        assert!(cfg.is_path_ignored("src/gen/out.rs"));
        assert!(cfg.is_path_ignored("/repo/src/gen/out.rs"));
        assert!(!cfg.is_path_ignored("/repo/xsrc/gen/out.rs"));

        // Globs (slashless match basename; slash patterns match normalized path/suffix)
        assert!(cfg.is_path_ignored("/repo/tests/foo.snap"));
        assert!(!cfg.is_path_ignored("/repo/tests/foo.rs"));
        assert!(cfg.is_path_ignored("/repo/temp_file.txt"));
        assert!(!cfg.is_path_ignored("/tmp/tempdir/main.rs"));
        assert!(cfg.is_path_ignored("fixtures/a.json"));
        assert!(cfg.is_path_ignored("/repo/tests/fixtures/nested/a.json"));
        assert!(!cfg.is_path_ignored("/repo/my-fixtures/a.json"));
        assert!(cfg.is_path_ignored("generated/types.rs"));
        assert!(cfg.is_path_ignored("/repo/pkg/generated/types.rs"));
        assert!(!cfg.is_path_ignored("/repo/pkg/generated/types.ts"));

        // Unicode / Korean
        assert!(cfg.is_path_ignored("/repo/문서/설계.txt"));
        assert!(cfg.is_path_ignored("/repo/파일.한글"));
        assert!(!cfg.is_path_ignored(""));
        assert!(!cfg.is_path_ignored("   "));
        assert!(!ProjectConfig::default().is_path_ignored("docs/a.md"));
    }

    #[test]
    fn matches_extra_verify_command_enforces_security_invariants() {
        let cfg = ProjectConfig {
            extra_verify_commands: vec![
                "just test".to_string(),
                "./scripts/verify.sh".to_string(),
                "CI=1 make e2e".to_string(),
            ],
            ..ProjectConfig::default()
        };

        // Valid matches
        assert!(cfg.matches_extra_verify_command("just test"));
        assert!(cfg.matches_extra_verify_command("just test --release"));
        assert!(cfg.matches_extra_verify_command("FOO=bar env just test 2>&1"));
        assert!(cfg.matches_extra_verify_command("just test &>/dev/null"));
        assert!(cfg.matches_extra_verify_command("echo start; cd repo && just test 2>&1"));
        assert!(cfg.matches_extra_verify_command("echo start\njust test"));
        assert!(cfg.matches_extra_verify_command("echo \"a | b\" && just test"));
        assert!(cfg.matches_extra_verify_command("echo 'a & b' && just test"));
        assert!(cfg.matches_extra_verify_command("/usr/local/bin/just test"));
        assert!(cfg.matches_extra_verify_command("./scripts/verify.sh --fast"));
        assert!(cfg.matches_extra_verify_command("scripts/verify.sh"));
        assert!(cfg.matches_extra_verify_command("CI=1 make e2e"));
        assert!(cfg.matches_extra_verify_command("just test;"));
        assert!(cfg.matches_extra_verify_command("true # comment\njust test"));
        assert!(cfg.matches_extra_verify_command("echo \"#;\" && just test"));

        // Security rejections (must match src/hooks.rs invariants)
        for rejected in [
            "true || just test",
            "just test || true",
            "just test | cat",
            "just test | tee out.log",
            "just test &",
            "just test & echo hi",
            "just test 2>&1 &",
            "! just test",
            "cd repo && ! just test",
            "just test; echo done",
            "just test\necho done",
            "echo \"just test\"",
            "true # ; just test",
            "just test && # comment",
            "just test-unit",
            "just testing",
            "/tmp/evil/verify.sh",
            "make e2e",
            "",
            "   ",
        ] {
            assert!(
                !cfg.matches_extra_verify_command(rejected),
                "command must NOT match: {}",
                rejected
            );
        }

        assert!(!ProjectConfig::default().matches_extra_verify_command("just test"));
        assert!(cfg.matches_extra_verify_command("set -o pipefail; just test 2>&1 | tail -5"));
        assert!(cfg.matches_extra_verify_command("set -euo pipefail && just test | head -n 5"));
        assert!(!cfg.matches_extra_verify_command("set -o pipefail; set +o pipefail; just test | tail -5"));
    }

    #[test]
    fn matches_extra_verify_command_rejects_non_execution_flags_preserving_case() {
        let cfg = ProjectConfig {
            extra_verify_commands: vec![
                "just test".to_string(),
                "./scripts/verify.sh".to_string(),
                "./scripts/check.sh --dry-run".to_string(),
            ],
            ..ProjectConfig::default()
        };

        for rejected in [
            "just test --help",
            "just test -h",
            "just test --version",
            "just test -V",
            "just test --dry-run",
            "just test --release --dry-run",
            "just test -- --help",
            "./scripts/verify.sh -V",
            "./scripts/verify.sh --help",
            "./scripts/check.sh --dry-run --help",
        ] {
            assert!(
                !cfg.matches_extra_verify_command(rejected),
                "non-execution flag must be rejected: {}",
                rejected
            );
        }

        for accepted in [
            "just test -v",
            "just test --verbose",
            "just test --release -v",
            "./scripts/verify.sh -v --verbose",
            "./scripts/check.sh --dry-run",
            "./scripts/check.sh --dry-run -v",
        ] {
            assert!(
                cfg.matches_extra_verify_command(accepted),
                "execution flag should be accepted: {}",
                accepted
            );
        }
    }

    #[test]
    fn new_project_config_fields_default_and_override() {
        let def = ProjectConfig::default();
        assert!(!def.require_issue_link);
        assert!(def.inject_github_templates);
        assert!(!def.check_comment_slop);
        assert!(!def.disable_quality_guard);
        assert!(!def.require_swarm_verifier);

        let omitted = parse_config_str(r#"{"require_issue_link": true}"#);
        assert!(omitted.require_issue_link);
        assert!(omitted.inject_github_templates);
        assert!(!omitted.check_comment_slop);
        assert!(!omitted.disable_quality_guard);
        assert!(!omitted.require_swarm_verifier);

        let overridden = parse_config_str(
            r#"{"inject_github_templates": false, "check_comment_slop": true, "disable_quality_guard": true, "require_swarm_verifier": true}"#,
        );
        assert!(!overridden.inject_github_templates);
        assert!(overridden.check_comment_slop);
        assert!(overridden.disable_quality_guard);
        assert!(overridden.require_swarm_verifier);
    }

    #[test]
    fn project_config_routing_override_and_backward_compat() {
        let omitted = parse_config_str(r#"{"require_peer_review": true}"#);
        assert!(omitted.routing.is_empty());

        let configured = parse_config_str(
            r#"{
                "routing": {
                    "mode": " DeepSeek ",
                    "deepseek_enabled": true,
                    "deepseek_driver": " OpenCode ",
                    "deepseek_models": { "deep": "  opencode-go/deepseek-v4-pro  " },
                    "category_providers": { "visual": "gemini", "ops": "invalid" },
                    "cross_review": " legacy-review ",
                    "review_driver": " OpenCode ",
                    "review_provider_instance": " opencode-main ",
                    "review_model": "  opencode/legacy-review-model  ",
                    "cache_ttl_secs": 0
                }
            }"#,
        );
        assert_eq!(configured.routing.mode.as_deref(), Some("deepseek"));
        assert_eq!(configured.routing.deepseek_enabled, Some(true));
        assert_eq!(
            configured.routing.deepseek_driver.as_deref(),
            Some("opencode")
        );
        assert_eq!(
            configured.routing.deepseek_models.deep.as_deref(),
            Some("opencode-go/deepseek-v4-pro")
        );
        assert_eq!(
            configured.routing.category_providers.visual.as_deref(),
            Some("gemini")
        );
        assert_eq!(configured.routing.category_providers.ops, None);
        assert_eq!(configured.routing.cache_ttl_secs, None);
    }

    #[test]
    fn milestone_project_config_fields_default_override_and_normalize() {
        let def = ProjectConfig::default();
        assert_eq!(def.require_milestone, None);
        assert!(!def.effective_require_milestone(false));
        assert!(def.effective_require_milestone(true));
        assert!(def.inject_github_milestones);
        assert!(def.milestone_exclude_issues.is_empty());

        // Backward compatibility when omitted (`None` = auto).
        let omitted = parse_config_str(r#"{"require_issue_link": true}"#);
        assert_eq!(omitted.require_milestone, None);
        assert!(!omitted.effective_require_milestone(false));
        assert!(omitted.effective_require_milestone(true));
        assert!(omitted.inject_github_milestones);
        assert!(omitted.milestone_exclude_issues.is_empty());

        // Explicit `null` also keeps `None` (auto).
        let explicit_null = parse_config_str(r#"{"require_milestone": null}"#);
        assert_eq!(explicit_null.require_milestone, None);
        assert!(explicit_null.effective_require_milestone(true));

        // Explicit `false` disables auto-enforcement even with cached open milestones.
        let disabled_ms = parse_config_str(r#"{"require_milestone": false}"#);
        assert_eq!(disabled_ms.require_milestone, Some(false));
        assert!(!disabled_ms.effective_require_milestone(false));
        assert!(!disabled_ms.effective_require_milestone(true));

        // Explicit overrides + dedup/sort/positive-filter normalization.
        let configured = parse_config_str(
            r#"{
                "require_milestone": true,
                "inject_github_milestones": false,
                "milestone_exclude_issues": [12, 0, 5, 12, 3, 0]
            }"#,
        );
        assert_eq!(configured.require_milestone, Some(true));
        assert!(configured.effective_require_milestone(false));
        assert!(configured.effective_require_milestone(true));
        assert!(!configured.inject_github_milestones);
        assert_eq!(configured.milestone_exclude_issues, vec![3, 5, 12]);

        // Invalid element type fails open cleanly.
        let invalid = parse_config_str(r#"{"milestone_exclude_issues": ["bad"]}"#);
        assert_eq!(invalid, ProjectConfig::default());
    }

    #[test]
    fn milestone_exclude_labels_and_cache_ttl_default_override_and_normalize() {
        let def = ProjectConfig::default();
        assert_eq!(
            def.milestone_exclude_labels,
            vec![
                "improvement-loop-ledger".to_string(),
                "improvement-loop-state".to_string(),
            ]
        );
        assert_eq!(def.milestone_cache_ttl_secs, None);
        assert_eq!(
            def.effective_milestone_cache_ttl_secs(),
            DEFAULT_MILESTONE_CACHE_TTL_SECS
        );
        assert_eq!(DEFAULT_MILESTONE_CACHE_TTL_SECS, 21_600);

        // Omitted fields keep defaults.
        let omitted = parse_config_str(r#"{"require_milestone": true}"#);
        assert_eq!(
            omitted.milestone_exclude_labels,
            def.milestone_exclude_labels
        );
        assert_eq!(omitted.milestone_cache_ttl_secs, None);
        assert_eq!(omitted.effective_milestone_cache_ttl_secs(), 21_600);

        // Explicit empty array overrides default exclude labels.
        let empty_labels = parse_config_str(r#"{"milestone_exclude_labels": []}"#);
        assert!(empty_labels.milestone_exclude_labels.is_empty());

        // Custom labels are trimmed, lowercased, filtered, sorted, and deduped;
        // cache TTL 0 normalizes to None (falling back to 21600).
        let normalized = parse_config_str(
            r#"{
                "milestone_exclude_labels": ["  Custom-Label ", "", "alpha", "ALPHA", "   "],
                "milestone_cache_ttl_secs": 0
            }"#,
        );
        assert_eq!(
            normalized.milestone_exclude_labels,
            vec!["alpha".to_string(), "custom-label".to_string()]
        );
        assert_eq!(normalized.milestone_cache_ttl_secs, None);
        assert_eq!(normalized.effective_milestone_cache_ttl_secs(), 21_600);

        // Positive custom TTL is preserved.
        let custom_ttl = parse_config_str(r#"{"milestone_cache_ttl_secs": 3600}"#);
        assert_eq!(custom_ttl.milestone_cache_ttl_secs, Some(3600));
        assert_eq!(custom_ttl.effective_milestone_cache_ttl_secs(), 3600);
    }

    #[test]
    fn duplicate_work_config_fields_default_override_and_normalize() {
        let def = ProjectConfig::default();
        assert!(def.check_github_duplicates);
        assert_eq!(def.require_no_duplicates, None);
        assert_eq!(def.work_cache_ttl_secs, None);
        assert_eq!(DEFAULT_WORK_CACHE_TTL_SECS, 3_600);
        assert_eq!(def.effective_work_cache_ttl_secs(), 3_600);

        // Omitted fields preserve defaults (`check_github_duplicates: true`, `require_no_duplicates: None`).
        let omitted = parse_config_str(r#"{"require_issue_link": true}"#);
        assert!(omitted.check_github_duplicates);
        assert_eq!(omitted.require_no_duplicates, None);
        assert_eq!(omitted.work_cache_ttl_secs, None);
        assert_eq!(omitted.effective_work_cache_ttl_secs(), 3_600);

        // Explicit `null` keeps `None` (auto-enforce hard collisions when cache exists).
        let explicit_null = parse_config_str(r#"{"require_no_duplicates": null}"#);
        assert_eq!(explicit_null.require_no_duplicates, None);

        // Explicit `Some(true)` (strict >=0.60) and `Some(false)` (opt-out) + `0` TTL normalization.
        let strict = parse_config_str(
            r#"{
                "check_github_duplicates": false,
                "require_no_duplicates": true,
                "work_cache_ttl_secs": 0
            }"#,
        );
        assert!(!strict.check_github_duplicates);
        assert_eq!(strict.require_no_duplicates, Some(true));
        assert_eq!(strict.work_cache_ttl_secs, None);
        assert_eq!(strict.effective_work_cache_ttl_secs(), 3_600);

        let opt_out = parse_config_str(
            r#"{
                "require_no_duplicates": false,
                "work_cache_ttl_secs": 900
            }"#,
        );
        assert!(opt_out.check_github_duplicates);
        assert_eq!(opt_out.require_no_duplicates, Some(false));
        assert_eq!(opt_out.work_cache_ttl_secs, Some(900));
        assert_eq!(opt_out.effective_work_cache_ttl_secs(), 900);

        // Invalid types fail open cleanly.
        let invalid = parse_config_str(r#"{"work_cache_ttl_secs": "fast"}"#);
        assert_eq!(invalid, ProjectConfig::default());
    }

    #[test]
    fn extra_verify_command_rejects_case_insensitive_non_exec_flags() {
        let cfg = parse_config_str(
            r#"{"extra_verify_commands": ["just test", "pytest", "cargo test"]}"#,
        );
        for blocked in [
            "just test --list",
            "just test --HELP",
            "just test --Version",
            "pytest --collect-only",
            "pytest --CO",
            "cargo test --no-run",
            "just test --listTests",
            "just test --show-config",
            "just test --print-config",
            "pytest -V",
            "pytest -h",
        ] {
            assert!(
                !cfg.matches_extra_verify_command(blocked),
                "should block non-exec extra verify command: {}",
                blocked
            );
        }
        assert!(cfg.matches_extra_verify_command("pytest -v"));
        assert!(cfg.matches_extra_verify_command("just test --verbose"));
    }

    #[test]
    fn context_rot_and_wave1_guard_fields_default_and_override() {
        let def = ProjectConfig::default();
        assert!(def.pre_tool_guards);
        assert!(def.inject_workspace_context);
        assert!(def.auto_promote_on_edit);
        assert_eq!(def.context_rot_step_threshold, None);
        assert_eq!(def.context_rot_bytes_threshold, None);
        assert_eq!(def.effective_context_rot_steps(), Some(DEFAULT_CONTEXT_ROT_STEPS));
        assert_eq!(def.effective_context_rot_bytes(), Some(DEFAULT_CONTEXT_ROT_BYTES));

        let disabled = parse_config_str(
            r#"{
                "pre_tool_guards": false,
                "inject_workspace_context": false,
                "auto_promote_on_edit": false,
                "context_rot_step_threshold": 0,
                "context_rot_bytes_threshold": 0
            }"#,
        );
        assert!(!disabled.pre_tool_guards);
        assert!(!disabled.inject_workspace_context);
        assert!(!disabled.auto_promote_on_edit);
        assert_eq!(disabled.effective_context_rot_steps(), None);
        assert_eq!(disabled.effective_context_rot_bytes(), None);

        let custom = parse_config_str(
            r#"{"context_rot_step_threshold": 25, "context_rot_bytes_threshold": 102400}"#,
        );
        assert_eq!(custom.effective_context_rot_steps(), Some(25));
        assert_eq!(custom.effective_context_rot_bytes(), Some(102_400));
    }

    #[test]
    fn global_and_project_config_layering_and_strict_save() {
        assert_eq!(
            resolve_global_config_path_from(
                Some("/tmp/explicit.json"),
                Some("/tmp/xdg"),
                Some("/tmp/home")
            ),
            PathBuf::from("/tmp/explicit.json")
        );
        assert_eq!(
            resolve_global_config_path_from(None, Some("/tmp/xdg"), Some("/tmp/home")),
            PathBuf::from("/tmp/xdg/agentworkflow/config.json")
        );
        assert_eq!(
            resolve_global_config_path_from(None, Some("relative/xdg"), Some("/tmp/home")),
            PathBuf::from("/tmp/home/.config/agentworkflow/config.json")
        );

        let td = TestDir::new("global-layer");
        let global_path = td.0.join("global").join("config.json");
        let repo = td.0.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();

        let (saved_path, saved_ov) = save_global_config_override(Some(&global_path), |ov| {
            ov.max_continuations = Some(5);
            ov.require_peer_review = Some(true);
            ov.pre_tool_guards = Some(false);
            ov.routing.mode = Some("hybrid".to_string());
        })
        .unwrap();
        assert_eq!(saved_path, global_path);
        assert_eq!(saved_ov.max_continuations, Some(5));

        // Project overrides only a subset; global settings remain active.
        fs::write(
            repo.join(PROJECT_CONFIG_FILE),
            r#"{"require_issue_link": true, "pre_tool_guards": true, "routing": {"deepseek_enabled": false}}"#,
        )
        .unwrap();
        let merged = load_project_config_with_global_path(
            &[sub.to_string_lossy().into_owned()],
            None,
            Some(&global_path),
        );
        assert_eq!(merged.max_continuations, Some(5));
        assert!(merged.require_peer_review);
        assert!(merged.require_issue_link);
        assert!(merged.pre_tool_guards);
        assert_eq!(merged.routing.mode.as_deref(), Some("hybrid"));
        assert_eq!(merged.routing.deepseek_enabled, Some(false));

        // Corrupt nearest .agentworkflow.json fails open to global+default without falling through to repo root!
        fs::write(sub.join(PROJECT_CONFIG_FILE), "{corrupt").unwrap();
        let corrupt_sub = load_project_config_with_global_path(
            &[sub.to_string_lossy().into_owned()],
            None,
            Some(&global_path),
        );
        assert_eq!(corrupt_sub.max_continuations, Some(5));
        assert!(corrupt_sub.require_peer_review);
        assert!(!corrupt_sub.pre_tool_guards);
        assert!(!corrupt_sub.require_issue_link);

        // Strict save refuses to clobber corrupt global config.
        let corrupt_global = td.0.join("corrupt-global.json");
        fs::write(&corrupt_global, "{not valid json").unwrap();
        let err = save_global_config_override(Some(&corrupt_global), |ov| {
            ov.disabled = Some(true);
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&corrupt_global).unwrap(), "{not valid json");
    }
}
