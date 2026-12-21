//! Fail-open, lock-protected aggregate hook telemetry counters (`_metrics.json`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::state::{acquire_lock, atomic_write_json, now_secs, resolve_state_dir, try_acquire_lock};

pub const METRICS_FILE_NAME: &str = "_metrics.json";
const MAX_METRICS_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MetricsSnapshot {
    pub session_start: u64,
    pub pre_invocation: u64,
    pub pre_invocation_injected: u64,
    pub post_tool_edits: u64,
    pub post_tool_verifications_ok: u64,
    pub post_tool_verifications_fail: u64,
    pub stop_total: u64,
    pub stop_continued: u64,
    pub stop_loop_breaker_hits: u64,
    pub stop_fail_open: u64,
    pub codex_events: u64,
    pub updated_at: f64,
}

impl MetricsSnapshot {
    fn apply_event(&mut self, event: MetricEvent) {
        match event {
            MetricEvent::SessionStart => self.session_start = self.session_start.saturating_add(1),
            MetricEvent::PreInvocation => self.pre_invocation = self.pre_invocation.saturating_add(1),
            MetricEvent::PreInvocationInjected => {
                self.pre_invocation_injected = self.pre_invocation_injected.saturating_add(1)
            }
            MetricEvent::PostToolEdit => {
                self.post_tool_edits = self.post_tool_edits.saturating_add(1)
            }
            MetricEvent::PostToolVerificationOk => {
                self.post_tool_verifications_ok = self.post_tool_verifications_ok.saturating_add(1)
            }
            MetricEvent::PostToolVerificationFail => {
                self.post_tool_verifications_fail =
                    self.post_tool_verifications_fail.saturating_add(1)
            }
            MetricEvent::StopTotal => self.stop_total = self.stop_total.saturating_add(1),
            MetricEvent::StopContinued => {
                self.stop_continued = self.stop_continued.saturating_add(1)
            }
            MetricEvent::StopLoopBreakerHit => {
                self.stop_loop_breaker_hits = self.stop_loop_breaker_hits.saturating_add(1)
            }
            MetricEvent::StopFailOpen => {
                self.stop_fail_open = self.stop_fail_open.saturating_add(1)
            }
            MetricEvent::CodexEvent => self.codex_events = self.codex_events.saturating_add(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetricEvent {
    SessionStart,
    PreInvocation,
    PreInvocationInjected,
    PostToolEdit,
    PostToolVerificationOk,
    PostToolVerificationFail,
    StopTotal,
    StopContinued,
    StopLoopBreakerHit,
    StopFailOpen,
    CodexEvent,
}

#[derive(Debug, Clone)]
pub struct MetricsStore {
    path: PathBuf,
}

impl MetricsStore {
    pub fn new(state_dir: Option<&Path>) -> Self {
        Self {
            path: resolve_state_dir(state_dir).join(METRICS_FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load snapshot fail-open: returns zeroed defaults on missing, unreadable,
    /// oversized, non-regular, malformed, or non-object JSON files.
    pub fn load(&self) -> MetricsSnapshot {
        let mut file = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return MetricsSnapshot::default(),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => return MetricsSnapshot::default(),
        };
        if !meta.is_file() || meta.len() > MAX_METRICS_BYTES {
            return MetricsSnapshot::default();
        }
        let mut raw = String::new();
        if file.read_to_string(&mut raw).is_err() || raw.trim().is_empty() {
            return MetricsSnapshot::default();
        }
        let val = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            _ => return MetricsSnapshot::default(),
        };
        serde_json::from_value::<MetricsSnapshot>(val).unwrap_or_default()
    }

    /// Record a single metric event (fail-open on lock contention or I/O errors).
    pub fn record(&self, event: MetricEvent) {
        self.record_many(&[event]);
    }

    /// Record multiple metric events with a non-blocking lock attempt (fail-open).
    pub fn record_many(&self, events: &[MetricEvent]) {
        if events.is_empty() {
            return;
        }
        let Some(_lock) = try_acquire_lock(&self.path) else {
            return;
        };
        let mut snapshot = self.load();
        for &event in events {
            snapshot.apply_event(event);
        }
        snapshot.updated_at = now_secs();
        let _ = atomic_write_json(&self.path, &snapshot);
    }

    /// Reset `_metrics.json` to zeroed counters under lock.
    pub fn reset(&self) -> io::Result<()> {
        let _lock = acquire_lock(&self.path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "failed to acquire metrics lock")
        })?;
        let mut snapshot = MetricsSnapshot::default();
        snapshot.updated_at = now_secs();
        atomic_write_json(&self.path, &snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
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
                "agentwf-metrics-{}-{}-{}-{}",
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
    fn missing_and_corrupt_json_fail_open() {
        let td = TestDir::new("corrupt");
        let store = MetricsStore::new(Some(&td.0));
        assert_eq!(store.path(), td.0.join("_metrics.json"));
        assert_eq!(store.load(), MetricsSnapshot::default());

        for bad in ["", "{corrupt", "[1,2,3]", "null", "\"str\"", r#"{"stop_total":"bad"}"#] {
            fs::write(store.path(), bad).unwrap();
            assert_eq!(store.load(), MetricsSnapshot::default(), "bad={:?}", bad);
        }

        // Recording over corrupt JSON resets cleanly and counts the new event.
        fs::write(store.path(), "{corrupt").unwrap();
        store.record(MetricEvent::StopFailOpen);
        let snap = store.load();
        assert_eq!(snap.stop_fail_open, 1);
        assert!(snap.updated_at > 0.0);

        // Oversized file fails open.
        fs::write(store.path(), " ".repeat(MAX_METRICS_BYTES as usize + 1)).unwrap();
        assert_eq!(store.load(), MetricsSnapshot::default());
    }

    #[test]
    fn record_all_events_and_reset() {
        let td = TestDir::new("all");
        let store = MetricsStore::new(Some(&td.0));

        // Empty batch is a no-op and does not create the file.
        store.record_many(&[]);
        assert!(!store.path().exists());

        store.record_many(&[
            MetricEvent::SessionStart,
            MetricEvent::PreInvocation,
            MetricEvent::PreInvocationInjected,
            MetricEvent::PostToolEdit,
            MetricEvent::PostToolVerificationOk,
            MetricEvent::PostToolVerificationFail,
            MetricEvent::StopTotal,
            MetricEvent::StopContinued,
            MetricEvent::StopLoopBreakerHit,
            MetricEvent::StopFailOpen,
            MetricEvent::CodexEvent,
        ]);
        store.record(MetricEvent::PreInvocation);

        let snap = store.load();
        assert_eq!(snap.session_start, 1);
        assert_eq!(snap.pre_invocation, 2);
        assert_eq!(snap.pre_invocation_injected, 1);
        assert_eq!(snap.post_tool_edits, 1);
        assert_eq!(snap.post_tool_verifications_ok, 1);
        assert_eq!(snap.post_tool_verifications_fail, 1);
        assert_eq!(snap.stop_total, 1);
        assert_eq!(snap.stop_continued, 1);
        assert_eq!(snap.stop_loop_breaker_hits, 1);
        assert_eq!(snap.stop_fail_open, 1);
        assert_eq!(snap.codex_events, 1);
        assert!(snap.updated_at > 0.0);

        store.reset().unwrap();
        let after = store.load();
        assert_eq!(after.session_start, 0);
        assert_eq!(after.pre_invocation, 0);
        assert_eq!(after.codex_events, 0);
        assert!(after.updated_at > 0.0);

        // No stray temp files or lockfile left behind.
        let entries: Vec<String> = fs::read_dir(&td.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["_metrics.json"]);
    }

    #[test]
    fn concurrent_increments_across_8_threads_stay_consistent_and_non_blocking() {
        let td = TestDir::new("concurrent");
        let store = MetricsStore::new(Some(&td.0));
        let per_thread = 10usize;
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = store.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..per_thread {
                    s.record_many(&[MetricEvent::StopTotal, MetricEvent::CodexEvent]);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let snap = store.load();
        let expected = (8 * per_thread) as u64;
        assert!(snap.stop_total >= 1 && snap.stop_total <= expected);
        assert_eq!(snap.stop_total, snap.codex_events);
        assert!(snap.updated_at > 0.0);
    }

    #[test]
    fn lock_contention_fails_open_under_5ms() {
        let td = TestDir::new("lock");
        let store = MetricsStore::new(Some(&td.0));
        let _held = acquire_lock(store.path()).unwrap();
        let t0 = std::time::Instant::now();
        store.record_many(&[MetricEvent::SessionStart, MetricEvent::StopTotal]);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            elapsed_ms < 5.0,
            "contended record_many took {:.3}ms (>= 5ms)",
            elapsed_ms
        );
        assert!(store.reset().is_err());
    }

    #[test]
    fn metrics_file_isolated_from_reserved_session_id() {
        let td = TestDir::new("reserved");
        let metrics = MetricsStore::new(Some(&td.0));
        let store = crate::state::BoulderStore::new(Some(&td.0));
        assert_ne!(store.path_for("_metrics"), metrics.path());
    }
}
