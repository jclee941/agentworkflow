//! Korean/English prompt intent, complexity, and auto-swarm classifier
//! (pure Rust std, zero regex crate dependency).

use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Classification {
    pub intent: String,
    pub category: String,
    pub read_only: bool,
    pub should_swarm: bool,
    pub should_boulder: bool,
    pub ultrawork: bool,
    pub estimated_slices: usize,
    pub signals: Vec<String>,
    pub confidence: f64,
}

fn read_only_result(signals: Vec<String>, confidence: f64) -> Classification {
    Classification {
        intent: "read_only".to_string(),
        category: "research".to_string(),
        read_only: true,
        should_swarm: false,
        should_boulder: false,
        ultrawork: false,
        estimated_slices: 0,
        signals,
        confidence,
    }
}

fn normalize_quotes(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '’' | '‘' => '\'',
            _ => c,
        })
        .collect()
}

fn compact_ko(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '’' | '‘' => '\'',
            other => other,
        })
        .collect::<String>()
        .to_lowercase()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// ASCII word-boundary phrase check on an already-lowercased string.
fn contains_en_phrase(lower: &str, phrase: &str) -> bool {
    let h = lower.as_bytes();
    let n = phrase.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = lower[start..].find(phrase) {
        let pos = start + rel;
        let end = pos + n.len();
        let before_ok = pos == 0 || !is_word_byte(h[pos - 1]);
        let after_ok = end == h.len() || !is_word_byte(h[end]);
        if before_ok && after_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn contains_any_compact(compact: &str, terms: &[&str]) -> bool {
    terms.iter().any(|t| compact.contains(t))
}

fn contains_any_en(lower: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| contains_en_phrase(lower, p))
}

fn has_phase_digit(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let needle = b"phase";
    let mut start = 0;
    while let Some(rel) = lower[start..].find("phase") {
        let pos = start + rel;
        let before_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
        let mut idx = pos + needle.len();
        if before_ok {
            while idx < bytes.len() && (bytes[idx] == b' ' || bytes[idx] == b'-' || bytes[idx] == b'\t') {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx].is_ascii_digit() {
                return true;
            }
        }
        start = pos + 1;
    }
    false
}

fn has_explicit_read_only(compact: &str, lower: &str) -> bool {
    const KO_TERMS: &[&str] = &[
        "수정하지마",
        "수정말고",
        "수정금지",
        "편집금지",
        "변경금지",
        "코드수정금지",
        "건드리지말고",
        "수정없이",
        "고치지마",
        "건드리지마",
        "읽기전용",
        "확인만",
        "분석만",
        "조회만",
        "점검만",
        "리뷰만",
        "변경하지마",
        "편집하지마",
    ];
    const EN_PHRASES: &[&str] = &[
        "read-only",
        "read only",
        "no edit",
        "no edits",
        "no changes",
        "no modifications",
        "without editing",
        "without modifying",
        "do not edit",
        "do not modify",
        "do not change",
        "do not fix",
        "do not touch",
        "do not write",
        "don't edit",
        "don't modify",
        "don't change",
        "don't fix",
        "don't touch",
        "don't write",
        "only read",
        "only inspect",
        "only check",
        "only analyze",
        "only explain",
        "only review",
    ];
    contains_any_compact(compact, KO_TERMS) || contains_any_en(lower, EN_PHRASES)
}

fn has_rejection_lead(trimmed: &str, lower: &str) -> bool {
    const KO_LEADS: &[&str] = &["ㄴㄴ", "아니", "취소", "중단"];
    for lead in KO_LEADS {
        if let Some(rest) = trimmed.strip_prefix(lead) {
            if rest.is_empty()
                || rest
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace() || ",.!?;:".contains(c))
                    .unwrap_or(true)
            {
                return true;
            }
        }
    }
    const EN_LEADS: &[&str] = &["stop", "cancel", "abort"];
    for lead in EN_LEADS {
        if let Some(rest) = lower.strip_prefix(lead) {
            if rest.is_empty()
                || rest
                    .chars()
                    .next()
                    .map(|c| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(true)
            {
                return true;
            }
        }
    }
    false
}

fn has_action(compact: &str, lower: &str) -> bool {
    const KO_TERMS: &[&str] = &[
        "구현",
        "수정",
        "고쳐",
        "고치",
        "개선",
        "개발",
        "작성",
        "추가",
        "생성",
        "삭제",
        "리팩터",
        "리팩토링",
        "마이그레이션",
        "적용",
        "설치",
        "빌드해",
        "빌드하",
        "빌드돌",
        "빌드시",
        "재빌드",
        "배포",
        "커밋",
        "머지",
        "해결",
        "정리해",
        "만들어",
        "바꿔",
        "올려",
        "테스트해봐",
        "해봐",
        "진행",
        "다해",
        "남은거다해",
        "니가해줘",
        "알아서",
        "다ㄱㄱ",
        "확인후수정",
        "점검및개선",
        "실측및개선",
        "상류수정",
    ];
    const EN_PHRASES: &[&str] = &[
        "implement",
        "fix",
        "refactor",
        "build",
        "create",
        "add",
        "update",
        "modify",
        "edit",
        "delete",
        "remove",
        "migrate",
        "deploy",
        "write",
        "patch",
        "resolve",
        "ship",
        "commit",
        "merge",
        "run test",
        "run tests",
        "rewrite",
    ];
    compact == "ㅇㅇ"
        || contains_any_compact(compact, KO_TERMS)
        || contains_any_en(lower, EN_PHRASES)
}

fn has_question(trimmed: &str, compact: &str, lower: &str) -> bool {
    if trimmed.ends_with('?') {
        return true;
    }
    const KO_TERMS: &[&str] = &[
        "찾아봐",
        "찾아줘",
        "왜안됨",
        "왜안돼",
        "왜그래",
        "설명해",
        "알려줘",
        "뭐야",
        "무엇인가",
        "무슨뜻",
        "어떻게돼",
        "어떻게동작",
        "어떻게생겼",
        "어디에있",
        "이거자동",
    ];
    if contains_any_compact(compact, KO_TERMS) {
        return true;
    }
    const EN_LEADS: &[&str] = &[
        "what ",
        "why ",
        "how does ",
        "how do ",
        "how is ",
        "how are ",
        "how can ",
        "where is ",
        "explain ",
        "describe ",
        "summarize ",
        "show me ",
        "list ",
        "tell me ",
    ];
    EN_LEADS.iter().any(|p| lower.starts_with(p))
}

fn has_ultrawork(compact: &str, lower: &str) -> bool {
    const KO_TERMS: &[&str] = &[
        "끝까지",
        "완주",
        "완결",
        "전부다",
        "다해",
        "남은거다해",
        "알아서다",
        "다ㄱㄱ",
        "자율완결",
        "무개입",
        "커밋까지",
        "머지까지",
        "pr까지",
        "전체구현",
        "본격개발",
    ];
    const EN_PHRASES: &[&str] = &[
        "ulw",
        "ultrawork",
        "end-to-end",
        "end to end",
        "all the way",
        "don't stop until",
        "until tests pass",
        "until all tests pass",
        "finish everything",
        "autonomously",
        "zero-ask",
        "zero ask",
        "through merge",
    ];
    contains_any_compact(compact, KO_TERMS) || contains_any_en(lower, EN_PHRASES)
}

fn has_boulder(compact: &str, lower: &str) -> bool {
    const KO_TERMS: &[&str] = &["체크리스트", "단계별", "로드맵", "마일스톤"];
    const EN_PHRASES: &[&str] = &["boulder", "mvp"];
    contains_any_compact(compact, KO_TERMS)
        || contains_any_en(lower, EN_PHRASES)
        || has_phase_digit(lower)
}

fn has_parallel(compact: &str, lower: &str) -> bool {
    const KO_TERMS: &[&str] = &["최대병렬", "병렬로", "병렬실행", "스웜"];
    const EN_PHRASES: &[&str] = &[
        "swarm",
        "auto-swarm",
        "in parallel",
        "parallelize",
        "fan-out",
    ];
    contains_any_compact(compact, KO_TERMS) || contains_any_en(lower, EN_PHRASES)
}

fn is_path_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-')
}

fn extract_unique_paths(text: &str) -> HashSet<String> {
    let mut seen = HashSet::new();
    for raw_tok in text.split_whitespace() {
        let lower_tok = raw_tok.to_lowercase();
        if lower_tok.contains("http://") || lower_tok.contains("https://") {
            continue;
        }
        let cleaned = raw_tok.trim_matches(|c: char| !is_path_token_char(c));
        if cleaned.is_empty() || cleaned == "/" || cleaned.starts_with("//") {
            continue;
        }
        if !cleaned.contains('/') {
            continue;
        }
        let is_dir = cleaned.ends_with('/');
        let has_ext = cleaned
            .rsplit('/')
            .next()
            .and_then(|base| base.rsplit_once('.'))
            .map(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 10)
            .unwrap_or(false);
        if is_dir || has_ext {
            seen.insert(cleaned.to_string());
        }
    }
    seen
}

fn count_list_items(text: &str) -> usize {
    let mut count = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            if !rest.trim().is_empty() {
                count += 1;
            }
            continue;
        }
        let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 && trimmed.len() > digit_len {
            let delim = trimmed.as_bytes()[digit_len];
            if delim == b'.' || delim == b')' {
                let after = &trimmed[digit_len + 1..];
                if after.starts_with(char::is_whitespace) && !after.trim().is_empty() {
                    count += 1;
                }
            }
        }
    }
    count
}

fn has_multi_domain(compact: &str, lower: &str) -> bool {
    let mut domains = 0usize;
    if contains_any_compact(compact, &["프론트엔드", "프론트"])
        || contains_any_en(lower, &["frontend", "ui", "react"])
    {
        domains += 1;
    }
    if contains_any_compact(compact, &["백엔드", "서버"])
        || contains_any_en(lower, &["backend", "api"])
    {
        domains += 1;
    }
    if compact.contains("테스트") || contains_any_en(lower, &["test", "tests", "pytest", "unittest"])
    {
        domains += 1;
    }
    if contains_any_compact(compact, &["플러그인", "훅"])
        || contains_any_en(lower, &["plugin", "cli", "hook", "hooks"])
    {
        domains += 1;
    }
    domains >= 2
}

fn is_diagnostic_question(compact: &str, lower: &str) -> bool {
    const KO_DIAGNOSTIC: &[&str] = &[
        "왜안됨",
        "왜안돼",
        "왜안되",
        "왜실패",
        "왜에러",
        "왜오류",
        "왜그래",
        "어떻게고쳐",
        "어떻게고치",
        "어떻게해결",
        "어떻게수정",
        "원인이뭐",
        "이유가뭐",
        "어떻게동작",
    ];
    const KO_EXEC_OVERRIDE: &[&str] = &[
        "확인후수정",
        "점검및개선",
        "실측및개선",
        "수정해줘",
        "고쳐줘",
        "구현해줘",
        "다해",
        "끝까지",
    ];
    if contains_any_compact(compact, KO_DIAGNOSTIC)
        && !contains_any_compact(compact, KO_EXEC_OVERRIDE)
    {
        return true;
    }

    const EN_DIAGNOSTIC_LEADS: &[&str] = &[
        "how do i ",
        "how can i ",
        "how should i ",
        "how to ",
        "why does ",
        "why is ",
        "why did ",
        "why won't ",
        "why doesn't ",
        "what causes ",
        "what is ",
        "what does ",
        "where is ",
        "explain ",
        "can you explain ",
    ];
    const EN_EXEC_COMPOUND: &[&str] = &["and fix", "and implement", "and update", "and edit"];
    if EN_DIAGNOSTIC_LEADS.iter().any(|p| lower.starts_with(p))
        && !contains_any_en(lower, EN_EXEC_COMPOUND)
    {
        return true;
    }
    false
}

fn classify_category(
    compact: &str,
    lower: &str,
    should_swarm: bool,
    ultrawork: bool,
    should_boulder: bool,
    estimated_slices: usize,
) -> &'static str {
    const VISUAL_KO: &[&str] = &[
        "디자인",
        "화면",
        "스타일",
        "레이아웃",
        "차트",
        "스크린샷",
        "컴포넌트",
        "버튼",
        "모달",
    ];
    const VISUAL_EN: &[&str] = &[
        "ui",
        "ux",
        "css",
        "layout",
        "animation",
        "animations",
        "chart",
        "charts",
        "screenshot",
        "screenshots",
        "component",
        "components",
    ];
    if contains_any_compact(compact, VISUAL_KO) || contains_any_en(lower, VISUAL_EN) {
        return "visual";
    }

    const OPS_KO: &[&str] = &[
        "배포",
        "설치",
        "도커",
        "쿠버네티스",
        "인프라",
        "백업",
        "릴리즈",
        "머지",
        "훅",
        "파이프라인",
        "환경변수",
    ];
    const OPS_EN: &[&str] = &[
        "deploy",
        "install",
        "docker",
        "k8s",
        "kubernetes",
        "terraform",
        "ci/cd",
        "ci",
        "cd",
        "github actions",
        "github action",
        "systemd",
        "hook",
        "hooks",
        "backup",
        "release",
        "merge",
        "pr",
    ];
    if contains_any_compact(compact, OPS_KO) || contains_any_en(lower, OPS_EN) {
        return "ops";
    }

    const DEEP_KO: &[&str] = &[
        "아키텍처",
        "리팩터",
        "리팩토링",
        "마이그레이션",
        "근본원인",
        "전체설계",
    ];
    const DEEP_EN: &[&str] = &[
        "architecture",
        "refactor",
        "migration",
        "root-cause",
        "root cause",
    ];
    if should_swarm
        || ultrawork
        || should_boulder
        || estimated_slices >= 2
        || contains_any_compact(compact, DEEP_KO)
        || contains_any_en(lower, DEEP_EN)
    {
        return "deep";
    }

    const RESEARCH_KO: &[&str] = &["조사", "분석", "점검", "찾아봐", "리뷰"];
    const RESEARCH_EN: &[&str] = &["research", "investigate", "audit", "analyze", "survey"];
    if contains_any_compact(compact, RESEARCH_KO) || contains_any_en(lower, RESEARCH_EN) {
        return "research";
    }

    "quick"
}

/// Classify Korean/English prompt intent, auto-swarm eligibility, and Boulder/Ultrawork mode.
pub fn classify_prompt(text: &str) -> Classification {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return read_only_result(vec!["empty".to_string()], 1.0);
    }

    let normalized = normalize_quotes(trimmed);
    let lower = normalized.to_lowercase();
    let compact = compact_ko(&normalized);
    let mut signals = Vec::new();

    if has_explicit_read_only(&compact, &lower) {
        signals.push("explicit_read_only".to_string());
        return read_only_result(signals, 0.96);
    }

    let action = has_action(&compact, &lower);
    let question = has_question(trimmed, &compact, &lower);
    let ultrawork = has_ultrawork(&compact, &lower);
    let parallel = has_parallel(&compact, &lower);
    let mut boulder = has_boulder(&compact, &lower);

    if has_rejection_lead(trimmed, &lower) && !action && !ultrawork {
        signals.push("rejection".to_string());
        return read_only_result(signals, 0.90);
    }

    if is_diagnostic_question(&compact, &lower) && !ultrawork && !parallel {
        signals.push("diagnostic_question".to_string());
        return read_only_result(signals, 0.90);
    }

    if question && !action && !ultrawork && !parallel {
        signals.push("question".to_string());
        return read_only_result(signals, 0.88);
    }

    if action {
        signals.push("action".to_string());
    }
    if question {
        signals.push("question".to_string());
    }
    if ultrawork {
        signals.push("ultrawork".to_string());
    }
    if parallel {
        signals.push("parallel".to_string());
    }
    if boulder {
        signals.push("boulder".to_string());
    }

    if !action && !ultrawork && !parallel && !boulder {
        signals.push("no_action_signal".to_string());
        return read_only_result(signals, 0.65);
    }

    let unique_paths = extract_unique_paths(&normalized);
    let list_items = count_list_items(&normalized);
    let multi_domain = has_multi_domain(&compact, &lower);

    if unique_paths.len() >= 2 {
        signals.push(format!("multi_path:{}", unique_paths.len()));
    }
    if list_items >= 2 {
        signals.push(format!("list_items:{}", list_items));
    }
    if multi_domain {
        signals.push("multi_domain".to_string());
    }
    if list_items >= 3 {
        boulder = true;
        if !signals.iter().any(|s| s == "boulder") {
            signals.push("boulder_list".to_string());
        }
    }

    let path_slices = if unique_paths.len() >= 2 {
        unique_paths.len()
    } else {
        0
    };
    let list_slices = if list_items >= 2 { list_items } else { 0 };
    let base_slices = if parallel || multi_domain { 2 } else { 1 };
    let mut estimated_slices = path_slices.max(list_slices).max(base_slices);
    let mut should_swarm = parallel || estimated_slices >= 2;

    let (intent, should_boulder, confidence) = if ultrawork {
        ("ultrawork", true, 0.92)
    } else if should_swarm {
        let conf = if parallel || unique_paths.len() >= 2 || list_items >= 2 {
            0.86
        } else {
            0.78
        };
        ("auto_swarm", true, conf)
    } else if boulder {
        ("boulder", true, 0.82)
    } else {
        should_swarm = false;
        estimated_slices = 1;
        ("single", false, 0.75)
    };

    Classification {
        intent: intent.to_string(),
        category: classify_category(
            &compact,
            &lower,
            should_swarm,
            ultrawork,
            should_boulder,
            estimated_slices,
        )
        .to_string(),
        read_only: false,
        should_swarm,
        should_boulder,
        ultrawork,
        estimated_slices,
        signals,
        confidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_read_only_questions() {
        for sample in [
            "",
            "   ",
            "이 파일이 어디에 있는지 찾아봐",
            "이거 왜 안됨?",
            "아키텍처 설명해줘",
            "이거 자동 실행되는 건가요?",
            "Explain how Stop hooks work in Antigravity",
            "Where is the classifier defined?",
            "Why does this test fail?",
            "ㄴㄴ 그건 하지마",
        ] {
            let res = classify_prompt(sample);
            assert_eq!(res.intent, "read_only", "sample: {}", sample);
            assert!(res.read_only, "sample: {}", sample);
            assert!(!res.should_swarm, "sample: {}", sample);
            assert!(!res.should_boulder, "sample: {}", sample);
        }
    }

    #[test]
    fn explicit_no_edit_overrides_action_words() {
        for sample in [
            "수정하지 말고 분석만 해줘",
            "버그 찾아서 확인만 해줘, 건드리지 마",
            "Read-only review of src/api.rs and src/db.rs",
            "Do not modify any files, only inspect src/hooks.rs",
            "Don’t edit the code, just explain how to fix it",
        ] {
            let res = classify_prompt(sample);
            assert_eq!(res.intent, "read_only", "sample: {}", sample);
            assert!(res.read_only, "sample: {}", sample);
            assert!(!res.should_swarm, "sample: {}", sample);
        }
    }

    #[test]
    fn action_with_inspection_triggers_execution() {
        for sample in ["확인후수정해줘", "점검 및 개선해줘", "실측 및 개선 진행"] {
            let res = classify_prompt(sample);
            assert!(!res.read_only, "sample: {}", sample);
            assert_ne!(res.intent, "read_only", "sample: {}", sample);
        }
    }

    #[test]
    fn single_slice_and_word_boundaries() {
        let res = classify_prompt("Fix typo in README.md");
        assert_eq!(res.intent, "single");
        assert!(!res.should_swarm);
        assert!(!res.should_boulder);
        assert_eq!(res.estimated_slices, 1);

        let ko = classify_prompt("src/state.rs의 sanitize 함수 버그 하나 수정해줘");
        assert_eq!(ko.intent, "single");
        assert!(!ko.should_swarm);

        // Word-boundary check: "address" must not trigger "add".
        let wb = classify_prompt("What is the address?");
        assert_eq!(wb.intent, "read_only");
    }

    #[test]
    fn multi_slice_auto_swarm_detection() {
        let prompt = "다음을 구현해줘:\n1. src/state.rs\n2. src/hooks.rs\n3. tests/integration.rs";
        let res = classify_prompt(prompt);
        assert_eq!(res.intent, "auto_swarm");
        assert!(res.should_swarm);
        assert!(res.should_boulder);
        assert!(res.estimated_slices >= 3);

        let par = classify_prompt("최대병렬로 API와 테스트 작성해줘");
        assert!(par.should_swarm);
        assert!(par.estimated_slices >= 2);

        let dom = classify_prompt("Implement frontend UI and backend API updates");
        assert_eq!(dom.intent, "auto_swarm");
        assert!(dom.should_swarm);
    }

    #[test]
    fn boulder_mode_without_swarm() {
        let res = classify_prompt("Phase 1 MVP 체크리스트 작성해줘");
        assert_eq!(res.intent, "boulder");
        assert!(res.should_boulder);
        assert!(!res.should_swarm);
    }

    #[test]
    fn ultrawork_mode_ko_and_en() {
        for sample in [
            "남은거다해 끝까지 커밋까지 완료해줘",
            "ulw implement and verify src/a.rs and src/b.rs until all tests pass",
            "Fix src/hooks.rs end-to-end autonomously",
        ] {
            let res = classify_prompt(sample);
            assert_eq!(res.intent, "ultrawork", "sample: {}", sample);
            assert!(res.ultrawork, "sample: {}", sample);
            assert!(res.should_boulder, "sample: {}", sample);
            assert!(!res.read_only, "sample: {}", sample);
        }
    }

    #[test]
    fn urls_not_counted_as_multi_file_paths() {
        let res = classify_prompt("https://example.com/a/b.rs 참고해서 버그 수정해줘");
        assert_eq!(res.intent, "single");
        assert!(!res.should_swarm);
    }

    #[test]
    fn diagnostic_questions_and_negations_are_read_only() {
        for sample in [
            "프론트와 백엔드 빌드가 왜 안됨?",
            "How do I fix frontend and backend?",
            "수정 금지, 원인만 파악해",
            "No edits please, review src/hooks.rs",
            "변경 금지하고 src/state.rs 분석해줘",
            "No changes, just inspect frontend and backend",
        ] {
            let res = classify_prompt(sample);
            assert_eq!(res.intent, "read_only", "sample: {}", sample);
            assert!(res.read_only, "sample: {}", sample);
            assert!(!res.should_swarm, "sample: {}", sample);
        }

        for exec in [
            "프론트와 백엔드 빌드해줘",
            "Fix frontend and backend",
            "확인후수정해줘",
            "점검 및 개선해줘",
        ] {
            let res = classify_prompt(exec);
            assert!(!res.read_only, "exec sample: {}", exec);
        }
        assert_eq!(classify_prompt("프론트와 백엔드 빌드해줘").intent, "auto_swarm");
        assert_eq!(classify_prompt("Fix frontend and backend").intent, "auto_swarm");
    }

    #[test]
    fn category_routing_ko_and_en() {
        // research (read-only + action-with-analysis)
        assert_eq!(classify_prompt("아키텍처 설명해줘").category, "research");
        assert_eq!(
            classify_prompt("Investigate how hooks are registered").category,
            "research"
        );
        assert_eq!(
            classify_prompt("Analyze logs and update report").category,
            "research"
        );
        assert_eq!(
            classify_prompt("보안 점검 결과 문서 작성해줘").category,
            "research"
        );

        // visual
        assert_eq!(
            classify_prompt("버튼 레이아웃 CSS 스타일 수정해줘").category,
            "visual"
        );
        assert_eq!(
            classify_prompt("Update chart component animation").category,
            "visual"
        );

        // ops
        assert_eq!(
            classify_prompt("배포 파이프라인과 도커 설정 수정해줘").category,
            "ops"
        );
        assert_eq!(
            classify_prompt("Update github actions workflow and deploy hook").category,
            "ops"
        );

        // deep
        assert_eq!(
            classify_prompt("전체 설계 아키텍처 리팩토링 진행해줘").category,
            "deep"
        );
        assert_eq!(
            classify_prompt("Fix root-cause migration bug").category,
            "deep"
        );
        assert_eq!(
            classify_prompt("다음을 구현해줘:\n1. src/a.rs\n2. src/b.rs").category,
            "deep"
        );

        // quick
        assert_eq!(classify_prompt("Fix typo in README.md").category, "quick");
        assert_eq!(
            classify_prompt("src/state.rs의 오타 하나 수정해줘").category,
            "quick"
        );
    }
}
