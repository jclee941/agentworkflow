//! Markdown plan-checkbox parser and bounded loader for Boulder tracking.

use crate::state::truncate_chars;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const MAX_PLAN_BYTES: u64 = 256 * 1024;
const MAX_PENDING_ITEMS: usize = 20;
const MAX_ITEM_TEXT_CHARS: usize = 120;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanCheckbox {
    pub line: usize,
    pub done: bool,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PlanSummary {
    pub path: String,
    pub total: usize,
    pub done: usize,
    pub pending: usize,
    pub pending_items: Vec<PlanCheckbox>,
}

fn is_valid_md_filename(name: &str) -> bool {
    name.strip_suffix(".md")
        .map(|stem| !stem.is_empty())
        .unwrap_or(false)
}

/// Returns `true` for recognized plan markdown locations:
/// - `PLAN.md`
/// - `.agentworkflow/plan.md`
/// - `docs/plans/*.md`
/// - `.sisyphus/plans/*.md`
///
/// Matches case-sensitively, handles leading `./` and absolute paths ending
/// with one of those relative paths, and rejects non-`.md` files or empty stems.
pub fn is_plan_file_path(path: &str) -> bool {
    if path.is_empty() || path.ends_with('/') || path.ends_with('\\') {
        return false;
    }
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.is_empty() {
        return false;
    }
    let len = segments.len();
    if segments[len - 1] == "PLAN.md" {
        return true;
    }
    if len >= 2 && segments[len - 2] == ".agentworkflow" && segments[len - 1] == "plan.md" {
        return true;
    }
    if len >= 3
        && segments[len - 3] == "docs"
        && segments[len - 2] == "plans"
        && is_valid_md_filename(segments[len - 1])
    {
        return true;
    }
    if len >= 3
        && segments[len - 3] == ".sisyphus"
        && segments[len - 2] == "plans"
        && is_valid_md_filename(segments[len - 1])
    {
        return true;
    }
    false
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize)> {
    let mut chars = trimmed.chars();
    let ch = chars.next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    // Per CommonMark, backtick fence info strings may not contain backticks.
    if ch == '`' && rest.contains('`') {
        return None;
    }
    Some((ch, count))
}

fn is_fence_close(trimmed: &str, open_char: char, open_len: usize) -> bool {
    let count = trimmed.chars().take_while(|c| *c == open_char).count();
    if count < open_len {
        return false;
    }
    trimmed[count..].trim().is_empty()
}

fn parse_checkbox_line(line: &str) -> Option<(bool, &str)> {
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    let bullet = chars.next()?;
    if bullet != '-' && bullet != '*' && bullet != '+' {
        return None;
    }
    let after_bullet = &trimmed[bullet.len_utf8()..];
    if !after_bullet.starts_with([' ', '\t']) {
        return None;
    }
    let box_start = after_bullet.trim_start();
    let (done, rest) = if let Some(r) = box_start.strip_prefix("[ ]") {
        (false, r)
    } else if let Some(r) = box_start
        .strip_prefix("[x]")
        .or_else(|| box_start.strip_prefix("[X]"))
    {
        (true, r)
    } else {
        return None;
    };
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((done, rest.trim()))
}

/// Parse Markdown checkboxes while ignoring fenced code blocks (`` ``` `` / `~~~`).
///
/// Counts all checkboxes in `total`/`done`/`pending`, while capping `pending_items`
/// and truncating item text on UTF-8 char boundaries for compact hook output.
pub fn parse_plan_markdown(path: &str, content: &str) -> PlanSummary {
    let mut summary = PlanSummary {
        path: path.to_string(),
        ..PlanSummary::default()
    };
    let mut fence: Option<(char, usize)> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line = if idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let trimmed = line.trim_start();

        if let Some((open_char, open_len)) = fence {
            if is_fence_close(trimmed, open_char, open_len) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = parse_fence_open(trimmed) {
            fence = Some(opened);
            continue;
        }

        if let Some((done, text)) = parse_checkbox_line(line) {
            summary.total += 1;
            if done {
                summary.done += 1;
            } else {
                summary.pending += 1;
                if summary.pending_items.len() < MAX_PENDING_ITEMS {
                    summary.pending_items.push(PlanCheckbox {
                        line: idx + 1,
                        done: false,
                        text: truncate_chars(text, MAX_ITEM_TEXT_CHARS),
                    });
                }
            }
        }
    }

    summary
}

/// Load and parse a plan file safely (fail-open on missing, directory,
/// unreadable, non-UTF-8, or files larger than 256 KiB).
pub fn load_plan_summary(path: &Path) -> Option<PlanSummary> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_PLAN_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(MAX_PLAN_BYTES) as usize);
    file.take(MAX_PLAN_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_PLAN_BYTES {
        return None;
    }
    let content = String::from_utf8(buf).ok()?;
    let path_str = path.to_string_lossy().into_owned();
    Some(parse_plan_markdown(&path_str, &content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock ok")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agentwf_plan_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn plan_file_path_positive_and_negative() {
        for ok in [
            "PLAN.md",
            "./PLAN.md",
            "/repo/PLAN.md",
            ".agentworkflow/plan.md",
            "./.agentworkflow/plan.md",
            "/abs/work/.agentworkflow/plan.md",
            "docs/plans/phase1.md",
            "./docs/plans/2026-rollout.md",
            "/abs/repo/docs/plans/mvp.md",
            ".sisyphus/plans/refactor.md",
            "/abs/.sisyphus/plans/boulder.md",
        ] {
            assert!(is_plan_file_path(ok), "expected match: {ok}");
        }

        for bad in [
            "",
            "README.md",
            "plan.md",
            "MYPLAN.md",
            "docs/plan.md",
            "docs/plans/.md",
            "docs/plans/sub/notes.txt",
            "docs/plans/sub/nested.md",
            "docs/plans/readme.txt",
            "mydocs/plans/phase1.md",
            ".agentworkflow/other.md",
            "foo.agentworkflow/plan.md",
            ".sisyphus/plans/.md",
            ".sisyphus/plans/task.txt",
            "PLAN.md/",
            "docs/plans/a.md/",
        ] {
            assert!(!is_plan_file_path(bad), "expected reject: {bad}");
        }
    }

    #[test]
    fn parse_checkboxes_with_indent_markers_and_uppercase_x() {
        let md = "\u{feff}# Plan\n\
- [x] 완료 항목\n\
  * [X] 대문자 체크\n\
+ [ ] 대기 1\n\
    - [ ] 들여쓰기 대기 2\n\
- [ ]   공백 많음\n\
- [invalid] 무시\n\
- [xx] 무시\n\
- [] 무시\n\
-[ ] 무시\n";
        let summary = parse_plan_markdown("PLAN.md", md);
        assert_eq!(summary.path, "PLAN.md");
        assert_eq!(summary.total, 5);
        assert_eq!(summary.done, 2);
        assert_eq!(summary.pending, 3);
        assert_eq!(summary.pending_items.len(), 3);
        assert_eq!(summary.pending_items[0].line, 4);
        assert_eq!(summary.pending_items[0].text, "대기 1");
        assert!(!summary.pending_items[0].done);
        assert_eq!(summary.pending_items[1].line, 5);
        assert_eq!(summary.pending_items[1].text, "들여쓰기 대기 2");
        assert_eq!(summary.pending_items[2].line, 6);
        assert_eq!(summary.pending_items[2].text, "공백 많음");
    }

    #[test]
    fn ignores_fenced_code_blocks_with_backticks_and_tildes() {
        let md = "- [ ] before\n\
```markdown\n\
- [ ] ignored backtick\n\
- [x] ignored done\n\
```\n\
  ~~~~md\n\
- [ ] ignored tilde\n\
~~~\n\
- [ ] still ignored inside 4-tilde fence\n\
~~~~\n\
````markdown\n\
```\n\
- [ ] still inside 4-backtick fence\n\
```\n\
````\n\
```inline``` not a fence\n\
- [x] after\n";
        let summary = parse_plan_markdown("docs/plans/test.md", md);
        assert_eq!(summary.total, 2);
        assert_eq!(summary.done, 1);
        assert_eq!(summary.pending, 1);
        assert_eq!(summary.pending_items[0].line, 1);
        assert_eq!(summary.pending_items[0].text, "before");
    }

    #[test]
    fn caps_pending_items_and_truncates_korean_utf8_safely() {
        let long_ko = "가".repeat(150);
        let mut md = format!("- [ ] {long_ko}\n");
        for i in 1..25 {
            md.push_str(&format!("- [ ] task {i}\n"));
        }
        let summary = parse_plan_markdown("PLAN.md", &md);
        assert_eq!(summary.total, 25);
        assert_eq!(summary.done, 0);
        assert_eq!(summary.pending, 25);
        assert_eq!(summary.pending_items.len(), MAX_PENDING_ITEMS);
        assert_eq!(summary.pending_items[0].text.chars().count(), MAX_ITEM_TEXT_CHARS);
        assert!(summary.pending_items[0].text.chars().all(|c| c == '가'));
    }

    #[test]
    fn load_plan_summary_handles_valid_missing_dir_and_oversized() {
        let dir = make_temp_dir("loader");
        let valid = dir.join("PLAN.md");
        fs::write(&valid, "- [x] done\n- [ ] next\n").expect("write valid");
        let loaded = load_plan_summary(&valid).expect("load valid");
        assert_eq!(loaded.total, 2);
        assert_eq!(loaded.done, 1);
        assert_eq!(loaded.pending, 1);

        assert!(load_plan_summary(&dir.join("missing.md")).is_none());
        assert!(load_plan_summary(&dir).is_none());

        let big = dir.join("big.md");
        let mut f = File::create(&big).expect("create big");
        let chunk = vec![b'a'; (MAX_PLAN_BYTES as usize) + 1];
        f.write_all(&chunk).expect("write big");
        assert!(load_plan_summary(&big).is_none());

        let invalid_utf8 = dir.join("bad.md");
        fs::write(&invalid_utf8, [0xff, 0xfe, 0xfd]).expect("write invalid utf8");
        assert!(load_plan_summary(&invalid_utf8).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
