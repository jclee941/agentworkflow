//! Pure-Rust, zero-subprocess workspace context detection and scoped verification helpers.
//!
//! All filesystem reads are strictly bounded (`<= 64 KiB`, `HEAD <= 4 KiB`) and fail open
//! so hook latency stays well under the 5ms target.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::hooks::final_clause_verification_segments;
use crate::state::truncate_chars;

const MAX_HEAD_BYTES: u64 = 4 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_BRANCH_CHARS: usize = 128;
const MAX_VERIFY_HINTS: usize = 4;
const MAX_CONTEXT_HINT_CHARS: usize = 280;
const MAX_LAST_FAIL_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHeadInfo {
    pub branch: String,
    pub is_worktree: bool,
    pub detached: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoVerifyHints {
    pub primary: Vec<String>,
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyScope {
    Universal,
    Languages(Vec<&'static str>),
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

fn read_bounded_string(path: &Path, max_bytes: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn read_bounded_exact(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    Some(raw)
}

fn find_git_entry(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut dir = start_dir.to_path_buf();
    loop {
        let dot_git = dir.join(".git");
        if fs::symlink_metadata(&dot_git).is_ok() {
            return Some((dir, dot_git));
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => return None,
        }
    }
}

fn resolve_git_dir(repo_dir: &Path, dot_git: &Path) -> Option<(PathBuf, bool)> {
    let meta = fs::metadata(dot_git).ok()?;
    if meta.is_dir() {
        return Some((dot_git.to_path_buf(), false));
    }
    if !meta.is_file() {
        return None;
    }
    let content = read_bounded_string(dot_git, MAX_HEAD_BYTES)?;
    let gitdir_line = content.lines().map(str::trim).find(|line| !line.is_empty())?;
    let raw_target = gitdir_line
        .strip_prefix("gitdir:")
        .or_else(|| gitdir_line.strip_prefix("GITDIR:"))?
        .trim();
    if raw_target.is_empty() {
        return None;
    }
    let target = PathBuf::from(raw_target);
    let resolved = if target.is_absolute() {
        target
    } else {
        repo_dir.join(target)
    };
    if fs::metadata(&resolved).map(|m| m.is_dir()).unwrap_or(false) {
        Some((resolved, true))
    } else {
        None
    }
}

/// Walk up from workspace/cwd to `.git` (directory or `.git` file with `gitdir: ...`),
/// read `HEAD` (max 4 KiB), and return branch info or 7-char short SHA when detached.
pub fn detect_git_head_info(workspace_paths: &[String], cwd: Option<&str>) -> Option<GitHeadInfo> {
    let start_dir = resolve_start_dir(workspace_paths, cwd)?;
    let (repo_dir, dot_git) = find_git_entry(&start_dir)?;
    let (git_dir, is_worktree) = resolve_git_dir(&repo_dir, &dot_git)?;
    let head_raw = read_bounded_string(&git_dir.join("HEAD"), MAX_HEAD_BYTES)?;
    let line = head_raw.lines().map(str::trim).find(|l| !l.is_empty())?;

    if let Some(ref_rest) = line.strip_prefix("ref:") {
        let target = ref_rest.trim();
        if let Some(branch) = target.strip_prefix("refs/heads/") {
            if !branch.is_empty() {
                return Some(GitHeadInfo {
                    branch: truncate_chars(branch, MAX_BRANCH_CHARS),
                    is_worktree,
                    detached: false,
                });
            }
        }
        let fallback = target.strip_prefix("refs/").unwrap_or(target);
        if !fallback.is_empty() {
            return Some(GitHeadInfo {
                branch: truncate_chars(fallback, MAX_BRANCH_CHARS),
                is_worktree,
                detached: true,
            });
        }
        return None;
    }

    // Detached HEAD commit hash (hex SHA >= 7 chars).
    if line.len() >= 7 && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(GitHeadInfo {
            branch: line[..7].to_ascii_lowercase(),
            is_worktree,
            detached: true,
        });
    }
    None
}

fn push_unique(vec: &mut Vec<String>, seen: &mut HashSet<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    if seen.insert(trimmed.to_string()) {
        vec.push(trimmed.to_string());
    }
}

fn find_repo_root(workspace_paths: &[String], cwd: Option<&str>) -> Option<PathBuf> {
    let start_dir = resolve_start_dir(workspace_paths, cwd)?;
    if let Some((repo_dir, _)) = find_git_entry(&start_dir) {
        Some(repo_dir)
    } else if start_dir.is_dir() {
        Some(start_dir)
    } else {
        None
    }
}

fn has_just_test_target(content: &str) -> bool {
    for line in content.lines() {
        if line.is_empty()
            || line.starts_with(char::is_whitespace)
            || line.starts_with('#')
            || line.starts_with('@')
        {
            continue;
        }
        let code = line.split('#').next().unwrap_or("");
        let Some((lhs, _)) = code.split_once(':') else {
            continue;
        };
        // Skip variable assignment `:=`
        if code
            .find(':')
            .and_then(|i| code.as_bytes().get(i + 1))
            == Some(&b'=')
        {
            continue;
        }
        let first_tok = lhs.split_whitespace().next().unwrap_or("");
        if first_tok == "test" {
            return true;
        }
    }
    false
}

fn has_make_test_target(content: &str) -> bool {
    for line in content.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) || line.starts_with('#') {
            continue;
        }
        let code = line.split('#').next().unwrap_or("");
        let Some((lhs, _)) = code.split_once(':') else {
            continue;
        };
        // Ignore variable assignments like `test := ...` or `test = ...`
        if lhs.contains('=') {
            continue;
        }
        if code
            .find(':')
            .and_then(|i| code.as_bytes().get(i + 1))
            == Some(&b'=')
        {
            continue;
        }
        if lhs.split_whitespace().any(|tok| tok == "test") {
            return true;
        }
    }
    false
}

/// Inspect repository root manifests (pure Rust, bounded reads <= 64 KiB, zero subprocesses)
/// and return deduplicated verification hints (capped at 4) and detected languages.
pub fn detect_repo_verify_hints(workspace_paths: &[String], cwd: Option<&str>) -> RepoVerifyHints {
    let Some(root) = find_repo_root(workspace_paths, cwd) else {
        return RepoVerifyHints::default();
    };

    let mut primary = Vec::new();
    let mut seen_primary = HashSet::new();
    let mut languages = Vec::new();
    let mut seen_langs = HashSet::new();

    // Rust: Cargo.toml
    if root.join("Cargo.toml").is_file() {
        push_unique(&mut primary, &mut seen_primary, "cargo test");
        push_unique(&mut languages, &mut seen_langs, "rust");
    }

    // Python: pyproject.toml / pytest.ini
    let has_pyproject = root.join("pyproject.toml").is_file();
    let has_pytest_ini = root.join("pytest.ini").is_file();
    if has_pyproject || has_pytest_ini {
        push_unique(&mut languages, &mut seen_langs, "python");
        let pytest_cmd = if root.join("uv.lock").is_file() {
            "uv run pytest"
        } else if root.join(".venv").join("bin").join("pytest").is_file() {
            ".venv/bin/pytest"
        } else {
            "pytest"
        };
        push_unique(&mut primary, &mut seen_primary, pytest_cmd);

        let has_ruff = has_pyproject
            || root.join("ruff.toml").is_file()
            || root.join(".ruff.toml").is_file();
        if has_ruff {
            push_unique(&mut primary, &mut seen_primary, "ruff check");
        }
    }

    // JS/TS: package.json
    let pkg_path = root.join("package.json");
    if pkg_path.is_file() {
        push_unique(&mut languages, &mut seen_langs, "js_ts");
        let pm = if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() {
            "bun run"
        } else if root.join("pnpm-lock.yaml").is_file() {
            "pnpm"
        } else if root.join("yarn.lock").is_file() {
            "yarn"
        } else {
            "npm run"
        };
        if let Some(raw) = read_bounded_exact(&pkg_path, MAX_MANIFEST_BYTES) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(scripts) = val.get("scripts").and_then(|v| v.as_object()) {
                    let has_real_script = |key: &str| -> bool {
                        scripts
                            .get(key)
                            .and_then(|v| v.as_str())
                            .map(|s| {
                                let t = s.trim();
                                !t.is_empty() && !t.contains("no test specified")
                            })
                            .unwrap_or(false)
                    };
                    if has_real_script("test") {
                        push_unique(&mut primary, &mut seen_primary, &format!("{} test", pm));
                    }
                    if has_real_script("typecheck") {
                        push_unique(&mut primary, &mut seen_primary, &format!("{} typecheck", pm));
                    } else if has_real_script("type-check") {
                        push_unique(
                            &mut primary,
                            &mut seen_primary,
                            &format!("{} type-check", pm),
                        );
                    }
                    if has_real_script("lint") {
                        push_unique(&mut primary, &mut seen_primary, &format!("{} lint", pm));
                    }
                    if has_real_script("build") {
                        push_unique(&mut primary, &mut seen_primary, &format!("{} build", pm));
                    }
                }
            }
        }
    }

    // Go: go.mod
    if root.join("go.mod").is_file() {
        push_unique(&mut primary, &mut seen_primary, "go test ./...");
        push_unique(&mut languages, &mut seen_langs, "go");
    }

    // Task runners: justfile / Makefile
    for just_name in ["justfile", "Justfile"] {
        let p = root.join(just_name);
        if let Some(content) = read_bounded_string(&p, MAX_MANIFEST_BYTES) {
            if has_just_test_target(&content) {
                push_unique(&mut primary, &mut seen_primary, "just test");
                break;
            }
        }
    }
    for make_name in ["Makefile", "GNUmakefile", "makefile"] {
        let p = root.join(make_name);
        if let Some(content) = read_bounded_string(&p, MAX_MANIFEST_BYTES) {
            if has_make_test_target(&content) {
                push_unique(&mut primary, &mut seen_primary, "make test");
                break;
            }
        }
    }

    primary.truncate(MAX_VERIFY_HINTS);
    RepoVerifyHints { primary, languages }
}

/// Format a compact 1-line workspace context hint:
/// `[context] branch=... | verify=... | phase=...` (with optional `| last_fail=...`),
/// returning `None` if neither git head nor verify hints are detected.
pub fn format_workspace_context_hint(
    workspace_paths: &[String],
    cwd: Option<&str>,
    phase: &str,
    last_failed_cmd: Option<&str>,
) -> Option<String> {
    let git_info = detect_git_head_info(workspace_paths, cwd);
    let hints = detect_repo_verify_hints(workspace_paths, cwd);
    if git_info.is_none() && hints.primary.is_empty() {
        return None;
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(info) = git_info {
        parts.push(format!("branch={}", info.branch));
    }
    if !hints.primary.is_empty() {
        parts.push(format!("verify={}", hints.primary.join(", ")));
    }
    let clean_phase = phase.trim();
    if !clean_phase.is_empty() {
        parts.push(format!("phase={}", clean_phase));
    }
    if let Some(raw_fail) = last_failed_cmd.map(str::trim).filter(|s| !s.is_empty()) {
        let one_line: String = raw_fail
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !one_line.is_empty() {
            parts.push(format!(
                "last_fail={}",
                truncate_chars(&one_line, MAX_LAST_FAIL_CHARS)
            ));
        }
    }

    if parts.is_empty() {
        return None;
    }
    let line = format!("[context] {}", parts.join(" | "));
    Some(truncate_chars(&line, MAX_CONTEXT_HINT_CHARS))
}

/// Infer coarse language family from a file path extension.
pub fn infer_file_language(path: &str) -> Option<&'static str> {
    let normalized = path.trim().replace('\\', "/");
    let ext = Path::new(&normalized)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Some("js_ts"),
        "go" => Some("go"),
        "sh" | "bash" | "zsh" => Some("shell"),
        "tf" | "hcl" => Some("terraform"),
        "java" | "kt" | "kts" => Some("jvm"),
        _ => None,
    }
}

fn tokenize_shell_segment(input: &str) -> Vec<String> {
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
    let clean = tok.replace('\\', "/");
    clean
        .rsplit('/')
        .next()
        .unwrap_or(&clean)
        .to_ascii_lowercase()
}

fn is_plumbing_command(base: &str) -> bool {
    matches!(
        base,
        "cd" | "pushd"
            | "popd"
            | "export"
            | "unset"
            | "set"
            | "true"
            | "echo"
            | "printf"
            | "head"
            | "tail"
            | "tee"
            | "cat"
            | "grep"
            | "rg"
            | "awk"
            | "sed"
            | "wc"
            | "sort"
            | "uniq"
            | "tr"
            | "cut"
            | "pwd"
            | "mkdir"
            | "touch"
            | "git"
            | "ls"
            | "stat"
            | "date"
            | "cp"
            | "mv"
            | "rm"
    )
}

fn is_python_interpreter(base: &str) -> bool {
    base == "python"
        || base == "python3"
        || base
            .strip_prefix("python3.")
            .map(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false)
}

fn python_module_is_verify(tokens: &[String]) -> bool {
    let mut idx = 1usize;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok == "-m" {
            let Some(module) = tokens.get(idx + 1) else {
                return false;
            };
            let mod_lower = module.to_ascii_lowercase();
            return matches!(
                mod_lower.as_str(),
                "unittest"
                    | "pytest"
                    | "mypy"
                    | "ruff"
                    | "flake8"
                    | "pyright"
                    | "py_compile"
                    | "compileall"
            );
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }
    false
}

enum SegmentScope {
    Plumbing,
    Lang(&'static str),
    Universal,
}

fn classify_segment_scope(segment: &str) -> SegmentScope {
    let tokens = tokenize_shell_segment(segment);
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let base = cmd_basename(tok);
        if matches!(base.as_str(), "env" | "command" | "exec" | "time" | "nice") {
            idx += 1;
            continue;
        }
        if matches!(base.as_str(), "npx" | "pnpx" | "bunx") {
            idx += 1;
            // Skip flags like `-y` / `--yes`
            while idx < tokens.len() && tokens[idx].starts_with('-') {
                idx += 1;
            }
            if idx >= tokens.len() {
                return SegmentScope::Lang("js_ts");
            }
            break;
        }
        if matches!(base.as_str(), "uv" | "poetry" | "pipenv" | "pdm" | "hatch")
            && tokens
                .get(idx + 1)
                .map(|t| t == "run")
                .unwrap_or(false)
        {
            idx += 2;
            while idx < tokens.len() && tokens[idx].starts_with('-') {
                idx += 1;
            }
            continue;
        }
        break;
    }

    if idx >= tokens.len() {
        return SegmentScope::Plumbing;
    }

    let rest = &tokens[idx..];
    let base = cmd_basename(&rest[0]);

    if is_plumbing_command(&base) {
        return SegmentScope::Plumbing;
    }

    match base.as_str() {
        "cargo" => SegmentScope::Lang("rust"),
        "pytest" | "py.test" | "ruff" | "mypy" | "pyright" | "basedpyright" | "flake8" | "ty" => {
            SegmentScope::Lang("python")
        }
        b if is_python_interpreter(b) => {
            if python_module_is_verify(rest) {
                SegmentScope::Lang("python")
            } else {
                SegmentScope::Universal
            }
        }
        "tsc" | "eslint" | "vitest" | "jest" | "biome" | "playwright" | "node" | "deno" | "npm"
        | "pnpm" | "yarn" | "bun" => SegmentScope::Lang("js_ts"),
        "go" | "golangci-lint" => SegmentScope::Lang("go"),
        "shellcheck" | "bash" | "sh" => SegmentScope::Lang("shell"),
        "terraform" | "tofu" => SegmentScope::Lang("terraform"),
        "mvn" | "mvnw" | "gradle" | "gradlew" => SegmentScope::Lang("jvm"),
        "make" | "gmake" | "just" | "fast_run_checks" => SegmentScope::Universal,
        _ => SegmentScope::Universal,
    }
}

fn fallback_split_segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in cmd.lines() {
        for semi in line.split(';') {
            for seg in semi.split("&&") {
                let t = seg.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

/// Infer the language scope covered by a verification command.
/// Returns `VerifyScope::Universal` if any segment is `make`/`just`/`fast_run_checks` or
/// an unrecognized runner (e.g., custom scripts or `extra_verify_commands`).
pub fn infer_verify_command_scope(cmd: &str) -> VerifyScope {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return VerifyScope::Universal;
    }
    let segments =
        final_clause_verification_segments(trimmed).unwrap_or_else(|| fallback_split_segments(trimmed));
    if segments.is_empty() {
        return VerifyScope::Universal;
    }

    let mut langs: Vec<&'static str> = Vec::new();
    for seg in segments {
        match classify_segment_scope(&seg) {
            SegmentScope::Plumbing => {}
            SegmentScope::Universal => return VerifyScope::Universal,
            SegmentScope::Lang(lang) => {
                if !langs.contains(&lang) {
                    langs.push(lang);
                }
            }
        }
    }

    if langs.is_empty() {
        VerifyScope::Universal
    } else {
        VerifyScope::Languages(langs)
    }
}

/// Returns `true` if `scope` clears a dirty file at `path`.
/// Non-code / unrecognized file extensions are always covered so docs/manifests don't stay stuck dirty.
pub fn verify_scope_covers_file(scope: &VerifyScope, path: &str) -> bool {
    match scope {
        VerifyScope::Universal => true,
        VerifyScope::Languages(langs) => infer_file_language(path).map_or(true, |l| langs.contains(&l)),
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
                "agentwf-context-{}-{}-{}-{}",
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
    fn detect_git_head_info_normal_detached_and_worktree() {
        // Normal .git directory with branch ref
        let td = TestDir::new("git-normal");
        let repo = td.0.join("repo");
        let nested = repo.join("src").join("deep");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/feat/wave-1\n").unwrap();

        let info = detect_git_head_info(&[nested.to_string_lossy().into_owned()], None).unwrap();
        assert_eq!(
            info,
            GitHeadInfo {
                branch: "feat/wave-1".to_string(),
                is_worktree: false,
                detached: false,
            }
        );

        // Detached SHA
        fs::write(
            repo.join(".git").join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        let det = detect_git_head_info(&[], Some(&nested.to_string_lossy())).unwrap();
        assert_eq!(
            det,
            GitHeadInfo {
                branch: "0123456".to_string(),
                is_worktree: false,
                detached: true,
            }
        );

        // Linked worktree with relative gitdir
        let wt = td.0.join("wt-rel");
        let wt_gitdir = repo.join(".git").join("worktrees").join("wt-rel");
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt-rel\n").unwrap();
        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/swarm-worker\n").unwrap();

        let wt_info = detect_git_head_info(&[wt.to_string_lossy().into_owned()], None).unwrap();
        assert_eq!(
            wt_info,
            GitHeadInfo {
                branch: "swarm-worker".to_string(),
                is_worktree: true,
                detached: false,
            }
        );

        // Linked worktree with absolute gitdir
        let wt_abs = td.0.join("wt-abs");
        fs::create_dir_all(&wt_abs).unwrap();
        fs::write(
            wt_abs.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        let wt_abs_info =
            detect_git_head_info(&[wt_abs.to_string_lossy().into_owned()], None).unwrap();
        assert!(wt_abs_info.is_worktree);
        assert_eq!(wt_abs_info.branch, "swarm-worker");

        // No .git directory -> None
        let empty = TestDir::new("no-git");
        assert_eq!(
            detect_git_head_info(&[empty.0.to_string_lossy().into_owned()], None),
            None
        );
    }

    #[test]
    fn detect_repo_verify_hints_rust_python_js_go_and_task_runners() {
        // Rust + Makefile
        let td_rs = TestDir::new("hints-rs");
        fs::create_dir_all(td_rs.0.join(".git")).unwrap();
        fs::write(td_rs.0.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(td_rs.0.join("Makefile"), "test:\n\tcargo test\n").unwrap();
        let rs = detect_repo_verify_hints(&[td_rs.0.to_string_lossy().into_owned()], None);
        assert_eq!(rs.primary, vec!["cargo test", "make test"]);
        assert_eq!(rs.languages, vec!["rust"]);

        // Python with uv.lock + pyproject.toml
        let td_uv = TestDir::new("hints-uv");
        fs::write(td_uv.0.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(td_uv.0.join("uv.lock"), "").unwrap();
        let uv = detect_repo_verify_hints(&[td_uv.0.to_string_lossy().into_owned()], None);
        assert_eq!(uv.primary, vec!["uv run pytest", "ruff check"]);
        assert_eq!(uv.languages, vec!["python"]);

        // Python with .venv/bin/pytest + pytest.ini (no ruff)
        let td_venv = TestDir::new("hints-venv");
        fs::write(td_venv.0.join("pytest.ini"), "[pytest]\n").unwrap();
        fs::create_dir_all(td_venv.0.join(".venv").join("bin")).unwrap();
        fs::write(td_venv.0.join(".venv").join("bin").join("pytest"), "").unwrap();
        let venv = detect_repo_verify_hints(&[td_venv.0.to_string_lossy().into_owned()], None);
        assert_eq!(venv.primary, vec![".venv/bin/pytest"]);
        assert_eq!(venv.languages, vec!["python"]);

        // JS/TS with pnpm-lock.yaml + 4 scripts + Go + justfile -> capped at 4
        let td_js = TestDir::new("hints-js");
        fs::write(td_js.0.join("pnpm-lock.yaml"), "").unwrap();
        fs::write(
            td_js.0.join("package.json"),
            r#"{"scripts":{"test":"vitest","type-check":"tsc --noEmit","lint":"eslint .","build":"vite build"}}"#,
        )
        .unwrap();
        fs::write(td_js.0.join("go.mod"), "module demo\n").unwrap();
        fs::write(td_js.0.join("justfile"), "test:\n  pnpm test\n").unwrap();
        let js = detect_repo_verify_hints(&[td_js.0.to_string_lossy().into_owned()], None);
        assert_eq!(js.primary.len(), 4);
        assert_eq!(
            js.primary,
            vec!["pnpm test", "pnpm type-check", "pnpm lint", "pnpm build"]
        );
        assert_eq!(js.languages, vec!["js_ts", "go"]);

        // Bun package manager detection
        let td_bun = TestDir::new("hints-bun");
        fs::write(td_bun.0.join("bun.lock"), "").unwrap();
        fs::write(td_bun.0.join("package.json"), r#"{"scripts":{"test":"bun test"}}"#).unwrap();
        let bun = detect_repo_verify_hints(&[td_bun.0.to_string_lossy().into_owned()], None);
        assert_eq!(bun.primary, vec!["bun run test"]);
    }

    #[test]
    fn format_workspace_context_hint_formats_and_truncates_utf8() {
        let empty = TestDir::new("ctx-empty");
        assert_eq!(
            format_workspace_context_hint(&[empty.0.to_string_lossy().into_owned()], None, "explore", None),
            None
        );

        let td = TestDir::new("ctx-full");
        fs::create_dir_all(td.0.join(".git")).unwrap();
        fs::write(td.0.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(td.0.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let hint = format_workspace_context_hint(
            &[td.0.to_string_lossy().into_owned()],
            None,
            "verify",
            Some("cargo test --lib"),
        )
        .unwrap();
        assert_eq!(
            hint,
            "[context] branch=main | verify=cargo test | phase=verify | last_fail=cargo test --lib"
        );
        assert!(hint.chars().count() <= 280);

        // Long Unicode failure truncates safely on char boundary
        let long_branch = "기능/".repeat(80);
        fs::write(
            td.0.join(".git").join("HEAD"),
            format!("ref: refs/heads/{}\n", long_branch),
        )
        .unwrap();
        let truncated = format_workspace_context_hint(
            &[td.0.to_string_lossy().into_owned()],
            None,
            "implement",
            Some(&"실패명령어 ".repeat(40)),
        )
        .unwrap();
        assert!(truncated.starts_with("[context] "));
        assert!(truncated.chars().count() <= 280);
    }

    #[test]
    fn infer_file_language_and_verify_scope() {
        assert_eq!(infer_file_language("src/lib.rs"), Some("rust"));
        assert_eq!(infer_file_language("app/main.py"), Some("python"));
        assert_eq!(infer_file_language("types.pyi"), Some("python"));
        assert_eq!(infer_file_language("web/App.tsx"), Some("js_ts"));
        assert_eq!(infer_file_language("pkg/index.mts"), Some("js_ts"));
        assert_eq!(infer_file_language("cmd/server.go"), Some("go"));
        assert_eq!(infer_file_language("scripts/ci.sh"), Some("shell"));
        assert_eq!(infer_file_language("infra/main.tf"), Some("terraform"));
        assert_eq!(infer_file_language("src/Main.kt"), Some("jvm"));
        assert_eq!(infer_file_language("README.md"), None);
        assert_eq!(infer_file_language("Cargo.toml"), None);

        assert_eq!(
            infer_verify_command_scope("cd repo && cargo test --quiet"),
            VerifyScope::Languages(vec!["rust"])
        );
        assert_eq!(
            infer_verify_command_scope("set -o pipefail; cargo test 2>&1 | tail -5"),
            VerifyScope::Languages(vec!["rust"])
        );
        assert_eq!(
            infer_verify_command_scope("uv run pytest && ruff check ."),
            VerifyScope::Languages(vec!["python"])
        );
        assert_eq!(
            infer_verify_command_scope("python3 -m unittest discover"),
            VerifyScope::Languages(vec!["python"])
        );
        assert_eq!(
            infer_verify_command_scope("cargo test && pnpm typecheck"),
            VerifyScope::Languages(vec!["rust", "js_ts"])
        );
        assert_eq!(
            infer_verify_command_scope("set -euo pipefail\ncargo test\ngit status"),
            VerifyScope::Languages(vec!["rust"])
        );
        assert_eq!(
            infer_verify_command_scope("go test ./..."),
            VerifyScope::Languages(vec!["go"])
        );
        assert_eq!(
            infer_verify_command_scope("bash -n scripts/deploy.sh"),
            VerifyScope::Languages(vec!["shell"])
        );
        assert_eq!(
            infer_verify_command_scope("terraform validate"),
            VerifyScope::Languages(vec!["terraform"])
        );
        assert_eq!(
            infer_verify_command_scope("./gradlew test"),
            VerifyScope::Languages(vec!["jvm"])
        );

        // Universal runners & custom scripts
        for universal in [
            "make test",
            "just test",
            "fast_run_checks",
            "./scripts/verify.sh",
            "cargo test && just test",
            "python3 scripts/custom_check.py",
        ] {
            assert_eq!(
                infer_verify_command_scope(universal),
                VerifyScope::Universal,
                "expected Universal for: {}",
                universal
            );
        }

        // Scope coverage
        let rust_only = VerifyScope::Languages(vec!["rust"]);
        assert!(verify_scope_covers_file(&rust_only, "src/state.rs"));
        assert!(verify_scope_covers_file(&rust_only, "README.md"));
        assert!(!verify_scope_covers_file(&rust_only, "scripts/eval.py"));
        assert!(!verify_scope_covers_file(&rust_only, "web/app.ts"));
        assert!(verify_scope_covers_file(&VerifyScope::Universal, "scripts/eval.py"));
    }
}
