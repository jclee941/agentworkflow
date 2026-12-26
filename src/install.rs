//! Safe Phase 2 installer engine with verified `tar.zst` backups and non-destructive Codex merge.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::codex::CODEX_HOOK_EVENTS;
use crate::hooks::STRICT_SCHEMA_EVENTS;
use crate::state::atomic_write_json;

const FLAT_EVENTS: &[&str] = &["SessionStart", "PreInvocation", "PostInvocation", "Stop"];
const GROUPED_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];
pub const CODEX_POST_TOOL_MATCHER: &str = "edit_file|write_file|replace_file_content|multi_replace_file_content|write_to_file|apply_patch|apply_edits|mcp_agy-fast_fast_apply_edits|fast_apply_edits|Edit|Write|MultiEdit|file_change|patch_file|run_command|bash|Bash|shell|shell_command|exec_command|write_stdin|local_shell_call|mcp_agy-fast_fast_run_checks|fast_run_checks|pull_request_create|mcp_t3-code_pull_request_create|mcp__t3_code__pull_request_create|delegate_task|mcp_t3-code_delegate_task|mcp__t3_code__delegate_task|task_status|mcp_t3-code_task_status|mcp__t3_code__task_status|tool_call|mcp_t3-code_tool_call|mcp__t3_code__tool_call|create_issue|mcp_t3-code_create_issue|mcp__t3_code__create_issue|link_issue|mcp_t3-code_link_issue|mcp__t3_code__link_issue|swarm|swarm_wait|invoke_subagent|update_steps|manage_task|post_message|read_board|task_cancel|mcp_t3-code_task_cancel|mcp__t3_code__task_cancel|orchestrator_capabilities|mcp_t3-code_orchestrator_capabilities|mcp__t3_code__orchestrator_capabilities";
const BUNDLE_FILES: &[&str] = &[
    "plugin.json",
    "hooks.json",
    "rules/AGENTS.md",
    "skills/auto-swarm/SKILL.md",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    DryRun,
    Apply,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallTarget {
    Antigravity,
    Codex,
    All,
}

impl InstallTarget {
    pub fn includes_antigravity(self) -> bool {
        matches!(self, Self::Antigravity | Self::All)
    }

    pub fn includes_codex(self) -> bool {
        matches!(self, Self::Codex | Self::All)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallOptions {
    pub mode: InstallMode,
    pub target: InstallTarget,
    pub repo_root: PathBuf,
    pub home_dir: PathBuf,
    pub plugin_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub agy_hooks_file: PathBuf,
    pub codex_hooks_file: PathBuf,
    pub backup_dir: PathBuf,
}

impl InstallOptions {
    pub fn from_home(
        mode: InstallMode,
        target: InstallTarget,
        repo_root: PathBuf,
        home_dir: PathBuf,
    ) -> Self {
        let plugin_dir = home_dir
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agentworkflow");
        let bin_dir = home_dir.join(".local").join("bin");
        let agy_hooks_file = home_dir.join(".gemini").join("config").join("hooks.json");
        let codex_hooks_file = home_dir.join(".codex").join("hooks.json");
        let backup_dir = home_dir
            .join(".local")
            .join("state")
            .join("agentworkflow")
            .join("backups");
        Self {
            mode,
            target,
            repo_root,
            home_dir,
            plugin_dir,
            bin_dir,
            agy_hooks_file,
            codex_hooks_file,
            backup_dir,
        }
    }

    pub fn default_for(mode: InstallMode, target: InstallTarget) -> Self {
        let home = PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()));
        Self::from_home(mode, target, detect_repo_root(), home)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BundleValidation {
    pub valid: bool,
    pub errors: Vec<String>,
    pub plugin_dir: String,
    pub manifest: String,
    pub hooks_json: String,
    pub rules_md: String,
    pub skill_md: String,
    pub bin_agentwf: String,
    pub events: Vec<String>,
    pub strict_schemas: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TargetInfo {
    pub path: String,
    pub exists: bool,
    pub is_symlink: bool,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BackupRecord {
    pub archive_path: String,
    pub verified: bool,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct InstallAction {
    pub target: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub destination: TargetInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub mode: InstallMode,
    pub target: InstallTarget,
    pub dry_run: bool,
    pub wrote_files: bool,
    pub ok: bool,
    pub bundle: BundleValidation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupRecord>,
    pub actions: Vec<InstallAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub errors: Vec<String>,
}

fn build_install_notes(mode: InstallMode, target: InstallTarget) -> Vec<String> {
    let mut notes = Vec::new();
    match mode {
        InstallMode::DryRun | InstallMode::Apply => {
            if target.includes_codex() {
                notes.push(
                    "Codex CLI: modified ~/.codex/hooks.json requires one-time interactive .hook-trust approval inside Codex before hooks execute."
                        .to_string(),
                );
            }
            if target.includes_antigravity() {
                notes.push(
                    "Antigravity / T3 Code: already-running sessions keep previously loaded hooks; start a new session to load the installed agentworkflow plugin."
                        .to_string(),
                );
            }
        }
        InstallMode::Uninstall => {
            if target.includes_antigravity() {
                notes.push(
                    "Antigravity / T3 Code: start a new session to unload previously active agentworkflow hooks."
                        .to_string(),
                );
            }
            if target.includes_codex() {
                notes.push(
                    "Codex CLI: restart active Codex sessions to stop executing removed hook entries."
                        .to_string(),
                );
            }
        }
    }
    notes
}

pub fn detect_repo_root() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        let mut dir = exe.parent();
        while let Some(d) = dir {
            if d.join("plugin").join("plugin.json").is_file() {
                return d.to_path_buf();
            }
            dir = d.parent();
        }
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.join("plugin").join("plugin.json").is_file() {
            return cwd;
        }
    }
    PathBuf::from(".")
}

pub fn inspect_target(path: &Path) -> TargetInfo {
    let meta = fs::symlink_metadata(path).ok();
    TargetInfo {
        path: path.to_string_lossy().into_owned(),
        exists: meta.is_some(),
        is_symlink: meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false),
        is_dir: fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false),
    }
}

fn validate_matcher_syntax(matcher: &str) -> Result<(), String> {
    if matcher.is_empty() || matcher == "*" {
        return Ok(());
    }
    if matcher.starts_with('|') || matcher.ends_with('|') || matcher.contains("||") {
        return Err("empty alternation in matcher".to_string());
    }
    let mut paren = 0i32;
    let mut bracket = false;
    let mut escaped = false;
    for ch in matcher.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if bracket {
            if ch == ']' {
                bracket = false;
            }
            continue;
        }
        match ch {
            '[' => bracket = true,
            ']' => return Err("unmatched ']' in matcher".to_string()),
            '(' => paren += 1,
            ')' => {
                paren -= 1;
                if paren < 0 {
                    return Err("unmatched ')' in matcher".to_string());
                }
            }
            _ => {}
        }
    }
    if escaped {
        return Err("dangling escape in matcher".to_string());
    }
    if bracket {
        return Err("unclosed '[' in matcher".to_string());
    }
    if paren != 0 {
        return Err("unclosed '(' in matcher".to_string());
    }
    Ok(())
}

fn validate_plugin_dir_contents(plugin_dir: &Path, bin_path: PathBuf) -> BundleValidation {
    let mut errors = Vec::new();
    let manifest_path = plugin_dir.join("plugin.json");
    let hooks_path = plugin_dir.join("hooks.json");
    let rules_path = plugin_dir.join("rules").join("AGENTS.md");
    let skill_path = plugin_dir.join("skills").join("auto-swarm").join("SKILL.md");

    if manifest_path.is_file() {
        match fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(Value::Object(map))
                if map
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false) => {}
            _ => errors.push(
                "plugin/plugin.json must be a JSON object with non-empty 'name'".to_string(),
            ),
        }
    } else {
        errors.push("missing plugin/plugin.json".to_string());
    }

    let mut events = BTreeSet::new();
    if hooks_path.is_file() {
        match fs::read_to_string(&hooks_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(Value::Object(root_map)) if !root_map.is_empty() => {
                for (hook_name, spec) in root_map {
                    let Some(spec_map) = spec.as_object() else {
                        errors.push(format!("hooks.{} must be an object", hook_name));
                        continue;
                    };
                    for (key, val) in spec_map {
                        if key == "enabled" {
                            if !val.is_boolean() {
                                errors.push(format!("hooks.{}.enabled must be boolean", hook_name));
                            }
                            continue;
                        }
                        let is_flat = FLAT_EVENTS.contains(&key.as_str());
                        let is_grouped = GROUPED_EVENTS.contains(&key.as_str());
                        if !is_flat && !is_grouped {
                            errors.push(format!(
                                "hooks.{} has unsupported event {}",
                                hook_name, key
                            ));
                            continue;
                        }
                        events.insert(key.clone());
                        let Some(arr) = val.as_array() else {
                            errors.push(format!(
                                "hooks.{}.{} must be a non-empty array",
                                hook_name, key
                            ));
                            continue;
                        };
                        if arr.is_empty() {
                            errors.push(format!(
                                "hooks.{}.{} must be a non-empty array",
                                hook_name, key
                            ));
                            continue;
                        }
                        if is_flat {
                            for (idx, handler) in arr.iter().enumerate() {
                                let ok = handler
                                    .as_object()
                                    .and_then(|m| m.get("command"))
                                    .and_then(|c| c.as_str())
                                    .map(|s| !s.trim().is_empty())
                                    .unwrap_or(false);
                                if !ok {
                                    errors.push(format!(
                                        "hooks.{}.{}[{}] requires non-empty command",
                                        hook_name, key, idx
                                    ));
                                }
                            }
                        } else {
                            for (idx, group) in arr.iter().enumerate() {
                                let Some(gm) = group.as_object() else {
                                    errors.push(format!(
                                        "hooks.{}.{}[{}] must be a matcher group object",
                                        hook_name, key, idx
                                    ));
                                    continue;
                                };
                                match gm.get("matcher").and_then(|m| m.as_str()) {
                                    Some(m) => {
                                        if let Err(err) = validate_matcher_syntax(m) {
                                            errors.push(format!(
                                                "hooks.{}.{}[{}].matcher invalid: {}",
                                                hook_name, key, idx, err
                                            ));
                                        }
                                    }
                                    None => errors.push(format!(
                                        "hooks.{}.{}[{}].matcher must be a string",
                                        hook_name, key, idx
                                    )),
                                }
                                let sub_hooks = gm.get("hooks").and_then(|h| h.as_array());
                                match sub_hooks {
                                    Some(list) if !list.is_empty() => {
                                        for (hidx, handler) in list.iter().enumerate() {
                                            let ok = handler
                                                .as_object()
                                                .and_then(|m| m.get("command"))
                                                .and_then(|c| c.as_str())
                                                .map(|s| !s.trim().is_empty())
                                                .unwrap_or(false);
                                            if !ok {
                                                errors.push(format!(
                                                    "hooks.{}.{}[{}].hooks[{}] requires non-empty command",
                                                    hook_name, key, idx, hidx
                                                ));
                                            }
                                        }
                                    }
                                    _ => errors.push(format!(
                                        "hooks.{}.{}[{}].hooks must be a non-empty array",
                                        hook_name, key, idx
                                    )),
                                }
                            }
                        }
                    }
                }
            }
            _ => errors.push("plugin/hooks.json invalid or empty".to_string()),
        }
    } else {
        errors.push("missing plugin/hooks.json".to_string());
    }

    if rules_path.is_file() {
        match fs::read_to_string(&rules_path) {
            Ok(content) if !content.trim().is_empty() => {}
            _ => errors.push("plugin/rules/AGENTS.md must be non-empty UTF-8".to_string()),
        }
    } else {
        errors.push("missing plugin/rules/AGENTS.md".to_string());
    }

    if skill_path.is_file() {
        match fs::read_to_string(&skill_path) {
            Ok(content)
                if content.starts_with("---\n") && content.contains("name: auto-swarm") => {}
            _ => errors
                .push("plugin/skills/auto-swarm/SKILL.md missing valid frontmatter".to_string()),
        }
    } else {
        errors.push("missing plugin/skills/auto-swarm/SKILL.md".to_string());
    }

    BundleValidation {
        valid: errors.is_empty(),
        errors,
        plugin_dir: plugin_dir.to_string_lossy().into_owned(),
        manifest: manifest_path.to_string_lossy().into_owned(),
        hooks_json: hooks_path.to_string_lossy().into_owned(),
        rules_md: rules_path.to_string_lossy().into_owned(),
        skill_md: skill_path.to_string_lossy().into_owned(),
        bin_agentwf: bin_path.to_string_lossy().into_owned(),
        events: events.into_iter().collect(),
        strict_schemas: STRICT_SCHEMA_EVENTS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

/// Validate the `plugin/` bundle rooted at `repo_root`.
pub fn validate_plugin_bundle(repo_root: &Path) -> BundleValidation {
    let plugin_dir = repo_root.join("plugin");
    let bin_path = resolve_source_binary(repo_root)
        .unwrap_or_else(|| repo_root.join("target").join("release").join("agentwf"));
    validate_plugin_dir_contents(&plugin_dir, bin_path)
}

/// Locate source `agentwf` binary (prefers `<repo_root>/target/release/agentwf`, then current exe).
pub fn resolve_source_binary(repo_root: &Path) -> Option<PathBuf> {
    let release = repo_root.join("target").join("release").join("agentwf");
    if release.is_file() {
        return Some(release);
    }
    env::current_exe().ok().filter(|p| p.is_file())
}

fn unique_stamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{:09}-{}-{}",
        dur.as_secs(),
        dur.subsec_nanos(),
        std::process::id(),
        seq
    )
}

fn copy_entry_for_backup(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "symlink backup unsupported on this platform",
            ));
        }
    }
    if ft.is_dir() {
        fs::create_dir_all(dst)?;
        for entry_res in fs::read_dir(src)? {
            let entry = entry_res?;
            copy_entry_for_backup(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if ft.is_file() {
        fs::copy(src, dst)?;
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("unsupported backup source type: {}", src.display()),
    ))
}

/// Create a timestamped `tar.zst` archive of `sources` and verify integrity with `zstd -t`.
/// Stages entries under indexed prefixes (`00-<basename>`, `01-<basename>`, ...) so colliding
/// basenames never overwrite each other and symlinks are archived verbatim.
pub fn create_verified_backup(backup_dir: &Path, sources: &[PathBuf]) -> io::Result<BackupRecord> {
    let existing: Vec<PathBuf> = sources
        .iter()
        .filter(|p| fs::symlink_metadata(p).is_ok())
        .cloned()
        .collect();
    if existing.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no existing files to back up",
        ));
    }

    fs::create_dir_all(backup_dir)?;
    let stamp = unique_stamp();
    let archive_path = backup_dir.join(format!("agentworkflow-backup-{}.tar.zst", stamp));
    let stage_dir = backup_dir.join(format!(".backup-stage-{}", stamp));
    fs::create_dir_all(&stage_dir)?;

    let stage_res: io::Result<()> = (|| {
        for (idx, src) in existing.iter().enumerate() {
            let name = src.file_name().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("backup source has no file name: {}", src.display()),
                )
            })?;
            let staged_name = format!("{:02}-{}", idx, name.to_string_lossy());
            copy_entry_for_backup(src, &stage_dir.join(staged_name))?;
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    let tar_out = Command::new("tar")
        .arg("--zstd")
        .arg("-cf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage_dir)
        .arg(".")
        .output();
    let _ = fs::remove_dir_all(&stage_dir);
    let tar_out = tar_out.map_err(|e| {
        let _ = fs::remove_file(&archive_path);
        io::Error::new(e.kind(), format!("failed to invoke tar: {}", e))
    })?;
    if !tar_out.status.success() {
        let _ = fs::remove_file(&archive_path);
        let stderr = String::from_utf8_lossy(&tar_out.stderr);
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("tar --zstd backup failed: {}", stderr.trim()),
        ));
    }

    let meta = fs::metadata(&archive_path).map_err(|e| {
        let _ = fs::remove_file(&archive_path);
        e
    })?;
    if meta.len() == 0 {
        let _ = fs::remove_file(&archive_path);
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "backup archive is empty",
        ));
    }

    let zstd_out = Command::new("zstd")
        .arg("-t")
        .arg(&archive_path)
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&archive_path);
            io::Error::new(e.kind(), format!("failed to invoke zstd -t: {}", e))
        })?;
    if !zstd_out.status.success() {
        let _ = fs::remove_file(&archive_path);
        let stderr = String::from_utf8_lossy(&zstd_out.stderr);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("zstd -t verification failed: {}", stderr.trim()),
        ));
    }

    Ok(BackupRecord {
        archive_path: archive_path.to_string_lossy().into_owned(),
        verified: true,
        sources: existing
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    })
}

fn shell_single_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'@')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn tokenize_posix_simple(cmd: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in cmd.chars() {
        if escaped {
            buf.push(ch);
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
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_token = true;
            continue;
        }
        if !in_single && !in_double {
            if matches!(ch, ';' | '|' | '&' | '\n' | '\r') {
                return None;
            }
            if ch.is_whitespace() {
                if in_token {
                    tokens.push(std::mem::take(&mut buf));
                    in_token = false;
                }
                continue;
            }
        }
        buf.push(ch);
        in_token = true;
    }
    if escaped || in_single || in_double {
        return None;
    }
    if in_token {
        tokens.push(buf);
    }
    Some(tokens)
}

fn is_agentworkflow_codex_command(cmd: &str) -> bool {
    let Some(tokens) = tokenize_posix_simple(cmd) else {
        return false;
    };
    if tokens.len() != 4 {
        return false;
    }
    let bin_is_agentwf = Path::new(&tokens[0]).file_name() == Some(OsStr::new("agentwf"));
    bin_is_agentwf
        && tokens[1] == "hook"
        && tokens[2] == "--codex"
        && crate::codex::is_valid_codex_event(&tokens[3])
}

fn codex_entry_for_event(bin_path: &Path, event: &str) -> Value {
    let bin_str = bin_path.to_string_lossy();
    let command = format!("{} hook --codex {}", shell_single_quote(&bin_str), event);
    let handler = json!({
        "type": "command",
        "command": command,
        "timeout": 5
    });
    if event == "PostToolUse" {
        json!({
            "matcher": CODEX_POST_TOOL_MATCHER,
            "hooks": [handler]
        })
    } else {
        json!({
            "hooks": [handler]
        })
    }
}

fn read_codex_hooks_object(path: &Path) -> Result<(Map<String, Value>, bool), String> {
    if !path.exists() {
        return Ok((Map::new(), false));
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    if raw.trim().is_empty() {
        return Err(format!("existing {} is empty/invalid JSON", path.display()));
    }
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {}", path.display(), e))?;
    let Some(root) = val.as_object() else {
        return Err(format!("{} root must be a JSON object", path.display()));
    };
    if let Some(hooks_val) = root.get("hooks") {
        if !hooks_val.is_object() {
            return Err(format!("{}.hooks must be a JSON object", path.display()));
        }
    }
    Ok((root.clone(), true))
}

fn strip_agentworkflow_from_event_array(arr: &[Value]) -> (Vec<Value>, usize) {
    let mut kept = Vec::new();
    let mut removed = 0usize;
    for entry in arr {
        let Some(group) = entry.as_object() else {
            kept.push(entry.clone());
            continue;
        };
        if let Some(sub_hooks) = group.get("hooks").and_then(|v| v.as_array()) {
            let mut kept_hooks = Vec::new();
            for h in sub_hooks {
                let is_ours = h
                    .as_object()
                    .and_then(|m| m.get("command"))
                    .and_then(|c| c.as_str())
                    .map(is_agentworkflow_codex_command)
                    .unwrap_or(false);
                if is_ours {
                    removed += 1;
                } else {
                    kept_hooks.push(h.clone());
                }
            }
            if !kept_hooks.is_empty() {
                let mut new_group = group.clone();
                new_group.insert("hooks".to_string(), Value::Array(kept_hooks));
                kept.push(Value::Object(new_group));
            }
            continue;
        }
        let is_flat_ours = group
            .get("command")
            .and_then(|c| c.as_str())
            .map(is_agentworkflow_codex_command)
            .unwrap_or(false);
        if is_flat_ours {
            removed += 1;
        } else {
            kept.push(entry.clone());
        }
    }
    (kept, removed)
}

fn strip_agentworkflow_codex_hooks(root: &Map<String, Value>) -> (Map<String, Value>, usize, usize) {
    let mut new_root = root.clone();
    let mut hooks_map = match new_root.get("hooks").and_then(|v| v.as_object()) {
        Some(m) => m.clone(),
        None => Map::new(),
    };

    let event_keys: Vec<String> = hooks_map.keys().cloned().collect();
    let mut removed_total = 0usize;
    let mut preserved_groups = 0usize;

    for ev in event_keys {
        if let Some(Value::Array(arr)) = hooks_map.get(&ev).cloned() {
            let (kept, removed) = strip_agentworkflow_from_event_array(&arr);
            removed_total += removed;
            preserved_groups += kept.len();
            if kept.is_empty() {
                hooks_map.remove(&ev);
            } else {
                hooks_map.insert(ev, Value::Array(kept));
            }
        } else {
            preserved_groups += 1;
        }
    }

    new_root.insert("hooks".to_string(), Value::Object(hooks_map));
    (new_root, removed_total, preserved_groups)
}

fn merge_codex_hooks(root: &Map<String, Value>, bin_path: &Path) -> (Value, usize, usize) {
    let (mut merged_root, removed_total, preserved_groups) = strip_agentworkflow_codex_hooks(root);
    let hooks_map = merged_root
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("hooks must be object");

    for event in CODEX_HOOK_EVENTS {
        let entry = codex_entry_for_event(bin_path, event);
        match hooks_map.get_mut(*event) {
            Some(Value::Array(arr)) => arr.push(entry),
            _ => {
                hooks_map.insert((*event).to_string(), Value::Array(vec![entry]));
            }
        }
    }
    (Value::Object(merged_root), removed_total, preserved_groups)
}

fn codex_hooks_has_agentworkflow(path: &Path) -> bool {
    let Ok((root, true)) = read_codex_hooks_object(path) else {
        return false;
    };
    let (_, removed, _) = strip_agentworkflow_codex_hooks(&root);
    removed > 0
}

fn resolve_symlink_target(link_path: &Path, raw_target: &Path) -> PathBuf {
    let candidate = if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        link_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(raw_target)
    };
    fs::canonicalize(&candidate).unwrap_or(candidate)
}

fn is_owned_plugin_dir(plugin_dir: &Path, repo_root: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(plugin_dir) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        let Ok(raw_target) = fs::read_link(plugin_dir) else {
            return false;
        };
        let resolved = resolve_symlink_target(plugin_dir, &raw_target);
        let repo_plugin = repo_root.join("plugin");
        let canonical_repo_plugin = fs::canonicalize(&repo_plugin).unwrap_or(repo_plugin);
        return resolved == canonical_repo_plugin || resolved.starts_with(&canonical_repo_plugin);
    }
    if !meta.file_type().is_dir() {
        return false;
    }
    let manifest = plugin_dir.join("plugin.json");
    if manifest.is_file() {
        if let Ok(text) = fs::read_to_string(&manifest) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                return map.get("name").and_then(|v| v.as_str()) == Some("agentworkflow");
            }
        }
    }
    false
}

fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    // Bounded read (max 16 MiB) to keep ownership check fast and safe.
    if file.by_ref().take(16 * 1024 * 1024).read_to_end(&mut buf).is_err() {
        return false;
    }
    if needle.is_empty() {
        return false;
    }
    buf.windows(needle.len()).any(|w| w == needle)
}

fn files_equal_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(ba), Ok(bb)) = (fs::read(a), fs::read(b)) else {
        return false;
    };
    ba == bb
}

fn is_owned_agentwf_binary(bin_path: &Path, repo_root: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(bin_path) else {
        return false;
    };
    if bin_path.file_name() != Some(OsStr::new("agentwf")) {
        return false;
    }
    if meta.file_type().is_symlink() {
        let Ok(raw_target) = fs::read_link(bin_path) else {
            return false;
        };
        let resolved = resolve_symlink_target(bin_path, &raw_target);
        if let Some(src) = resolve_source_binary(repo_root) {
            let canonical_src = fs::canonicalize(&src).unwrap_or(src);
            if resolved == canonical_src {
                return true;
            }
        }
        let canonical_repo = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        if resolved.starts_with(&canonical_repo) {
            return true;
        }
        return resolved
            .components()
            .any(|c| matches!(c, std::path::Component::Normal(s) if s == OsStr::new("agentworkflow")));
    }
    if !meta.file_type().is_file() {
        return false;
    }
    if file_contains_bytes(bin_path, b"agentworkflow") {
        return true;
    }
    if let Some(src) = resolve_source_binary(repo_root) {
        if files_equal_bytes(bin_path, &src) {
            return true;
        }
    }
    false
}

fn install_binary_atomic(src: &Path, dst: &Path) -> io::Result<bool> {
    if let (Ok(cs), Ok(cd)) = (fs::canonicalize(src), fs::canonicalize(dst)) {
        if cs == cd {
            return Ok(false);
        }
    }
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let tmp_path = parent.join(format!(".agentwf.tmp.{}", unique_stamp()));
    let copy_res = (|| -> io::Result<()> {
        fs::copy(src, &tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&tmp_path, perms)?;
        }
        fs::rename(&tmp_path, dst)?;
        Ok(())
    })();

    if copy_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    copy_res.map(|()| true)
}

fn install_plugin_bundle_staged(src_plugin_dir: &Path, dst_plugin_dir: &Path, bin_path: &Path) -> io::Result<()> {
    let parent = dst_plugin_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let stamp = unique_stamp();
    let stage_dir = parent.join(format!(".agentworkflow.stage.{}", stamp));
    let stage_res = (|| -> io::Result<()> {
        for rel in BUNDLE_FILES {
            let src = src_plugin_dir.join(rel);
            let dst = stage_dir.join(rel);
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(&src, &dst)?;
        }
        let staged_check = validate_plugin_dir_contents(&stage_dir, bin_path.to_path_buf());
        if !staged_check.valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "staged plugin bundle failed validation: {}",
                    staged_check.errors.join("; ")
                ),
            ));
        }

        if let Ok(meta) = fs::symlink_metadata(dst_plugin_dir) {
            if meta.file_type().is_symlink() || meta.file_type().is_file() {
                fs::remove_file(dst_plugin_dir)?;
                fs::rename(&stage_dir, dst_plugin_dir)?;
            } else {
                let old_dir = parent.join(format!(".agentworkflow.old.{}", stamp));
                fs::rename(dst_plugin_dir, &old_dir)?;
                if let Err(err) = fs::rename(&stage_dir, dst_plugin_dir) {
                    let _ = fs::rename(&old_dir, dst_plugin_dir);
                    return Err(err);
                }
                let _ = fs::remove_dir_all(&old_dir);
            }
        } else {
            fs::rename(&stage_dir, dst_plugin_dir)?;
        }
        Ok(())
    })();

    if stage_res.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    stage_res
}

fn collect_backup_sources(opts: &InstallOptions, include_plugin: bool, include_bin: bool, include_codex: bool) -> Vec<PathBuf> {
    let mut sources = Vec::new();
    let bin_dst = opts.bin_dir.join("agentwf");
    if include_plugin && fs::symlink_metadata(&opts.plugin_dir).is_ok() {
        sources.push(opts.plugin_dir.clone());
    }
    if include_bin && fs::symlink_metadata(&bin_dst).is_ok() {
        sources.push(bin_dst);
    }
    if include_codex && fs::symlink_metadata(&opts.codex_hooks_file).is_ok() {
        sources.push(opts.codex_hooks_file.clone());
    }
    sources
}

/// Execute `DryRun`, `Apply`, or `Uninstall` using isolated options from `opts`.
pub fn run_install(opts: &InstallOptions) -> InstallReport {
    let bundle = validate_plugin_bundle(&opts.repo_root);
    let bin_dst = opts.bin_dir.join("agentwf");
    let mut actions = Vec::new();
    let mut errors = Vec::new();

    let codex_existing = if opts.target.includes_codex() {
        match read_codex_hooks_object(&opts.codex_hooks_file) {
            Ok(parsed) => Some(parsed),
            Err(err) => {
                errors.push(err);
                None
            }
        }
    } else {
        None
    };

    match opts.mode {
        InstallMode::DryRun => {
            if !bundle.valid {
                errors.extend(bundle.errors.clone());
            }
            if opts.target.includes_antigravity() {
                actions.push(InstallAction {
                    target: "antigravity".to_string(),
                    action: "install_plugin_bundle".to_string(),
                    source: Some(bundle.plugin_dir.clone()),
                    destination: inspect_target(&opts.plugin_dir),
                    detail: Some(format!("reference hooks: {}", opts.agy_hooks_file.display())),
                });
                actions.push(InstallAction {
                    target: "antigravity".to_string(),
                    action: "install_binary".to_string(),
                    source: resolve_source_binary(&opts.repo_root)
                        .map(|p| p.to_string_lossy().into_owned()),
                    destination: inspect_target(&bin_dst),
                    detail: None,
                });
            }
            if opts.target.includes_codex() {
                let detail = codex_existing.as_ref().map(|(root, existed)| {
                    let (_, removed, preserved) = strip_agentworkflow_codex_hooks(root);
                    format!(
                        "exists={}, preserve_groups={}, replace_entries={}",
                        existed, preserved, removed
                    )
                });
                actions.push(InstallAction {
                    target: "codex".to_string(),
                    action: "merge_codex_hooks_json".to_string(),
                    source: Some(bin_dst.to_string_lossy().into_owned()),
                    destination: inspect_target(&opts.codex_hooks_file),
                    detail,
                });
            }
            InstallReport {
                mode: opts.mode,
                target: opts.target,
                dry_run: true,
                wrote_files: false,
                ok: errors.is_empty(),
                bundle,
                backup: None,
                actions,
                notes: build_install_notes(opts.mode, opts.target),
                errors,
            }
        }
        InstallMode::Apply => {
            if !bundle.valid {
                errors.extend(bundle.errors.clone());
            }
            let src_bin = resolve_source_binary(&opts.repo_root);
            if src_bin.is_none() {
                errors.push("could not locate source agentwf binary".to_string());
            }
            if opts.target.includes_antigravity()
                && fs::symlink_metadata(&opts.plugin_dir).is_ok()
                && !is_owned_plugin_dir(&opts.plugin_dir, &opts.repo_root)
            {
                errors.push(format!(
                    "refusing to replace unowned plugin directory: {}",
                    opts.plugin_dir.display()
                ));
            }
            if !errors.is_empty() {
                return InstallReport {
                    mode: opts.mode,
                    target: opts.target,
                    dry_run: false,
                    wrote_files: false,
                    ok: false,
                    bundle,
                    backup: None,
                    actions,
                    notes: Vec::new(),
                    errors,
                };
            }
            let src_bin = src_bin.expect("checked above");

            // Fail closed if backup creation or `zstd -t` verification fails.
            let backup_sources = collect_backup_sources(
                opts,
                opts.target.includes_antigravity(),
                true,
                opts.target.includes_codex(),
            );
            let backup = if !backup_sources.is_empty() {
                match create_verified_backup(&opts.backup_dir, &backup_sources) {
                    Ok(rec) => Some(rec),
                    Err(err) => {
                        errors.push(format!("backup failed (aborting apply): {}", err));
                        return InstallReport {
                            mode: opts.mode,
                            target: opts.target,
                            dry_run: false,
                            wrote_files: false,
                            ok: false,
                            bundle,
                            backup: None,
                            actions,
                            notes: Vec::new(),
                            errors,
                        };
                    }
                }
            } else {
                None
            };

            let mut wrote_files = false;
            match install_binary_atomic(&src_bin, &bin_dst) {
                Ok(changed) => {
                    wrote_files |= changed;
                    actions.push(InstallAction {
                        target: if opts.target.includes_antigravity() {
                            "antigravity"
                        } else {
                            "codex"
                        }
                        .to_string(),
                        action: if changed {
                            "installed_binary"
                        } else {
                            "binary_already_current"
                        }
                        .to_string(),
                        source: Some(src_bin.to_string_lossy().into_owned()),
                        destination: inspect_target(&bin_dst),
                        detail: None,
                    });
                }
                Err(err) => errors.push(format!("failed to install binary: {}", err)),
            }

            if opts.target.includes_antigravity() && errors.is_empty() {
                let src_plugin = opts.repo_root.join("plugin");
                match install_plugin_bundle_staged(&src_plugin, &opts.plugin_dir, &bin_dst) {
                    Ok(()) => {
                        wrote_files = true;
                        actions.push(InstallAction {
                            target: "antigravity".to_string(),
                            action: "installed_plugin_bundle".to_string(),
                            source: Some(src_plugin.to_string_lossy().into_owned()),
                            destination: inspect_target(&opts.plugin_dir),
                            detail: Some(format!(
                                "untouched global hooks: {}",
                                opts.agy_hooks_file.display()
                            )),
                        });
                    }
                    Err(err) => errors.push(format!("failed to install plugin bundle: {}", err)),
                }
            }

            if opts.target.includes_codex() && errors.is_empty() {
                let (root, _) = codex_existing.unwrap_or_else(|| (Map::new(), false));
                let (merged, replaced, preserved) = merge_codex_hooks(&root, &bin_dst);
                match atomic_write_json(&opts.codex_hooks_file, &merged) {
                    Ok(()) => {
                        wrote_files = true;
                        actions.push(InstallAction {
                            target: "codex".to_string(),
                            action: "merged_codex_hooks_json".to_string(),
                            source: Some(bin_dst.to_string_lossy().into_owned()),
                            destination: inspect_target(&opts.codex_hooks_file),
                            detail: Some(format!(
                                "preserved_groups={}, replaced_entries={}, installed_events={}",
                                preserved,
                                replaced,
                                CODEX_HOOK_EVENTS.len()
                            )),
                        });
                    }
                    Err(err) => {
                        errors.push(format!("failed to write codex hooks.json: {}", err));
                    }
                }
            }

            InstallReport {
                mode: opts.mode,
                target: opts.target,
                dry_run: false,
                wrote_files,
                ok: errors.is_empty(),
                bundle,
                backup,
                actions,
                notes: if errors.is_empty() {
                    build_install_notes(opts.mode, opts.target)
                } else {
                    Vec::new()
                },
                errors,
            }
        }
        InstallMode::Uninstall => {
            if !errors.is_empty() {
                return InstallReport {
                    mode: opts.mode,
                    target: opts.target,
                    dry_run: false,
                    wrote_files: false,
                    ok: false,
                    bundle,
                    backup: None,
                    actions,
                    notes: Vec::new(),
                    errors,
                };
            }

            let plugin_exists = fs::symlink_metadata(&opts.plugin_dir).is_ok();
            let plugin_owned = opts.target.includes_antigravity()
                && plugin_exists
                && is_owned_plugin_dir(&opts.plugin_dir, &opts.repo_root);
            let will_codex_remain =
                !opts.target.includes_codex() && codex_hooks_has_agentworkflow(&opts.codex_hooks_file);
            let will_plugin_remain = !opts.target.includes_antigravity()
                && is_owned_plugin_dir(&opts.plugin_dir, &opts.repo_root);
            let candidate_remove_bin = !will_codex_remain
                && !will_plugin_remain
                && is_owned_agentwf_binary(&bin_dst, &opts.repo_root);

            let backup_sources = collect_backup_sources(
                opts,
                plugin_owned,
                candidate_remove_bin,
                opts.target.includes_codex(),
            );
            let backup = if !backup_sources.is_empty() {
                match create_verified_backup(&opts.backup_dir, &backup_sources) {
                    Ok(rec) => Some(rec),
                    Err(err) => {
                        errors.push(format!("backup failed (aborting uninstall): {}", err));
                        return InstallReport {
                            mode: opts.mode,
                            target: opts.target,
                            dry_run: false,
                            wrote_files: false,
                            ok: false,
                            bundle,
                            backup: None,
                            actions,
                            notes: Vec::new(),
                            errors,
                        };
                    }
                }
            } else {
                None
            };

            let mut wrote_files = false;
            if opts.target.includes_antigravity() {
                if plugin_owned {
                    let meta = fs::symlink_metadata(&opts.plugin_dir);
                    let res = match meta {
                        Ok(m) if m.file_type().is_symlink() || m.file_type().is_file() => {
                            fs::remove_file(&opts.plugin_dir)
                        }
                        Ok(_) => fs::remove_dir_all(&opts.plugin_dir),
                        Err(e) => Err(e),
                    };
                    match res {
                        Ok(()) => {
                            wrote_files = true;
                            actions.push(InstallAction {
                                target: "antigravity".to_string(),
                                action: "removed_plugin_bundle".to_string(),
                                source: None,
                                destination: inspect_target(&opts.plugin_dir),
                                detail: None,
                            });
                        }
                        Err(err) => errors.push(format!("failed to remove plugin dir: {}", err)),
                    }
                } else if plugin_exists {
                    errors.push(format!(
                        "refusing to remove unowned plugin directory: {}",
                        opts.plugin_dir.display()
                    ));
                }
            }

            if opts.target.includes_codex() {
                if let Some((root, true)) = codex_existing {
                    let (cleaned, removed, preserved) = strip_agentworkflow_codex_hooks(&root);
                    if removed > 0 {
                        match atomic_write_json(&opts.codex_hooks_file, &cleaned) {
                            Ok(()) => {
                                wrote_files = true;
                                actions.push(InstallAction {
                                    target: "codex".to_string(),
                                    action: "removed_codex_hook_entries".to_string(),
                                    source: None,
                                    destination: inspect_target(&opts.codex_hooks_file),
                                    detail: Some(format!(
                                        "removed_entries={}, preserved_groups={}",
                                        removed, preserved
                                    )),
                                });
                            }
                            Err(err) => {
                                errors.push(format!("failed to update codex hooks.json: {}", err));
                            }
                        }
                    } else {
                        actions.push(InstallAction {
                            target: "codex".to_string(),
                            action: "codex_hooks_already_clean".to_string(),
                            source: None,
                            destination: inspect_target(&opts.codex_hooks_file),
                            detail: Some(format!("preserved_groups={}", preserved)),
                        });
                    }
                }
            }

            // Only remove the shared binary after ALL targeted removals succeeded and
            // neither target retains an active agentworkflow installation.
            if errors.is_empty()
                && candidate_remove_bin
                && !is_owned_plugin_dir(&opts.plugin_dir, &opts.repo_root)
                && !codex_hooks_has_agentworkflow(&opts.codex_hooks_file)
            {
                match fs::remove_file(&bin_dst) {
                    Ok(()) => {
                        wrote_files = true;
                        actions.push(InstallAction {
                            target: "shared".to_string(),
                            action: "removed_binary".to_string(),
                            source: None,
                            destination: inspect_target(&bin_dst),
                            detail: None,
                        });
                    }
                    Err(err) => errors.push(format!("failed to remove binary: {}", err)),
                }
            }

            InstallReport {
                mode: opts.mode,
                target: opts.target,
                dry_run: false,
                wrote_files,
                ok: errors.is_empty(),
                bundle,
                backup,
                actions,
                notes: if errors.is_empty() {
                    build_install_notes(opts.mode, opts.target)
                } else {
                    Vec::new()
                },
                errors,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let dir = env::temp_dir().join(format!(
                "agentwf-install-{}-{}",
                label,
                unique_stamp()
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

    fn setup_fake_repo(root: &Path) -> PathBuf {
        let plugin = root.join("plugin");
        let rules_dir = plugin.join("rules");
        let skill_dir = plugin.join("skills").join("auto-swarm");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"agentworkflow","version":"0.1.0"}"#,
        )
        .unwrap();
        fs::write(
            plugin.join("hooks.json"),
            r#"{"agentworkflow":{"SessionStart":[{"type":"command","command":"agentwf hook SessionStart"}]}}"#,
        )
        .unwrap();
        fs::write(rules_dir.join("AGENTS.md"), "# Auto-swarm rules\n").unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: auto-swarm\ndescription: test\n---\nbody\n",
        )
        .unwrap();

        let rel_dir = root.join("target").join("release");
        fs::create_dir_all(&rel_dir).unwrap();
        let bin = rel_dir.join("agentwf");
        fs::write(&bin, "#!/bin/sh\n# agentworkflow test binary\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    fn dry_run_writes_nothing() {
        let td = TestDir::new("dry");
        let repo = td.0.join("repo");
        let home = td.0.join("home");
        setup_fake_repo(&repo);

        let opts = InstallOptions::from_home(InstallMode::DryRun, InstallTarget::All, repo, home.clone());
        let report = run_install(&opts);
        assert!(report.ok, "errors: {:?}", report.errors);
        assert!(report.dry_run);
        assert!(!report.wrote_files);
        assert!(report.backup.is_none());
        assert!(!home.exists());
    }

    #[test]
    fn apply_creates_verified_tar_zst_backup_and_is_idempotent() {
        let td = TestDir::new("apply");
        let repo = td.0.join("repo");
        let home = td.0.join("home");
        setup_fake_repo(&repo);

        // Pre-populate existing Antigravity unrelated plugin + global hooks.json + Codex hooks.json.
        let other_plugin = home.join(".gemini/config/plugins/unrelated-plugin");
        fs::create_dir_all(&other_plugin).unwrap();
        fs::write(other_plugin.join("keep.txt"), "stay").unwrap();

        let agy_hooks = home.join(".gemini/config/hooks.json");
        fs::create_dir_all(agy_hooks.parent().unwrap()).unwrap();
        fs::write(&agy_hooks, r#"{"user":{"Stop":[{"command":"keep"}]}}"#).unwrap();

        let codex_hooks = home.join(".codex/hooks.json");
        fs::create_dir_all(codex_hooks.parent().unwrap()).unwrap();
        let initial_codex = json!({
            "hooks": {
                "SessionStart": [
                    {
                        "hooks": [
                            {"type": "command", "command": "bash '/home/u/.codex/herdr-agent-state.sh' session", "timeout": 10}
                        ]
                    }
                ],
                "PostToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            {"type": "command", "command": "/usr/local/bin/check-links", "timeout": 5}
                        ]
                    }
                ]
            }
        });
        fs::write(&codex_hooks, serde_json::to_string_pretty(&initial_codex).unwrap()).unwrap();

        let opts = InstallOptions::from_home(InstallMode::Apply, InstallTarget::All, repo, home.clone());
        let first = run_install(&opts);
        assert!(first.ok, "errors: {:?}", first.errors);
        assert!(first.wrote_files);
        let backup = first.backup.expect("expected verified tar.zst backup");
        assert!(backup.verified);
        let archive = PathBuf::from(&backup.archive_path);
        assert!(archive.is_file());
        assert!(archive.extension().and_then(|s| s.to_str()) == Some("zst"));
        let verify_status = Command::new("zstd").arg("-t").arg(&archive).status().unwrap();
        assert!(verify_status.success());

        // Installed plugin files & binary exist.
        assert!(opts.plugin_dir.join("plugin.json").is_file());
        assert!(opts.plugin_dir.join("hooks.json").is_file());
        assert!(opts.plugin_dir.join("rules/AGENTS.md").is_file());
        assert!(opts.plugin_dir.join("skills/auto-swarm/SKILL.md").is_file());
        assert!(opts.bin_dir.join("agentwf").is_file());

        // Unrelated plugin and Antigravity global hooks.json untouched.
        assert_eq!(fs::read_to_string(other_plugin.join("keep.txt")).unwrap(), "stay");
        assert_eq!(
            fs::read_to_string(&agy_hooks).unwrap(),
            r#"{"user":{"Stop":[{"command":"keep"}]}}"#
        );

        // Codex hooks.json preserves existing entries and adds all 4 events.
        let after_first: Value = serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        assert_eq!(after_first["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(after_first["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
        assert_eq!(after_first["hooks"]["PostToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(after_first["hooks"]["Stop"].as_array().unwrap().len(), 1);
        let serialized_first = serde_json::to_string(&after_first).unwrap();
        assert!(serialized_first.contains("herdr-agent-state.sh"));
        assert!(serialized_first.contains("check-links"));
        assert!(serialized_first.contains("hook --codex SessionStart"));
        assert!(serialized_first.contains("hook --codex UserPromptSubmit"));
        assert!(serialized_first.contains("hook --codex PostToolUse"));
        assert!(serialized_first.contains("hook --codex Stop"));
        assert!(serialized_first.contains("exec_command|write_stdin|local_shell_call"));

        // Second Apply is strictly idempotent (no duplicate entries).
        let second = run_install(&opts);
        assert!(second.ok, "errors: {:?}", second.errors);
        let after_second: Value = serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        assert_eq!(after_first, after_second);
        assert!(second.backup.unwrap().verified);

        // Uninstall removes ONLY agentworkflow artifacts and preserves user entries.
        let mut un_opts = opts.clone();
        un_opts.mode = InstallMode::Uninstall;
        let uninstalled = run_install(&un_opts);
        assert!(uninstalled.ok, "errors: {:?}", uninstalled.errors);
        assert!(uninstalled.wrote_files);
        assert!(uninstalled.backup.unwrap().verified);
        assert!(!opts.plugin_dir.exists());
        assert!(!opts.bin_dir.join("agentwf").exists());
        assert_eq!(fs::read_to_string(other_plugin.join("keep.txt")).unwrap(), "stay");

        let after_uninstall: Value = serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        assert_eq!(after_uninstall, initial_codex);
    }

    #[test]
    fn backup_failure_and_corrupt_codex_hooks_fail_closed() {
        let td = TestDir::new("failclosed");
        let repo = td.0.join("repo");
        let home = td.0.join("home");
        setup_fake_repo(&repo);

        let codex_hooks = home.join(".codex/hooks.json");
        fs::create_dir_all(codex_hooks.parent().unwrap()).unwrap();
        fs::write(&codex_hooks, r#"{"hooks":{}}"#).unwrap();

        // Place a regular file at backup_dir so backup creation MUST fail.
        let blocked_backup = td.0.join("not-a-dir");
        fs::write(&blocked_backup, "blocker").unwrap();

        let mut opts = InstallOptions::from_home(InstallMode::Apply, InstallTarget::All, repo.clone(), home.clone());
        opts.backup_dir = blocked_backup;
        let report = run_install(&opts);
        assert!(!report.ok);
        assert!(!report.wrote_files);
        assert!(report.backup.is_none());
        assert!(!opts.plugin_dir.exists());
        assert!(!opts.bin_dir.join("agentwf").exists());
        assert_eq!(fs::read_to_string(&codex_hooks).unwrap(), r#"{"hooks":{}}"#);

        // Corrupt codex hooks.json fails closed without overwriting.
        fs::write(&codex_hooks, "{corrupt").unwrap();
        let corrupt_opts = InstallOptions::from_home(InstallMode::Apply, InstallTarget::Codex, repo, home);
        let corrupt_report = run_install(&corrupt_opts);
        assert!(!corrupt_report.ok);
        assert!(!corrupt_report.wrote_files);
        assert_eq!(fs::read_to_string(&codex_hooks).unwrap(), "{corrupt");
    }

    #[test]
    fn uninstall_preserves_unowned_plugin_and_foreign_binary() {
        let td = TestDir::new("owned");
        let repo = td.0.join("repo");
        let home = td.0.join("home");
        setup_fake_repo(&repo);

        let mut opts = InstallOptions::from_home(InstallMode::Uninstall, InstallTarget::Antigravity, repo, home);
        fs::create_dir_all(&opts.plugin_dir).unwrap();
        fs::write(opts.plugin_dir.join("plugin.json"), r#"{"name":"other"}"#).unwrap();
        fs::create_dir_all(&opts.bin_dir).unwrap();
        let bin = opts.bin_dir.join("agentwf");
        fs::write(&bin, "#!/bin/sh\necho unrelated\n").unwrap();

        let report = run_install(&opts);
        assert!(!report.ok);
        assert!(opts.plugin_dir.exists());
        assert!(bin.exists());

        // Single-target uninstall keeps shared binary while Codex hook still references it.
        fs::write(opts.plugin_dir.join("plugin.json"), r#"{"name":"agentworkflow"}"#).unwrap();
        fs::write(&bin, "#!/bin/sh\n# agentworkflow\n").unwrap();
        fs::create_dir_all(opts.codex_hooks_file.parent().unwrap()).unwrap();
        let codex_with_ours = json!({
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "/tmp/agentwf hook --codex Stop"}]}]
            }
        });
        fs::write(&opts.codex_hooks_file, serde_json::to_string(&codex_with_ours).unwrap()).unwrap();
        opts.mode = InstallMode::Uninstall;
        let partial = run_install(&opts);
        assert!(partial.ok, "errors: {:?}", partial.errors);
        assert!(!opts.plugin_dir.exists());
        assert!(bin.exists());
    }

    #[test]
    fn validates_real_repo_plugin_bundle() {
        let root = detect_repo_root();
        let v = validate_plugin_bundle(&root);
        assert!(v.valid, "errors: {:?}", v.errors);
        assert!(
            v.events.iter().any(|e| e == "PreToolUse"),
            "missing PreToolUse in events: {:?}",
            v.events
        );
        assert!(
            v.events.iter().any(|e| e == "PostToolUse"),
            "missing PostToolUse in events: {:?}",
            v.events
        );
        for tool in ["swarm_wait", "invoke_subagent", "update_steps", "manage_task"] {
            assert!(
                CODEX_POST_TOOL_MATCHER.split('|').any(|entry| entry == tool),
                "missing {} in CODEX_POST_TOOL_MATCHER",
                tool
            );
        }
    }

    #[test]
    fn apply_refuses_unowned_plugin_dir_and_uninstall_keeps_foreign_symlink_and_wrapper() {
        let td = TestDir::new("guards-extra");
        let repo = td.0.join("repo");
        let home = td.0.join("home");
        setup_fake_repo(&repo);

        // Unowned existing plugin dir MUST abort --apply before backup or writes.
        let mut apply_opts = InstallOptions::from_home(
            InstallMode::Apply,
            InstallTarget::All,
            repo.clone(),
            home.clone(),
        );
        fs::create_dir_all(&apply_opts.plugin_dir).unwrap();
        fs::write(apply_opts.plugin_dir.join("plugin.json"), r#"{"name":"foreign"}"#).unwrap();
        let res = run_install(&apply_opts);
        assert!(!res.ok);
        assert!(!res.wrote_files);
        assert!(res.backup.is_none());
        assert!(!apply_opts.bin_dir.join("agentwf").exists());

        // Uninstall with failed unowned plugin removal MUST keep shared binary too.
        fs::create_dir_all(&apply_opts.bin_dir).unwrap();
        let owned_bin = apply_opts.bin_dir.join("agentwf");
        fs::write(&owned_bin, "#!/bin/sh\n# agentworkflow\n").unwrap();
        apply_opts.mode = InstallMode::Uninstall;
        apply_opts.target = InstallTarget::All;
        let fail_un = run_install(&apply_opts);
        assert!(!fail_un.ok);
        assert!(owned_bin.exists(), "shared binary must survive failed plugin removal");

        // Foreign symlink merely named `agentwf` MUST NOT be treated as owned or deleted.
        #[cfg(unix)]
        {
            let foreign_dir = td.0.join("other-tool");
            fs::create_dir_all(&foreign_dir).unwrap();
            let foreign_target = foreign_dir.join("agentwf");
            fs::write(&foreign_target, "#!/bin/sh\necho foreign\n").unwrap();
            let _ = fs::remove_file(&owned_bin);
            std::os::unix::fs::symlink(&foreign_target, &owned_bin).unwrap();
            assert!(!is_owned_agentwf_binary(&owned_bin, &repo));
            let sym_un = InstallOptions::from_home(
                InstallMode::Uninstall,
                InstallTarget::Codex,
                repo.clone(),
                home.clone(),
            );
            let _ = run_install(&sym_un);
            assert!(fs::symlink_metadata(&owned_bin).is_ok());
        }

        // Exact managed Codex hook matching preserves wrapper commands on apply & uninstall.
        let wrapper_cmd = "bash /opt/wrapper.sh /home/u/.local/bin/agentwf hook --codex Stop";
        let sh_c_cmd = "sh -c '/home/u/.local/bin/agentwf hook --codex Stop'";
        let managed_cmd = "'/home/u/.local/bin/agentwf' hook --codex Stop";
        assert!(!is_agentworkflow_codex_command(wrapper_cmd));
        assert!(!is_agentworkflow_codex_command(sh_c_cmd));
        assert!(!is_agentworkflow_codex_command("/home/u/.local/bin/agentwf hook --codex Stop && echo hi"));
        assert!(is_agentworkflow_codex_command(managed_cmd));
        assert!(is_agentworkflow_codex_command("/home/u/.local/bin/agentwf hook --codex PostToolUse"));
        assert!(!is_agentworkflow_codex_command("/home/u/.local/bin/agentwf hook --codex PreInvocation"));

        let codex_hooks = home.join(".codex/hooks.json");
        fs::create_dir_all(codex_hooks.parent().unwrap()).unwrap();
        let initial = json!({
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": wrapper_cmd}]},
                    {"hooks": [{"type": "command", "command": sh_c_cmd}]}
                ]
            }
        });
        fs::write(&codex_hooks, serde_json::to_string_pretty(&initial).unwrap()).unwrap();
        let codex_apply = InstallOptions::from_home(
            InstallMode::Apply,
            InstallTarget::Codex,
            repo.clone(),
            home.clone(),
        );
        let applied = run_install(&codex_apply);
        assert!(applied.ok, "errors: {:?}", applied.errors);
        let after_apply = fs::read_to_string(&codex_hooks).unwrap();
        assert!(after_apply.contains(wrapper_cmd));
        assert!(after_apply.contains(sh_c_cmd));
        let codex_un = InstallOptions::from_home(
            InstallMode::Uninstall,
            InstallTarget::Codex,
            repo,
            home,
        );
        let un = run_install(&codex_un);
        assert!(un.ok, "errors: {:?}", un.errors);
        let after_un: Value = serde_json::from_str(&fs::read_to_string(&codex_hooks).unwrap()).unwrap();
        assert_eq!(after_un, initial);
    }

    #[test]
    fn backup_namespaces_colliding_basenames() {
        let td = TestDir::new("backup-ns");
        let dir_a = td.0.join("a");
        let dir_b = td.0.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let file_a = dir_a.join("hooks.json");
        let file_b = dir_b.join("hooks.json");
        fs::write(&file_a, r#"{"src":"a"}"#).unwrap();
        fs::write(&file_b, r#"{"src":"b"}"#).unwrap();

        let backup_dir = td.0.join("backups");
        let rec = create_verified_backup(&backup_dir, &[file_a, file_b]).unwrap();
        assert!(rec.verified);
        let list = Command::new("tar")
            .args(["--zstd", "-tf", &rec.archive_path])
            .output()
            .unwrap();
        assert!(list.status.success());
        let listing = String::from_utf8_lossy(&list.stdout);
        assert!(listing.contains("00-hooks.json"), "listing: {}", listing);
        assert!(listing.contains("01-hooks.json"), "listing: {}", listing);
    }
}
