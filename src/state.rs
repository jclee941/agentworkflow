//! Atomic per-conversation Boulder state store and turn-debounce helpers.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_CONTINUATIONS: usize = 3;
pub const MAX_VERIFICATION_HISTORY: usize = 20;
pub const MAX_PENDING_VERIFICATIONS: usize = 16;
const MAX_EDITED_THIS_TURN: usize = 64;
const MAX_LAST_USER_INPUT_CHARS: usize = 512;
const MAX_PLAN_STEPS: usize = 32;
const MAX_COMPOUND_NOTES: usize = 8;
const MAX_COMPOUND_NOTE_CHARS: usize = 160;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_mode() -> String {
    "idle".to_string()
}

fn default_max_continuations() -> usize {
    DEFAULT_MAX_CONTINUATIONS
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Truncate on UTF-8 char boundaries (safe for Korean/Unicode text).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

/// Normalize an already-extracted prompt for bounded storage in `BoulderState.last_user_input`.
pub fn normalize_turn_input(input: &str) -> String {
    truncate_chars(input.trim(), MAX_LAST_USER_INPUT_CHARS)
}

/// Stable 64-bit FNV-1a fingerprint plus char count of an already-extracted prompt (zero deps).
pub fn fingerprint_turn_input(input: &str) -> String {
    let trimmed = input.trim();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in trimmed.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:{:016x}", trimmed.chars().count(), hash)
}

fn has_parent_dir_component(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    norm.split('/').any(|seg| seg == "..")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadStatus {
    Ok,
    Missing,
    Corrupt,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChecklistItem {
    pub id: String,
    pub title: String,
    pub done: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VerificationRecord {
    pub command: String,
    pub ok: bool,
    pub error: String,
    pub at: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PendingVerification {
    pub session_id: String,
    pub command: String,
    pub started_at: f64,
}

pub use crate::pr::PrTracking;
pub type PrState = PrTracking;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BoulderState {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub conversation_id: String,
    pub workspace_paths: Vec<String>,
    pub goal: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub active: bool,
    pub checklist: Vec<ChecklistItem>,
    pub dirty_files: Vec<String>,
    pub verifications: Vec<VerificationRecord>,
    #[serde(default)]
    pub pending_verifications: Vec<PendingVerification>,
    pub last_verified_at: Option<f64>,
    pub last_verified_command: String,
    pub last_verification_ok: Option<bool>,
    pub last_edit_at: Option<f64>,
    pub continuation_count: usize,
    #[serde(default = "default_max_continuations")]
    pub max_continuations: usize,
    pub pending_continuation: bool,
    pub paused: bool,
    pub last_user_input: String,
    #[serde(default)]
    pub last_user_input_hash: String,
    #[serde(default)]
    pub last_turn_id: String,
    pub turn_intent: String,
    pub turn_read_only: bool,
    pub pr: PrTracking,
    pub issues: crate::github::IssueTracking,
    pub swarm: crate::swarm::SwarmTracking,
    pub plan_file: String,
    pub edited_this_turn: Vec<String>,
    pub active_blockers: Vec<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub plan_steps: Vec<ChecklistItem>,
    #[serde(default)]
    pub dynamic_promoted: bool,
    #[serde(default)]
    pub promotion_hint_pending: bool,
    #[serde(default)]
    pub turn_is_harness_notification: bool,
    #[serde(default)]
    pub context_rot_warned_step: usize,
    #[serde(default)]
    pub quality_warned_fingerprint: String,
    #[serde(default)]
    pub compound_notes: Vec<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

impl BoulderState {
    /// Compare `raw` against the stored turn input using the full-text fingerprint
    /// when present, falling back to normalized prefix equality for legacy states.
    pub fn matches_turn_input(&self, raw: &str) -> bool {
        if !self.last_user_input_hash.is_empty() {
            self.last_user_input_hash == fingerprint_turn_input(raw)
        } else {
            self.last_user_input == normalize_turn_input(raw)
        }
    }

    /// Derive the current workflow phase from live state signals:
    /// `"done" | "ship" | "review" | "verify" | "implement" | "plan" | "explore"`.
    pub fn compute_phase(&self) -> &'static str {
        let pr_state = crate::pr::parse_pr_state(&self.pr.state);
        let review_status = crate::pr::parse_review_status(&self.pr.review_status);
        let has_dirty = self.dirty_files.iter().any(|p| !p.trim().is_empty());
        let has_pending_verify = !self.pending_verifications.is_empty();
        let last_verify_failed = self.last_verification_ok == Some(false);
        let has_unlanded = !self.swarm.unlanded_done_workers().is_empty();
        let has_in_flight_swarm = self.swarm.has_in_flight_async();
        let has_pending_checklist =
            self.checklist.iter().any(|i| !i.done) || self.plan_steps.iter().any(|i| !i.done);
        let has_plan = !self.plan_file.trim().is_empty() || !self.plan_steps.is_empty();
        let has_any_edits = self.last_edit_at.is_some() || !self.edited_this_turn.is_empty();

        if pr_state == Some("OPEN") {
            if has_dirty || last_verify_failed || has_pending_verify {
                return "verify";
            }
            if review_status == Some("changes_requested") || self.swarm.verifier_failed {
                return "implement";
            }
            if review_status == Some("pending") {
                return "review";
            }
            if review_status == Some("approved") || self.pr.auto_merge_enabled {
                return "ship";
            }
            return "review";
        }

        if self.swarm.verifier_failed || has_in_flight_swarm || has_unlanded {
            return "implement";
        }
        if has_dirty || last_verify_failed || has_pending_verify {
            return "verify";
        }
        if review_status == Some("pending") {
            return "review";
        }
        if review_status == Some("changes_requested") {
            return "implement";
        }
        if has_pending_checklist {
            return if has_any_edits { "implement" } else { "plan" };
        }
        if matches!(pr_state, Some("MERGED") | Some("CLOSED")) {
            return "done";
        }
        if self.last_verification_ok == Some(true) {
            return if self.active { "ship" } else { "done" };
        }
        if has_plan && !has_any_edits {
            return "plan";
        }
        if !self.turn_read_only && (self.active || has_any_edits || !self.goal.trim().is_empty()) {
            return "implement";
        }
        "explore"
    }

    /// Reconcile stale pre-merge blockers when a PR settles (`merged == true` or closed).
    pub fn reconcile_on_pr_settled(&mut self, merged: bool) {
        if merged {
            for worker in &mut self.swarm.workers {
                let isolated = matches!(
                    worker.workspace.trim().to_ascii_lowercase().as_str(),
                    "share" | "branch"
                );
                if !crate::swarm::is_helper_worker_name(&worker.name)
                    && isolated
                    && (worker.status == "done" || worker.status == "killed")
                {
                    worker.landed = true;
                }
            }
            self.dirty_files.clear();
            self.pending_verifications.clear();
            self.active_blockers.clear();
            if self.last_verification_ok == Some(false) {
                self.last_verification_ok = None;
            }
            self.swarm.verifier_failed = false;
            self.phase = "done".to_string();
            let has_pending_checklist = self.checklist.iter().any(|i| !i.done)
                || self.plan_steps.iter().any(|i| !i.done);
            if !has_pending_checklist {
                self.active = false;
                self.last_edit_at = None;
            }
        } else {
            self.active_blockers.clear();
            let has_pending_work = self.checklist.iter().any(|i| !i.done)
                || self.plan_steps.iter().any(|i| !i.done)
                || self.dirty_files.iter().any(|p| !p.trim().is_empty())
                || !self.pending_verifications.is_empty()
                || !self.swarm.unlanded_done_workers().is_empty()
                || self.swarm.has_in_flight_async();
            if !has_pending_work {
                self.phase = "done".to_string();
            }
        }
    }

    /// Record a deduplicated single-line compound learning note (capped at 8, truncated to 160 chars).
    pub fn record_compound_note(&mut self, note: &str) {
        let cleaned = note
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.is_empty() {
            return;
        }
        let truncated = truncate_chars(&cleaned, MAX_COMPOUND_NOTE_CHARS);
        if self.compound_notes.iter().any(|n| n == &truncated) {
            return;
        }
        self.compound_notes.push(truncated);
        if self.compound_notes.len() > MAX_COMPOUND_NOTES {
            let drop_n = self.compound_notes.len() - MAX_COMPOUND_NOTES;
            self.compound_notes.drain(0..drop_n);
        }
    }
}

impl Default for BoulderState {
    fn default() -> Self {
        let now = now_secs();
        Self {
            schema_version: SCHEMA_VERSION,
            conversation_id: "default".to_string(),
            workspace_paths: Vec::new(),
            goal: String::new(),
            mode: default_mode(),
            active: false,
            checklist: Vec::new(),
            dirty_files: Vec::new(),
            verifications: Vec::new(),
            pending_verifications: Vec::new(),
            last_verified_at: None,
            last_verified_command: String::new(),
            last_verification_ok: None,
            last_edit_at: None,
            continuation_count: 0,
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
            pending_continuation: false,
            paused: false,
            last_user_input: String::new(),
            last_user_input_hash: String::new(),
            last_turn_id: String::new(),
            turn_intent: String::new(),
            turn_read_only: false,
            pr: PrTracking::default(),
            issues: crate::github::IssueTracking::default(),
            swarm: crate::swarm::SwarmTracking::default(),
            plan_file: String::new(),
            edited_this_turn: Vec::new(),
            active_blockers: Vec::new(),
            phase: String::new(),
            plan_steps: Vec::new(),
            dynamic_promoted: false,
            promotion_hint_pending: false,
            turn_is_harness_notification: false,
            context_rot_warned_step: 0,
            quality_warned_fingerprint: String::new(),
            compound_notes: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }
}

pub fn default_state(conversation_id: &str, workspace_paths: Option<&[String]>) -> BoulderState {
    let mut state = BoulderState::default();
    state.conversation_id = sanitize_conversation_id(conversation_id);
    if let Some(paths) = workspace_paths {
        state.workspace_paths = paths
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
    }
    state
}

fn resolve_state_dir_from(
    explicit: Option<&Path>,
    env_state_dir: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    plugin_data: Option<&str>,
) -> PathBuf {
    if let Some(dir) = explicit {
        if !dir.as_os_str().is_empty() {
            return dir.to_path_buf();
        }
    }
    if let Some(trimmed) = env_state_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(trimmed);
    }
    if let Some(trimmed) = xdg_state_home.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed).join("agentworkflow").join("state");
        }
    }
    if let Some(trimmed) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(trimmed)
            .join(".local")
            .join("state")
            .join("agentworkflow")
            .join("state");
    }
    if let Some(trimmed) = plugin_data.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(trimmed).join("state");
    }
    PathBuf::from(".")
        .join(".local")
        .join("state")
        .join("agentworkflow")
        .join("state")
}

/// Resolve state directory: explicit > AGENTWORKFLOW_STATE_DIR > XDG_STATE_HOME > HOME/.local/state > PLUGIN_DATA/state fallback.
pub fn resolve_state_dir(explicit: Option<&Path>) -> PathBuf {
    let env_state_dir = env::var("AGENTWORKFLOW_STATE_DIR").ok();
    let xdg_state_home = env::var("XDG_STATE_HOME").ok();
    let home = env::var("HOME").ok();
    let plugin_data = env::var("PLUGIN_DATA").ok();
    resolve_state_dir_from(
        explicit,
        env_state_dir.as_deref(),
        xdg_state_home.as_deref(),
        home.as_deref(),
        plugin_data.as_deref(),
    )
}

/// Sanitize conversationId into a single safe filename component (prevents path traversal).
pub fn sanitize_conversation_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    let mut out = String::with_capacity(trimmed.len().min(128));
    let mut dot_run = 0usize;
    for ch in trimmed.chars() {
        let safe = ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-';
        if safe {
            if ch == '.' {
                dot_run += 1;
                if dot_run == 1 {
                    out.push('.');
                } else if dot_run == 2 {
                    // Collapse consecutive '..' into a single '_'.
                    out.pop();
                    out.push('_');
                }
            } else {
                dot_run = 0;
                out.push(ch);
            }
        } else {
            dot_run = 0;
            out.push('_');
        }
    }
    let stripped = out.trim_matches('.');
    let truncated = truncate_chars(stripped, 128);
    let final_str = truncated.trim_end_matches('.');
    if final_str.is_empty()
        || final_str == "."
        || final_str == ".."
        || !final_str.chars().any(|c| c.is_ascii_alphanumeric())
    {
        "default".to_string()
    } else if final_str.starts_with('_') {
        truncate_chars(&format!("conv{}", final_str), 128)
    } else {
        final_str.to_string()
    }
}

/// Write JSON atomically via a unique temp file in the same directory and `fs::rename`.
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let payload = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let tmp_path = parent.join(format!(
        "{}.{}.{}.{}.tmp",
        file_name,
        std::process::id(),
        now_nanos(),
        seq
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res: io::Result<()> = (|| {
        let mut file: File = opts.open(&tmp_path)?;
        file.write_all(&payload)?;
        file.write_all(b"\n")?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn read_json_object(path: &Path) -> (Option<Value>, LoadStatus) {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (None, LoadStatus::Missing),
        Err(_) => return (None, LoadStatus::Corrupt),
    };
    if raw.trim().is_empty() {
        return (None, LoadStatus::Corrupt);
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(val) if val.is_object() => (Some(val), LoadStatus::Ok),
        _ => (None, LoadStatus::Corrupt),
    }
}

const LOCK_MAX_ATTEMPTS: usize = 12;
const LOCK_RETRY_MS: u64 = 1;
const LOCK_STALE_SECS: u64 = 5;
const LOCK_MAX_STALE_BREAKS: usize = 2;

/// RAII inter-process lockfile (`O_CREAT | O_EXCL` + `Drop` cleanup).
pub struct FileLock {
    path: PathBuf,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lock_path_for(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn is_stale_lock(lock_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(mtime)
        .map(|age| age > Duration::from_secs(LOCK_STALE_SECS))
        .unwrap_or(false)
}

fn open_lock_file(lock_path: &Path) -> io::Result<FileLock> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(lock_path)?;
    let _ = write!(file, "{}", std::process::id());
    Ok(FileLock {
        path: lock_path.to_path_buf(),
    })
}

/// Non-blocking single-attempt lockfile acquisition (+1 stale-lock break if `mtime > 5s`).
/// Never sleeps, keeping hook telemetry strictly fail-open and low-latency under contention.
pub fn try_acquire_lock(target: &Path) -> Option<FileLock> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if fs::create_dir_all(parent).is_err() {
        return None;
    }
    let lock_path = lock_path_for(target);
    match open_lock_file(&lock_path) {
        Ok(lock) => Some(lock),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if is_stale_lock(&lock_path) {
                let _ = fs::remove_file(&lock_path);
                return open_lock_file(&lock_path).ok();
            }
            None
        }
        Err(_) => None,
    }
}

/// Acquire an exclusive advisory lockfile for `target` (fail-open `None` on timeout/IO error).
pub fn acquire_lock(target: &Path) -> Option<FileLock> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if fs::create_dir_all(parent).is_err() {
        return None;
    }
    let lock_path = lock_path_for(target);
    let mut stale_breaks = 0usize;

    for attempt in 0..LOCK_MAX_ATTEMPTS {
        match open_lock_file(&lock_path) {
            Ok(lock) => return Some(lock),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if stale_breaks < LOCK_MAX_STALE_BREAKS && is_stale_lock(&lock_path) {
                    let _ = fs::remove_file(&lock_path);
                    stale_breaks += 1;
                    continue;
                }
                if attempt + 1 < LOCK_MAX_ATTEMPTS {
                    thread::sleep(Duration::from_millis(LOCK_RETRY_MS));
                }
            }
            Err(_) => return None,
        }
    }
    None
}

fn parse_owned_state_value(val: Value, expected_safe_id: &str) -> Option<BoulderState> {
    let obj = val.as_object()?;
    if obj.get("schema_version").and_then(|v| v.as_u64()) != Some(SCHEMA_VERSION as u64) {
        return None;
    }
    let raw_cid = obj.get("conversation_id").and_then(|v| v.as_str())?;
    if raw_cid.trim().is_empty() || sanitize_conversation_id(raw_cid) != expected_safe_id {
        return None;
    }
    let mut state = serde_json::from_value::<BoulderState>(val).ok()?;
    state.conversation_id = expected_safe_id.to_string();
    if state.max_continuations == 0 {
        state.max_continuations = DEFAULT_MAX_CONTINUATIONS;
    }
    if state.mode.trim().is_empty() {
        state.mode = default_mode();
    }
    Some(state)
}

fn is_owned_state_file(path: &Path, expected_safe_id: &str) -> bool {
    let (Some(Value::Object(obj)), LoadStatus::Ok) = read_json_object(path) else {
        return false;
    };
    if obj.get("schema_version").and_then(|v| v.as_u64()) != Some(SCHEMA_VERSION as u64) {
        return false;
    }
    let Some(raw_cid) = obj.get("conversation_id").and_then(|v| v.as_str()) else {
        return false;
    };
    if raw_cid.trim().is_empty() || sanitize_conversation_id(raw_cid) != expected_safe_id {
        return false;
    }
    obj.get("dirty_files").map(|v| v.is_array()).unwrap_or(false)
        && obj.get("checklist").map(|v| v.is_array()).unwrap_or(false)
        && obj.get("paused").map(|v| v.is_boolean()).unwrap_or(false)
}

fn resolve_legacy_plugin_data_state_dir(
    explicit: Option<&Path>,
    resolved: &Path,
) -> Option<PathBuf> {
    if explicit.map(|p| !p.as_os_str().is_empty()).unwrap_or(false) {
        return None;
    }
    if env::var("AGENTWORKFLOW_STATE_DIR")
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    let pd = env::var("PLUGIN_DATA").ok()?;
    let trimmed = pd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let legacy = PathBuf::from(trimmed).join("state");
    if legacy == resolved {
        return None;
    }
    Some(legacy)
}

#[derive(Debug, Clone)]
pub struct BoulderStore {
    state_dir: PathBuf,
    legacy_state_dir: Option<PathBuf>,
}

impl BoulderStore {
    pub fn new(state_dir: Option<&Path>) -> Self {
        let resolved = resolve_state_dir(state_dir);
        let legacy_state_dir = resolve_legacy_plugin_data_state_dir(state_dir, &resolved);
        Self {
            state_dir: resolved,
            legacy_state_dir,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_legacy(state_dir: &Path, legacy_state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            legacy_state_dir: Some(legacy_state_dir.to_path_buf()),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn path_for(&self, conversation_id: &str) -> PathBuf {
        let safe_id = sanitize_conversation_id(conversation_id);
        self.state_dir.join(format!("{}.json", safe_id))
    }

    pub fn lock_for(&self, conversation_id: &str) -> Option<FileLock> {
        acquire_lock(&self.path_for(conversation_id))
    }

    pub fn exists(&self, conversation_id: &str) -> bool {
        self.path_for(conversation_id).is_file()
    }

    /// Load state fail-open: never panics; returns `Corrupt` on invalid JSON, mismatch, or I/O failure.
    /// Non-destructively migrates a valid matching session from legacy `PLUGIN_DATA/state` when absent.
    pub fn load(&self, conversation_id: &str) -> (BoulderState, LoadStatus) {
        let safe_id = sanitize_conversation_id(conversation_id);
        let path = self.state_dir.join(format!("{}.json", safe_id));
        let (maybe_val, status) = read_json_object(&path);
        match (maybe_val, status) {
            (Some(val), LoadStatus::Ok) => match parse_owned_state_value(val, &safe_id) {
                Some(state) => (state, LoadStatus::Ok),
                None => (default_state(&safe_id, None), LoadStatus::Corrupt),
            },
            (_, LoadStatus::Missing) => {
                if let Some(legacy_dir) = &self.legacy_state_dir {
                    let legacy_path = legacy_dir.join(format!("{}.json", safe_id));
                    if let (Some(val), LoadStatus::Ok) = read_json_object(&legacy_path) {
                        if let Some(mut state) = parse_owned_state_value(val, &safe_id) {
                            let _ = atomic_write_json(&path, &state);
                            state.conversation_id = safe_id;
                            return (state, LoadStatus::Ok);
                        }
                    }
                }
                (default_state(&safe_id, None), LoadStatus::Missing)
            }
            (_, st) => (default_state(&safe_id, None), st),
        }
    }

    pub fn save(&self, state: &mut BoulderState) -> io::Result<PathBuf> {
        let safe_id = sanitize_conversation_id(&state.conversation_id);
        state.conversation_id = safe_id.clone();
        state.schema_version = SCHEMA_VERSION;
        state.updated_at = now_secs();
        let path = self.state_dir.join(format!("{}.json", safe_id));
        atomic_write_json(&path, state)?;
        Ok(path)
    }

    pub fn init_boulder(
        &self,
        conversation_id: &str,
        goal: &str,
        checklist: &[String],
        mode: &str,
        max_continuations: usize,
        workspace_paths: &[String],
    ) -> io::Result<BoulderState> {
        self.init_boulder_with_plan(
            conversation_id,
            goal,
            checklist,
            mode,
            max_continuations,
            workspace_paths,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn init_boulder_with_plan(
        &self,
        conversation_id: &str,
        goal: &str,
        checklist: &[String],
        mode: &str,
        max_continuations: usize,
        workspace_paths: &[String],
        plan_file: Option<&str>,
    ) -> io::Result<BoulderState> {
        let _lock = self.lock_for(conversation_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "failed to acquire state lock")
        })?;
        let mut state = default_state(conversation_id, Some(workspace_paths));
        state.goal = goal.trim().to_string();
        state.mode = if mode.trim().is_empty() {
            "boulder".to_string()
        } else {
            mode.trim().to_string()
        };
        state.active = true;
        state.max_continuations = if max_continuations >= 1 {
            max_continuations
        } else {
            DEFAULT_MAX_CONTINUATIONS
        };
        if let Some(pf) = plan_file.map(str::trim).filter(|s| !s.is_empty()) {
            state.plan_file = pf.to_string();
        }
        state.checklist = checklist
            .iter()
            .filter_map(|title| {
                let t = title.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            })
            .enumerate()
            .map(|(idx, title)| ChecklistItem {
                id: format!("item-{}", idx + 1),
                title,
                done: false,
            })
            .collect();
        self.save(&mut state)?;
        Ok(state)
    }

    /// Bind or clear `state.plan_file` atomically under `FileLock`. Refuses to overwrite corrupt state.
    pub fn set_plan_file(
        &self,
        conversation_id: &str,
        plan_file: &str,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        state.plan_file = plan_file.trim().to_string();
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Apply a GitHub issue event atomically under `FileLock`. Refuses to overwrite corrupt state.
    pub fn apply_issue_event(
        &self,
        conversation_id: &str,
        event: crate::github::IssueToolEvent,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        crate::github::apply_issue_event(&mut state.issues, event);
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Clear `state.issues` atomically under `FileLock`. Refuses to overwrite corrupt state.
    pub fn clear_issues(&self, conversation_id: &str) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        if status == LoadStatus::Missing {
            return (state, LoadStatus::Missing);
        }
        state.issues = crate::github::IssueTracking::default();
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Apply a swarm/delegate/board event atomically under `FileLock`. Refuses to overwrite corrupt state.
    pub fn apply_swarm_event(
        &self,
        conversation_id: &str,
        event: crate::swarm::SwarmToolEvent,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        crate::swarm::apply_swarm_event(&mut state.swarm, event);
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Clear `state.swarm` atomically under `FileLock`. Refuses to overwrite corrupt state.
    pub fn clear_swarm(&self, conversation_id: &str) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        if status == LoadStatus::Missing {
            return (state, LoadStatus::Missing);
        }
        state.swarm = crate::swarm::SwarmTracking::default();
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Record unique edited paths into `dirty_files`. Refuses to overwrite corrupt state.
    pub fn record_edit(
        &self,
        conversation_id: &str,
        file_paths: &[String],
        workspace_paths: Option<&[String]>,
    ) -> (BoulderState, LoadStatus) {
        self.record_edit_with_input(conversation_id, file_paths, workspace_paths, None)
    }

    /// Record unique edited paths, auto-bind plan files, track `edited_this_turn`,
    /// and backfill `last_user_input` on single-turn edits where `PreInvocation` did not run.
    /// Refuses to overwrite corrupt state.
    pub fn record_edit_with_input(
        &self,
        conversation_id: &str,
        file_paths: &[String],
        workspace_paths: Option<&[String]>,
        last_user_input: Option<&str>,
    ) -> (BoulderState, LoadStatus) {
        self.record_edit_with_options(
            conversation_id,
            file_paths,
            workspace_paths,
            last_user_input,
            true,
        )
    }

    /// Record unique edited paths with optional dynamic read-only -> edit promotion.
    /// Refuses to overwrite corrupt state.
    pub fn record_edit_with_options(
        &self,
        conversation_id: &str,
        file_paths: &[String],
        workspace_paths: Option<&[String]>,
        last_user_input: Option<&str>,
        auto_promote: bool,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        let mut seen: HashSet<String> = state
            .dirty_files
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        state.dirty_files.retain(|p| !p.trim().is_empty());
        let mut seen_turn: HashSet<String> = state
            .edited_this_turn
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        state.edited_this_turn.retain(|p| !p.trim().is_empty());
        let mut had_non_empty = false;
        for raw in file_paths {
            let cleaned = raw.trim();
            if !cleaned.is_empty() {
                had_non_empty = true;
                if seen.insert(cleaned.to_string()) {
                    state.dirty_files.push(cleaned.to_string());
                }
                if seen_turn.insert(cleaned.to_string()) {
                    state.edited_this_turn.push(cleaned.to_string());
                }
                if crate::plan::is_plan_file_path(cleaned) && !has_parent_dir_component(cleaned) {
                    state.plan_file = cleaned.to_string();
                }
            }
        }
        if state.edited_this_turn.len() > MAX_EDITED_THIS_TURN {
            let drop_n = state.edited_this_turn.len() - MAX_EDITED_THIS_TURN;
            state.edited_this_turn.drain(0..drop_n);
        }
        if had_non_empty {
            let now = now_secs();
            state.last_edit_at = Some(now);
            if crate::pr::parse_review_status(&state.pr.review_status) == Some("approved") {
                state.pr.review_status.clear();
                state.pr.review_task_id.clear();
                state.pr.updated_at = now;
            }
            if state.swarm.verifier_passed {
                state.swarm.verifier_passed = false;
                state.swarm.verifier_failed = false;
                state.swarm.updated_at = now;
            }
            state.pending_verifications.clear();
            if auto_promote && state.turn_read_only {
                state.turn_read_only = false;
                state.dynamic_promoted = true;
                state.promotion_hint_pending = true;
                if state.turn_intent.is_empty() || state.turn_intent == "read_only" {
                    state.turn_intent = "single".to_string();
                }
                state.phase = "implement".to_string();
            } else {
                state.phase = state.compute_phase().to_string();
            }
        }
        if state.last_user_input.is_empty() {
            if let Some(trimmed) = last_user_input.map(str::trim).filter(|s| !s.is_empty()) {
                state.last_user_input = normalize_turn_input(trimmed);
                state.last_user_input_hash = fingerprint_turn_input(trimmed);
                if state.turn_intent.is_empty() {
                    state.turn_intent = "single".to_string();
                }
            }
        }
        if let Some(ws) = workspace_paths {
            let cleaned_ws: Vec<String> = ws
                .iter()
                .filter(|p| !p.trim().is_empty())
                .cloned()
                .collect();
            if !cleaned_ws.is_empty() {
                state.workspace_paths = cleaned_ws;
            }
        }
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Record verification result; clears `dirty_files` covered by `scope` on pass.
    /// Refuses to overwrite corrupt state.
    pub fn record_verification_scoped(
        &self,
        conversation_id: &str,
        command: &str,
        ok: bool,
        error: &str,
        scope: &crate::context::VerifyScope,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        let now = now_secs();
        let cmd_str = truncate_chars(command, 240);
        let err_str = truncate_chars(error, 200);
        state.verifications.push(VerificationRecord {
            command: cmd_str.clone(),
            ok,
            error: err_str,
            at: now,
        });
        if state.verifications.len() > MAX_VERIFICATION_HISTORY {
            let drop_n = state.verifications.len() - MAX_VERIFICATION_HISTORY;
            state.verifications.drain(0..drop_n);
        }
        state.last_verification_ok = Some(ok);
        if ok {
            state.last_verified_at = Some(now);
            state.last_verified_command = cmd_str;
            state
                .dirty_files
                .retain(|path| !crate::context::verify_scope_covers_file(scope, path));
        }
        state.phase = state.compute_phase().to_string();
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Record verification result; clears all `dirty_files` on pass. Refuses to overwrite corrupt state.
    pub fn record_verification(
        &self,
        conversation_id: &str,
        command: &str,
        ok: bool,
        error: &str,
    ) -> (BoulderState, LoadStatus) {
        self.record_verification_scoped(
            conversation_id,
            command,
            ok,
            error,
            &crate::context::VerifyScope::Universal,
        )
    }

    /// Record structured plan steps (bounded max 32 items) and refresh `state.phase`.
    /// Refuses to overwrite corrupt state.
    pub fn record_plan_steps(
        &self,
        conversation_id: &str,
        steps: Vec<ChecklistItem>,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        let cleaned: Vec<ChecklistItem> = steps
            .into_iter()
            .filter_map(|item| {
                let title = truncate_chars(item.title.trim(), 200);
                if title.is_empty() {
                    return None;
                }
                let id = truncate_chars(item.id.trim(), 64);
                Some((id, title, item.done))
            })
            .take(MAX_PLAN_STEPS)
            .enumerate()
            .map(|(idx, (id, title, done))| ChecklistItem {
                id: if id.is_empty() {
                    format!("step-{}", idx + 1)
                } else {
                    id
                },
                title,
                done,
            })
            .collect();
        state.plan_steps = cleaned;
        state.phase = state.compute_phase().to_string();
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Record an in-flight asynchronous verification command without touching `dirty_files`
    /// or `last_verification_ok`. Refuses to overwrite corrupt state.
    pub fn record_pending_verification(
        &self,
        conversation_id: &str,
        session_id: &str,
        command: &str,
    ) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        let sid = truncate_chars(session_id.trim(), 64);
        if sid.is_empty() {
            return (state, LoadStatus::Ok);
        }
        let cmd = truncate_chars(command.trim(), 240);
        state.pending_verifications.retain(|p| p.session_id != sid);
        state.pending_verifications.push(PendingVerification {
            session_id: sid,
            command: cmd,
            started_at: now_secs(),
        });
        if state.pending_verifications.len() > MAX_PENDING_VERIFICATIONS {
            let drop_n = state.pending_verifications.len() - MAX_PENDING_VERIFICATIONS;
            state.pending_verifications.drain(0..drop_n);
        }
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Complete a tracked pending verification by `session_id`.
    /// Returns `None` on corrupt state, empty/unknown `session_id`, or stale passing completion.
    pub fn complete_pending_verification(
        &self,
        conversation_id: &str,
        session_id: &str,
        ok: bool,
        error: &str,
    ) -> Option<(BoulderState, LoadStatus)> {
        let sid = truncate_chars(session_id.trim(), 64);
        if sid.is_empty() {
            return None;
        }
        let _lock = self.lock_for(conversation_id)?;
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return None;
        }
        let pos = state
            .pending_verifications
            .iter()
            .position(|p| p.session_id == sid)?;
        let pending = state.pending_verifications.remove(pos);
        if ok
            && state
                .last_edit_at
                .map(|edit_at| pending.started_at < edit_at)
                .unwrap_or(false)
        {
            let _ = self.save(&mut state);
            return None;
        }
        let now = now_secs();
        let err_str = truncate_chars(error, 200);
        state.verifications.push(VerificationRecord {
            command: pending.command.clone(),
            ok,
            error: err_str,
            at: now,
        });
        if state.verifications.len() > MAX_VERIFICATION_HISTORY {
            let drop_n = state.verifications.len() - MAX_VERIFICATION_HISTORY;
            state.verifications.drain(0..drop_n);
        }
        state.last_verification_ok = Some(ok);
        if ok {
            let scope = crate::context::infer_verify_command_scope(&pending.command);
            state.last_verified_at = Some(now);
            state.last_verified_command = pending.command;
            state
                .dirty_files
                .retain(|p| !crate::context::verify_scope_covers_file(&scope, p));
        }
        state.phase = state.compute_phase().to_string();
        if self.save(&mut state).is_err() {
            return Some((state, LoadStatus::Corrupt));
        }
        Some((state, LoadStatus::Ok))
    }

    /// Toggle paused state; resuming resets `continuation_count` and `pending_continuation`.
    pub fn set_paused(&self, conversation_id: &str, paused: bool) -> (BoulderState, LoadStatus) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), LoadStatus::Corrupt);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, LoadStatus::Corrupt);
        }
        state.paused = paused;
        if !paused {
            state.continuation_count = 0;
            state.pending_continuation = false;
        }
        if self.save(&mut state).is_err() {
            return (state, LoadStatus::Corrupt);
        }
        (state, LoadStatus::Ok)
    }

    /// Mark checklist item matching `id` or 1-based integer index.
    pub fn mark_checklist_done(
        &self,
        conversation_id: &str,
        selector: &str,
        done: bool,
    ) -> (BoulderState, bool) {
        let Some(_lock) = self.lock_for(conversation_id) else {
            return (default_state(conversation_id, None), false);
        };
        let (mut state, status) = self.load(conversation_id);
        if status == LoadStatus::Corrupt {
            return (state, false);
        }
        let sel = selector.trim();
        let mut target_idx = state.checklist.iter().position(|item| item.id == sel);
        if target_idx.is_none() && !sel.is_empty() && sel.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(pos) = sel.parse::<usize>() {
                if pos >= 1 && pos <= state.checklist.len() {
                    target_idx = Some(pos - 1);
                }
            }
        }
        let idx = match target_idx {
            Some(i) => i,
            None => return (state, false),
        };
        state.checklist[idx].done = done;
        if self.save(&mut state).is_err() {
            return (state, false);
        }
        (state, true)
    }

    pub fn clear(&self, conversation_id: &str) -> io::Result<bool> {
        let path = self.path_for(conversation_id);
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn remove_matching_states<F>(&self, mut should_remove: F) -> io::Result<usize>
    where
        F: FnMut(&Path, &fs::Metadata, &str) -> bool,
    {
        let entries = match fs::read_dir(&self.state_dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let mut removed = 0usize;
        for entry_res in entries {
            let entry = entry_res?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.ends_with(".json") || name_str.starts_with('_') {
                continue;
            }
            let stem = &name_str[..name_str.len() - 5];
            if !is_owned_state_file(&path, stem) {
                continue;
            }
            if !should_remove(&path, &meta, stem) {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(removed)
    }

    /// Remove only verified Boulder state JSON files matching schema and filename/conversation_id.
    pub fn clear_all(&self) -> io::Result<usize> {
        self.remove_matching_states(|_, _, _| true)
    }

    /// Remove verified non-paused Boulder state JSON files older than `days` days.
    pub fn clear_older_than(&self, days: u64) -> io::Result<usize> {
        if days == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "days must be >= 1",
            ));
        }
        let threshold_secs = (days as f64) * 86_400.0;
        let now = now_secs();
        let sys_now = SystemTime::now();
        self.remove_matching_states(|path, meta, stem| {
            let (Some(val), LoadStatus::Ok) = read_json_object(path) else {
                return false;
            };
            let Some(state) = parse_owned_state_value(val, stem) else {
                return false;
            };
            if state.paused {
                return false;
            }
            let age_secs = if state.updated_at > 0.0 && state.updated_at.is_finite() {
                (now - state.updated_at).max(0.0)
            } else {
                match meta.modified() {
                    Ok(mtime) => sys_now
                        .duration_since(mtime)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0),
                    Err(_) => 0.0,
                }
            };
            age_secs > threshold_secs
        })
    }

    pub fn list_states(&self) -> Vec<(BoulderState, LoadStatus)> {
        let entries = match fs::read_dir(&self.state_dir) {
            Ok(rd) => rd,
            Err(_) => return Vec::new(),
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let name = e.file_name().to_str()?.to_string();
                if name.ends_with(".json") && !name.starts_with('_') {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        names.sort();

        let mut results = Vec::with_capacity(names.len());
        for name in names {
            let cid = &name[..name.len() - 5];
            let path = self.state_dir.join(&name);
            let (maybe_val, status) = read_json_object(&path);
            match (maybe_val, status) {
                (Some(val), LoadStatus::Ok) => match parse_owned_state_value(val, cid) {
                    Some(state) => results.push((state, LoadStatus::Ok)),
                    None => results.push((default_state(cid, None), LoadStatus::Corrupt)),
                },
                _ => results.push((default_state(cid, None), LoadStatus::Corrupt)),
            }
        }
        results
    }
}

pub fn debounce_file_path(artifact_dir: Option<&str>, state_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = artifact_dir {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("scratch")
                .join(".hook_state.json");
        }
    }
    resolve_state_dir(state_dir).join("_hook_state.json")
}

pub fn is_turn_debounced(
    artifact_dir: Option<&str>,
    conversation_id: &str,
    turn_key: &str,
    state_dir: Option<&Path>,
) -> bool {
    let path = debounce_file_path(artifact_dir, state_dir);
    let (maybe_val, status) = read_json_object(&path);
    if status != LoadStatus::Ok {
        return false;
    }
    let cid = sanitize_conversation_id(conversation_id);
    maybe_val
        .as_ref()
        .and_then(|v| v.get(&cid))
        .and_then(|entry| entry.get("last_turn_key"))
        .and_then(|k| k.as_str())
        == Some(turn_key)
}

pub fn record_turn_debounce(
    artifact_dir: Option<&str>,
    conversation_id: &str,
    turn_key: &str,
    state_dir: Option<&Path>,
) {
    let path = debounce_file_path(artifact_dir, state_dir);
    let Some(_lock) = acquire_lock(&path) else {
        return;
    };
    let mut map = match read_json_object(&path) {
        (Some(Value::Object(m)), LoadStatus::Ok) => m,
        _ => serde_json::Map::new(),
    };
    let cid = sanitize_conversation_id(conversation_id);
    let mut entry = serde_json::Map::new();
    entry.insert("last_turn_key".to_string(), Value::String(turn_key.to_string()));
    entry.insert("updated_at".to_string(), Value::from(now_secs()));
    map.insert(cid, Value::Object(entry));
    let _ = atomic_write_json(&path, &Value::Object(map));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "agentwf-state-{}-{}-{}-{}",
                label,
                std::process::id(),
                now_nanos(),
                seq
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
    fn sanitize_prevents_traversal_and_limits_length() {
        let cid = sanitize_conversation_id("../../evil/../id");
        assert!(!cid.contains('/'));
        assert!(!cid.contains('\\'));
        assert!(!cid.contains(".."));
        assert!(!cid.starts_with('.'));
        assert_eq!(sanitize_conversation_id(""), "default");
        assert_eq!(sanitize_conversation_id("..."), "default");
        assert_eq!(sanitize_conversation_id(&"a".repeat(250)).len(), 128);
    }

    #[test]
    fn truncate_chars_is_utf8_safe() {
        let ko = "가나다라마바사";
        assert_eq!(truncate_chars(ko, 3), "가나다");
        assert_eq!(truncate_chars(ko, 20), ko);
        assert_eq!(truncate_chars(ko, 0), "");
    }

    #[test]
    fn atomic_save_load_no_stray_tmp() {
        let td = TestDir::new("atomic");
        let store = BoulderStore::new(Some(&td.0));
        let state = store
            .init_boulder(
                "conv-1",
                "Phase 1 MVP 구현",
                &["state.rs".to_string(), "hooks.rs".to_string()],
                "ultrawork",
                4,
                &["/tmp/ws".to_string()],
            )
            .unwrap();
        assert!(state.active);
        assert_eq!(state.mode, "ultrawork");
        assert_eq!(state.checklist.len(), 2);

        let (loaded, status) = store.load("conv-1");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(loaded.goal, "Phase 1 MVP 구현");
        assert_eq!(loaded.max_continuations, 4);
        assert_eq!(loaded.workspace_paths, vec!["/tmp/ws"]);

        let entries: Vec<String> = fs::read_dir(&td.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["conv-1.json"]);
    }

    #[test]
    fn missing_and_corrupt_fail_open_without_overwrite() {
        let td = TestDir::new("corrupt");
        let store = BoulderStore::new(Some(&td.0));

        let (missing, status) = store.load("missing-id");
        assert_eq!(status, LoadStatus::Missing);
        assert!(!missing.active);

        fs::write(store.path_for("bad"), "{corrupt").unwrap();
        let (loaded, status) = store.load("bad");
        assert_eq!(status, LoadStatus::Corrupt);
        assert!(!loaded.active);

        fs::write(store.path_for("arr"), "[1,2,3]").unwrap();
        assert_eq!(store.load("arr").1, LoadStatus::Corrupt);

        assert_eq!(
            store.record_edit("bad", &["a.rs".to_string()], None).1,
            LoadStatus::Corrupt
        );
        assert_eq!(
            store.record_verification("bad", "cargo test", true, "").1,
            LoadStatus::Corrupt
        );
        assert_eq!(store.set_paused("bad", true).1, LoadStatus::Corrupt);
        assert_eq!(fs::read_to_string(store.path_for("bad")).unwrap(), "{corrupt");
    }

    #[test]
    fn edit_verify_bounded_history_pause_done_clear_list() {
        let td = TestDir::new("lifecycle");
        let store = BoulderStore::new(Some(&td.0));

        store.record_edit(
            "c1",
            &[
                "src/a.rs".to_string(),
                "src/b.rs".to_string(),
                "src/a.rs".to_string(),
                "".to_string(),
            ],
            None,
        );
        let (st, _) = store.load("c1");
        assert_eq!(st.dirty_files, vec!["src/a.rs", "src/b.rs"]);
        assert!(st.last_edit_at.is_some());

        let (st_fail, _) = store.record_verification("c1", "cargo test", false, "exit 1");
        assert_eq!(st_fail.dirty_files, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(st_fail.last_verification_ok, Some(false));
        assert!(st_fail.last_verified_at.is_none());

        let (st_ok, _) = store.record_verification("c1", "cargo test", true, "");
        assert!(st_ok.dirty_files.is_empty());
        assert_eq!(st_ok.last_verification_ok, Some(true));
        assert!(st_ok.last_verified_at.is_some());
        assert_eq!(st_ok.last_verified_command, "cargo test");

        for i in 0..(MAX_VERIFICATION_HISTORY + 5) {
            store.record_verification("hist", &format!("cmd-{}", i), true, "");
        }
        let (hist, _) = store.load("hist");
        assert_eq!(hist.verifications.len(), MAX_VERIFICATION_HISTORY);
        assert_eq!(
            hist.verifications.last().unwrap().command,
            format!("cmd-{}", MAX_VERIFICATION_HISTORY + 4)
        );

        store
            .init_boulder("c2", "Goal", &["first".to_string(), "second".to_string()], "boulder", 3, &[])
            .unwrap();
        let (mut c2, _) = store.load("c2");
        c2.continuation_count = 2;
        c2.pending_continuation = true;
        store.save(&mut c2).unwrap();

        let (p, _) = store.set_paused("c2", true);
        assert!(p.paused);
        assert_eq!(p.continuation_count, 2);

        let (r, _) = store.set_paused("c2", false);
        assert!(!r.paused);
        assert_eq!(r.continuation_count, 0);
        assert!(!r.pending_continuation);

        assert!(store.mark_checklist_done("c2", "item-1", true).1);
        assert!(store.mark_checklist_done("c2", "2", true).1);
        assert!(!store.mark_checklist_done("c2", "missing", true).1);
        let (c2_done, _) = store.load("c2");
        assert!(c2_done.checklist[0].done && c2_done.checklist[1].done);

        atomic_write_json(&td.0.join("_hook_state.json"), &serde_json::json!({"x": 1})).unwrap();
        let listed_ids: Vec<String> = store
            .list_states()
            .into_iter()
            .map(|(s, _)| s.conversation_id)
            .collect();
        assert_eq!(listed_ids, vec!["c1", "c2", "hist"]);

        assert!(store.clear("c2").unwrap());
        assert!(!store.clear("c2").unwrap());
    }

    #[test]
    fn debounce_helpers_work() {
        let td = TestDir::new("debounce");
        let art = td.0.join("artifacts");
        let art_str = art.to_str().unwrap();
        assert!(!is_turn_debounced(Some(art_str), "c-deb", "1:hi", Some(&td.0)));
        record_turn_debounce(Some(art_str), "c-deb", "1:hi", Some(&td.0));
        assert!(is_turn_debounced(Some(art_str), "c-deb", "1:hi", Some(&td.0)));
        assert!(!is_turn_debounced(Some(art_str), "c-deb", "2:bye", Some(&td.0)));
        assert!(art.join("scratch").join(".hook_state.json").is_file());
    }

    #[test]
    fn concurrent_record_edit_preserves_all_updates() {
        let td = TestDir::new("concurrent-edit");
        let store = BoulderStore::new(Some(&td.0));
        let mut handles = Vec::new();
        for i in 0..8 {
            let s = store.clone();
            handles.push(thread::spawn(move || {
                s.record_edit("race", &[format!("src/file_{}.rs", i)], None);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let (st, status) = store.load("race");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(st.dirty_files.len(), 8);
        for i in 0..8 {
            assert!(st.dirty_files.contains(&format!("src/file_{}.rs", i)));
        }
    }

    #[test]
    fn concurrent_debounce_preserves_all_entries() {
        let td = TestDir::new("concurrent-debounce");
        let art = td.0.join("artifacts");
        let mut handles = Vec::new();
        for i in 0..8 {
            let art_dir = art.to_string_lossy().into_owned();
            let sd = td.0.clone();
            handles.push(thread::spawn(move || {
                record_turn_debounce(Some(&art_dir), &format!("c-{}", i), &format!("k-{}", i), Some(&sd));
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let art_str = art.to_str().unwrap();
        for i in 0..8 {
            assert!(is_turn_debounced(Some(art_str), &format!("c-{}", i), &format!("k-{}", i), Some(&td.0)));
        }
    }

    #[test]
    fn mismatched_and_missing_conversation_id_are_corrupt() {
        let td = TestDir::new("mismatch");
        let store = BoulderStore::new(Some(&td.0));

        store
            .init_boulder("b", "Real B", &[], "boulder", 3, &[])
            .unwrap();
        let spoof = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "conversation_id": "b",
            "dirty_files": [],
            "checklist": [],
            "paused": false
        });
        fs::write(store.path_for("a"), serde_json::to_string(&spoof).unwrap()).unwrap();
        assert_eq!(store.load("a").1, LoadStatus::Corrupt);

        // Editing "a" must not overwrite "b.json".
        assert_eq!(
            store.record_edit("a", &["evil.rs".to_string()], None).1,
            LoadStatus::Corrupt
        );
        let (b_state, b_status) = store.load("b");
        assert_eq!(b_status, LoadStatus::Ok);
        assert_eq!(b_state.goal, "Real B");
        assert!(b_state.dirty_files.is_empty());

        // Missing conversation_id is also corrupt.
        let missing_cid = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "dirty_files": [],
            "checklist": [],
            "paused": false
        });
        fs::write(store.path_for("m"), serde_json::to_string(&missing_cid).unwrap()).unwrap();
        assert_eq!(store.load("m").1, LoadStatus::Corrupt);

        // list_states marks mismatched/missing entries as Corrupt.
        let statuses: std::collections::HashMap<String, LoadStatus> = store
            .list_states()
            .into_iter()
            .map(|(s, st)| (s.conversation_id, st))
            .collect();
        assert_eq!(statuses.get("a"), Some(&LoadStatus::Corrupt));
        assert_eq!(statuses.get("m"), Some(&LoadStatus::Corrupt));
        assert_eq!(statuses.get("b"), Some(&LoadStatus::Ok));
    }

    #[test]
    fn clear_all_preserves_unrelated_and_mismatched_json() {
        let td = TestDir::new("clear-all");
        let store = BoulderStore::new(Some(&td.0));
        store.init_boulder("ok-1", "G1", &[], "boulder", 3, &[]).unwrap();
        store.init_boulder("ok-2", "G2", &[], "boulder", 3, &[]).unwrap();

        let unrelated = td.0.join("settings.json");
        fs::write(&unrelated, r#"{"theme":"dark"}"#).unwrap();

        let mismatched = td.0.join("wrong.json");
        fs::write(
            &mismatched,
            r#"{"schema_version":1,"conversation_id":"other","dirty_files":[],"checklist":[],"paused":false}"#,
        )
        .unwrap();

        let removed = store.clear_all().unwrap();
        assert_eq!(removed, 2);
        assert!(!store.exists("ok-1"));
        assert!(!store.exists("ok-2"));
        assert!(unrelated.is_file());
        assert!(mismatched.is_file());
    }

    #[test]
    fn legacy_pr_state_json_deserializes_with_defaults() {
        let td = TestDir::new("legacy-pr");
        let store = BoulderStore::new(Some(&td.0));
        let legacy = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "conversation_id": "legacy-1",
            "goal": "Upgrade schema",
            "dirty_files": [],
            "checklist": [],
            "paused": false,
            "pr": {
                "url": "https://github.com/jclee941/agentworkflow/pull/12",
                "state": "OPEN"
            }
        });
        fs::write(
            store.path_for("legacy-1"),
            serde_json::to_string(&legacy).unwrap(),
        )
        .unwrap();
        let (state, status) = store.load("legacy-1");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(
            state.pr.url,
            "https://github.com/jclee941/agentworkflow/pull/12"
        );
        assert_eq!(state.pr.state, "OPEN");
        assert_eq!(state.pr.number, None);
        assert_eq!(state.pr.repo, "");
        assert_eq!(state.pr.review_status, "");
        assert_eq!(state.pr.review_provider, "");
        assert_eq!(state.pr.review_task_id, "");
        assert!(!state.pr.auto_merge_enabled);
        assert_eq!(state.pr.updated_at, 0.0);
    }

    #[test]
    fn reserved_underscore_ids_never_collide_with_metadata_files() {
        let td = TestDir::new("reserved-ids");
        let store = BoulderStore::new(Some(&td.0));
        assert_eq!(sanitize_conversation_id("_metrics"), "conv_metrics");
        assert_eq!(sanitize_conversation_id("_hook_state"), "conv_hook_state");
        assert_ne!(
            store.path_for("_metrics"),
            crate::metrics::MetricsStore::new(Some(&td.0)).path()
        );
        assert_ne!(
            store.path_for("_hook_state"),
            debounce_file_path(None, Some(&td.0))
        );
        assert!(!store.path_for("___").file_name().unwrap().to_string_lossy().starts_with('_'));
    }

    #[test]
    fn resolve_state_dir_priority_unifies_home_and_xdg_over_plugin_data() {
        let explicit = Path::new("/tmp/explicit-state");
        assert_eq!(
            resolve_state_dir_from(
                Some(explicit),
                Some("/tmp/env-state"),
                Some("/tmp/xdg"),
                Some("/tmp/home"),
                Some("/tmp/plugin-data"),
            ),
            PathBuf::from("/tmp/explicit-state")
        );
        assert_eq!(
            resolve_state_dir_from(
                None,
                Some("/tmp/env-state"),
                Some("/tmp/xdg"),
                Some("/tmp/home"),
                Some("/tmp/plugin-data"),
            ),
            PathBuf::from("/tmp/env-state")
        );
        assert_eq!(
            resolve_state_dir_from(
                None,
                Some("  "),
                Some("/tmp/xdg"),
                Some("/tmp/home"),
                Some("/tmp/plugin-data"),
            ),
            PathBuf::from("/tmp/xdg/agentworkflow/state")
        );
        assert_eq!(
            resolve_state_dir_from(None, None, None, Some("/tmp/home"), Some("/tmp/plugin-data")),
            PathBuf::from("/tmp/home/.local/state/agentworkflow/state")
        );
        assert_eq!(
            resolve_state_dir_from(None, None, None, Some(" "), Some("/tmp/plugin-data")),
            PathBuf::from("/tmp/plugin-data/state")
        );
        // Relative XDG_STATE_HOME must be ignored per XDG Base Directory spec.
        assert_eq!(
            resolve_state_dir_from(None, None, Some("state"), Some("/tmp/home"), Some("/tmp/plugin-data")),
            PathBuf::from("/tmp/home/.local/state/agentworkflow/state")
        );
        assert_eq!(
            resolve_state_dir_from(None, None, None, None, None),
            PathBuf::from("./.local/state/agentworkflow/state")
        );
    }

    #[test]
    fn legacy_plugin_data_session_migrates_nondestructively() {
        let td = TestDir::new("legacy-migrate");
        let new_dir = td.0.join("new_state");
        let legacy_dir = td.0.join("plugin_data").join("state");
        fs::create_dir_all(&new_dir).unwrap();
        fs::create_dir_all(&legacy_dir).unwrap();

        let legacy_store = BoulderStore::new(Some(&legacy_dir));
        let mut st = legacy_store
            .init_boulder("mig-1", "Keep me", &["item".to_string()], "boulder", 3, &[])
            .unwrap();
        st.dirty_files.push("src/lib.rs".to_string());
        st.paused = true;
        legacy_store.save(&mut st).unwrap();

        // Corrupt legacy file must be ignored cleanly.
        fs::write(legacy_dir.join("mig-bad.json"), "{broken").unwrap();

        let store = BoulderStore::new_with_legacy(&new_dir, &legacy_dir);
        let (loaded, status) = store.load("mig-1");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(loaded.goal, "Keep me");
        assert_eq!(loaded.dirty_files, vec!["src/lib.rs".to_string()]);
        assert!(loaded.paused);
        assert!(new_dir.join("mig-1.json").is_file());
        assert!(legacy_dir.join("mig-1.json").is_file());

        let (_, bad_status) = store.load("mig-bad");
        assert_eq!(bad_status, LoadStatus::Missing);
        assert!(!new_dir.join("mig-bad.json").exists());
    }

    #[test]
    fn clear_older_than_prunes_only_old_unpaused_owned_states() {
        let td = TestDir::new("clear-older-than");
        let store = BoulderStore::new(Some(&td.0));

        // days == 0 must return InvalidInput.
        let zero_err = store.clear_older_than(0).unwrap_err();
        assert_eq!(zero_err.kind(), io::ErrorKind::InvalidInput);

        // Missing state_dir returns Ok(0).
        let missing_store = BoulderStore::new(Some(&td.0.join("missing-dir")));
        assert_eq!(missing_store.clear_older_than(7).unwrap(), 0);

        let now = now_secs();
        let ten_days_ago = now - 10.0 * 86_400.0;

        // Old non-paused state -> removed.
        let mut old_active = default_state("old-active", None);
        old_active.active = true;
        old_active.paused = false;
        old_active.updated_at = ten_days_ago;
        atomic_write_json(&store.path_for("old-active"), &old_active).unwrap();

        // Recent non-paused state -> kept.
        store
            .init_boulder("recent-active", "Recent", &[], "boulder", 3, &[])
            .unwrap();

        // Old paused state -> kept (never purge paused sessions).
        let mut old_paused = default_state("old-paused", None);
        old_paused.active = true;
        old_paused.paused = true;
        old_paused.updated_at = ten_days_ago;
        atomic_write_json(&store.path_for("old-paused"), &old_paused).unwrap();

        // State with updated_at <= 0.0 falls back to recent file mtime -> kept.
        let mut zero_ts = default_state("zero-ts", None);
        zero_ts.paused = false;
        zero_ts.updated_at = 0.0;
        atomic_write_json(&store.path_for("zero-ts"), &zero_ts).unwrap();

        // _metrics.json and unrelated JSON files -> kept.
        let metrics = td.0.join("_metrics.json");
        fs::write(&metrics, r#"{"invocations":10}"#).unwrap();
        let unrelated = td.0.join("settings.json");
        fs::write(&unrelated, r#"{"theme":"dark"}"#).unwrap();

        let removed = store.clear_older_than(7).unwrap();
        assert_eq!(removed, 1);
        assert!(!store.exists("old-active"));
        assert!(store.exists("recent-active"));
        assert!(store.exists("old-paused"));
        assert!(store.exists("zero-ts"));
        assert!(metrics.is_file());
        assert!(unrelated.is_file());
    }

    #[test]
    fn edit_invalidates_approved_review_and_preserves_pending_or_changes_requested() {
        let td = TestDir::new("edit-invalidates-review");
        let store = BoulderStore::new(Some(&td.0));

        // Approved review must be invalidated on subsequent edit.
        let mut st = store
            .init_boulder("rev-approved", "Review test", &[], "boulder", 3, &[])
            .unwrap();
        st.pr.review_status = "approved".to_string();
        st.pr.review_task_id = "task-approved-1".to_string();
        st.pr.updated_at = 1.0;
        store.save(&mut st).unwrap();

        let (after, status) = store.record_edit("rev-approved", &["src/lib.rs".to_string()], None);
        assert_eq!(status, LoadStatus::Ok);
        assert!(after.pr.review_status.is_empty());
        assert!(after.pr.review_task_id.is_empty());
        assert!(after.pr.updated_at > 1.0);
        assert!(after.last_edit_at.is_some());

        // Pending and changes_requested must remain intact on subsequent edits.
        for preserved in ["pending", "changes_requested"] {
            let cid = format!("rev-{}", preserved);
            let mut s = store
                .init_boulder(&cid, "Review preserve", &[], "boulder", 3, &[])
                .unwrap();
            s.pr.review_status = preserved.to_string();
            s.pr.review_task_id = format!("task-{}", preserved);
            s.pr.updated_at = 1.0;
            store.save(&mut s).unwrap();

            let (updated, st_load) = store.record_edit(&cid, &["src/a.rs".to_string()], None);
            assert_eq!(st_load, LoadStatus::Ok);
            assert_eq!(updated.pr.review_status, preserved);
            assert_eq!(updated.pr.review_task_id, format!("task-{}", preserved));
            assert_eq!(updated.pr.updated_at, 1.0);
        }
    }

    #[test]
    fn edit_invalidates_swarm_verifier_and_clears_pending_verifications() {
        let td = TestDir::new("edit-invalidates-swarm-pending");
        let store = BoulderStore::new(Some(&td.0));

        let mut st = store
            .init_boulder("sw-1", "Swarm verify", &[], "boulder", 3, &[])
            .unwrap();
        st.swarm.verifier_passed = true;
        st.swarm.verifier_failed = false;
        st.swarm.updated_at = 1.0;
        store.save(&mut st).unwrap();

        let (with_pv, pv_status) = store.record_pending_verification("sw-1", "sess-99", "cargo test");
        assert_eq!(pv_status, LoadStatus::Ok);
        assert_eq!(with_pv.pending_verifications.len(), 1);

        let (after, edit_status) = store.record_edit("sw-1", &["src/main.rs".to_string()], None);
        assert_eq!(edit_status, LoadStatus::Ok);
        assert!(!after.swarm.verifier_passed);
        assert!(!after.swarm.verifier_failed);
        assert!(after.swarm.updated_at > 1.0);
        assert!(after.pending_verifications.is_empty());
    }

    #[test]
    fn pending_verification_record_and_complete_fail_and_pass() {
        let td = TestDir::new("pending-verify");
        let store = BoulderStore::new(Some(&td.0));

        store.record_edit("pv-1", &["src/a.rs".to_string()], None);

        // Empty session_id is a no-op returning LoadStatus::Ok.
        let (noop, noop_status) = store.record_pending_verification("pv-1", "   ", "cargo test");
        assert_eq!(noop_status, LoadStatus::Ok);
        assert!(noop.pending_verifications.is_empty());

        // Recording pending verification does not touch dirty_files or last_verification_ok.
        let (rec, rec_status) =
            store.record_pending_verification("pv-1", "sess-1", "cargo test --lib");
        assert_eq!(rec_status, LoadStatus::Ok);
        assert_eq!(rec.dirty_files, vec!["src/a.rs"]);
        assert_eq!(rec.last_verification_ok, None);
        assert_eq!(rec.pending_verifications.len(), 1);
        assert_eq!(rec.pending_verifications[0].session_id, "sess-1");
        assert_eq!(rec.pending_verifications[0].command, "cargo test --lib");

        // Completing with failure keeps dirty_files and records last_verification_ok = Some(false).
        let (failed, fail_status) = store
            .complete_pending_verification("pv-1", "sess-1", false, "exit code 101")
            .expect("expected pending verification completion");
        assert_eq!(fail_status, LoadStatus::Ok);
        assert_eq!(failed.dirty_files, vec!["src/a.rs"]);
        assert_eq!(failed.last_verification_ok, Some(false));
        assert!(failed.pending_verifications.is_empty());
        assert_eq!(failed.verifications.len(), 1);
        assert_eq!(failed.verifications[0].command, "cargo test --lib");
        assert!(!failed.verifications[0].ok);
        assert_eq!(failed.verifications[0].error, "exit code 101");

        // Completing unknown or already-completed session returns None.
        assert!(store
            .complete_pending_verification("pv-1", "sess-1", true, "")
            .is_none());

        // Completing with pass clears dirty_files and sets last_verification_ok = Some(true).
        store.record_pending_verification("pv-1", "sess-2", "cargo test");
        let (passed, pass_status) = store
            .complete_pending_verification("pv-1", "sess-2", true, "")
            .expect("expected passing completion");
        assert_eq!(pass_status, LoadStatus::Ok);
        assert!(passed.dirty_files.is_empty());
        assert_eq!(passed.last_verification_ok, Some(true));
        assert!(passed.last_verified_at.is_some());
        assert_eq!(passed.last_verified_command, "cargo test");
        assert!(passed.pending_verifications.is_empty());

        // Capping pending_verifications at MAX_PENDING_VERIFICATIONS drops oldest entries.
        for i in 0..(MAX_PENDING_VERIFICATIONS + 4) {
            store.record_pending_verification("pv-cap", &format!("s-{}", i), "cargo test");
        }
        let (capped, _) = store.load("pv-cap");
        assert_eq!(capped.pending_verifications.len(), MAX_PENDING_VERIFICATIONS);
        assert_eq!(capped.pending_verifications[0].session_id, "s-4");
        assert_eq!(
            capped.pending_verifications.last().unwrap().session_id,
            format!("s-{}", MAX_PENDING_VERIFICATIONS + 3)
        );
    }

    #[test]
    fn stale_pending_verification_does_not_clear_dirty_files() {
        let td = TestDir::new("pending-verify-stale");
        let store = BoulderStore::new(Some(&td.0));

        let (mut st, _) = store.record_edit("pv-stale", &["src/a.rs".to_string()], None);
        let edit_at = st.last_edit_at.expect("last_edit_at must be set");
        st.pending_verifications.push(PendingVerification {
            session_id: "stale-sess".to_string(),
            command: "cargo test".to_string(),
            started_at: edit_at - 10.0,
        });
        store.save(&mut st).unwrap();

        assert!(store
            .complete_pending_verification("pv-stale", "stale-sess", true, "")
            .is_none());

        let (reloaded, status) = store.load("pv-stale");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(reloaded.dirty_files, vec!["src/a.rs"]);
        assert_eq!(reloaded.last_verification_ok, None);
        assert!(reloaded.last_verified_at.is_none());
        assert!(reloaded.pending_verifications.is_empty());
    }

    #[test]
    fn legacy_state_without_pending_verifications_and_last_turn_id_deserializes_cleanly() {
        let td = TestDir::new("legacy-pending-turn-id");
        let store = BoulderStore::new(Some(&td.0));
        let legacy = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "conversation_id": "legacy-pv",
            "goal": "Old schema state",
            "dirty_files": ["src/state.rs"],
            "checklist": [],
            "paused": false
        });
        fs::write(
            store.path_for("legacy-pv"),
            serde_json::to_string(&legacy).unwrap(),
        )
        .unwrap();

        let (state, status) = store.load("legacy-pv");
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(state.dirty_files, vec!["src/state.rs"]);
        assert!(state.pending_verifications.is_empty());
        assert!(state.last_turn_id.is_empty());
        assert!(state.phase.is_empty());
        assert!(state.plan_steps.is_empty());
        assert!(!state.dynamic_promoted);
        assert!(!state.promotion_hint_pending);
        assert!(!state.turn_is_harness_notification);
        assert_eq!(state.context_rot_warned_step, 0);
        assert!(state.quality_warned_fingerprint.is_empty());
        assert!(state.compound_notes.is_empty());
    }

    #[test]
    fn compute_phase_reconcile_on_pr_settled_and_compound_notes() {
        let mut st = default_state("phase-1", None);
        assert_eq!(st.compute_phase(), "explore");

        st.plan_file = "plan.md".to_string();
        assert_eq!(st.compute_phase(), "plan");

        st.dirty_files.push("src/lib.rs".to_string());
        assert_eq!(st.compute_phase(), "verify");

        st.dirty_files.clear();
        st.last_verification_ok = Some(true);
        st.pr.state = "OPEN".to_string();
        assert_eq!(st.compute_phase(), "review");

        st.pr.review_status = "approved".to_string();
        assert_eq!(st.compute_phase(), "ship");

        st.pr.review_status = "changes_requested".to_string();
        assert_eq!(st.compute_phase(), "implement");

        // Reconcile on PR merged clears stale pre-merge blockers and lands done/killed isolated workers.
        st.active = true;
        st.dirty_files.push("src/a.rs".to_string());
        st.pending_verifications.push(PendingVerification {
            session_id: "s1".to_string(),
            command: "cargo test".to_string(),
            started_at: 1.0,
        });
        st.active_blockers.push("dirty".to_string());
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-core".to_string(),
            workspace: "share".to_string(),
            status: "done".to_string(),
            landed: false,
            ..Default::default()
        });
        st.swarm.workers.push(crate::swarm::SwarmWorker {
            name: "w-active".to_string(),
            workspace: "branch".to_string(),
            status: "active".to_string(),
            landed: false,
            ..Default::default()
        });
        st.reconcile_on_pr_settled(true);
        assert!(st.swarm.workers[0].landed);
        assert!(!st.swarm.workers[1].landed);
        assert!(st.dirty_files.is_empty());
        assert!(st.pending_verifications.is_empty());
        assert!(st.active_blockers.is_empty());
        assert_eq!(st.phase, "done");
        assert!(!st.active);

        // Reconcile on closed (not merged) clears blockers and sets phase="done" when no pending work.
        let mut closed = default_state("phase-closed", None);
        closed.active_blockers.push("review".to_string());
        closed.reconcile_on_pr_settled(false);
        assert!(closed.active_blockers.is_empty());
        assert_eq!(closed.phase, "done");

        // Compound notes deduplicate, normalize whitespace, truncate to 160 chars, and cap at 8.
        let mut notes_st = default_state("notes", None);
        notes_st.record_compound_note("   ");
        assert!(notes_st.compound_notes.is_empty());
        notes_st.record_compound_note("Line 1\n  Line 2");
        notes_st.record_compound_note("Line 1 Line 2");
        assert_eq!(notes_st.compound_notes, vec!["Line 1 Line 2"]);
        let long_ko = "가".repeat(200);
        notes_st.record_compound_note(&long_ko);
        assert_eq!(notes_st.compound_notes[1].chars().count(), 160);
        for i in 0..10 {
            notes_st.record_compound_note(&format!("note-{}", i));
        }
        assert_eq!(notes_st.compound_notes.len(), MAX_COMPOUND_NOTES);
        assert_eq!(notes_st.compound_notes.last().unwrap(), "note-9");
    }

    #[test]
    fn record_edit_auto_promote_scoped_verification_and_plan_steps() {
        let td = TestDir::new("wave1-store");
        let store = BoulderStore::new(Some(&td.0));

        // Seed read-only turn state
        let mut st = default_state("prom-1", None);
        st.turn_read_only = true;
        st.turn_intent = "read_only".to_string();
        store.save(&mut st).unwrap();

        // With auto_promote = false, turn_read_only stays true.
        let (no_prom, status) = store.record_edit_with_options(
            "prom-1",
            &["src/lib.rs".to_string()],
            None,
            None,
            false,
        );
        assert_eq!(status, LoadStatus::Ok);
        assert!(no_prom.turn_read_only);
        assert!(!no_prom.dynamic_promoted);

        // With auto_promote = true (default via record_edit_with_input), flips to implement.
        let (prom, status) = store.record_edit_with_input(
            "prom-1",
            &["scripts/eval.py".to_string(), "README.md".to_string()],
            None,
            None,
        );
        assert_eq!(status, LoadStatus::Ok);
        assert!(!prom.turn_read_only);
        assert!(prom.dynamic_promoted);
        assert!(prom.promotion_hint_pending);
        assert_eq!(prom.turn_intent, "single");
        assert_eq!(prom.phase, "implement");
        assert_eq!(
            prom.dirty_files,
            vec!["src/lib.rs", "scripts/eval.py", "README.md"]
        );

        // Scoped Rust verification clears .rs and README.md, keeping .py dirty!
        let (after_rs, status) = store.record_verification_scoped(
            "prom-1",
            "cargo test",
            true,
            "",
            &crate::context::VerifyScope::Languages(vec!["rust"]),
        );
        assert_eq!(status, LoadStatus::Ok);
        assert_eq!(after_rs.dirty_files, vec!["scripts/eval.py"]);
        assert_eq!(after_rs.phase, "verify");

        // Scoped Python verification clears remaining .py dirty file!
        let (after_py, status) = store.record_verification_scoped(
            "prom-1",
            "pytest",
            true,
            "",
            &crate::context::VerifyScope::Languages(vec!["python"]),
        );
        assert_eq!(status, LoadStatus::Ok);
        assert!(after_py.dirty_files.is_empty());
        assert_eq!(after_py.phase, "done");

        // record_plan_steps bounds to 32 items and refreshes phase.
        let many_steps: Vec<ChecklistItem> = (1..=40)
            .map(|i| ChecklistItem {
                id: String::new(),
                title: format!("Step {}", i),
                done: false,
            })
            .collect();
        let (planned, p_status) = store.record_plan_steps("plan-1", many_steps);
        assert_eq!(p_status, LoadStatus::Ok);
        assert_eq!(planned.plan_steps.len(), MAX_PLAN_STEPS);
        assert_eq!(planned.plan_steps[0].id, "step-1");
        assert_eq!(planned.phase, "plan");
    }
}
