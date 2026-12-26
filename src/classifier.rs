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
        "등록",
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
        "착수",
        "리빌드",
        "정리",
        "이식",
        "선별이식",
        "반영",
        "처리",
        "무조건해",
        "너가해",
        "헤결",
        "제거",
        "교체",
        "전환",
        "보강",
        "정규화",
        "안정화",
        "최적화",
        "업그레이드",
        "고도화",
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
        "file issue",
        "file an issue",
        "open pr",
        "open a pr",
    ];
    matches!(compact, "ㅇ" | "ㅇㅇ" | "ㅇㅇㅇ" | "ㄱ" | "ㄱㄱ" | "ㄱㄱㄱ")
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
        "판단좀",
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
        "싹다",
        "선별이식",
        "다처리",
        "모두다",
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
        "어떻게돼",
        "판단좀",
        "좋을까",
        "괜찮을까",
        "필요할까",
        "필요한가",
        "맞을까",
        "맞나",
        "할까",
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
        "착수",
        "선별이식",
        "무조건해",
        "다ㄱㄱ",
    ];
    if (contains_any_compact(compact, KO_DIAGNOSTIC)
        || (compact.contains("왜")
            && (compact.contains("안됨") || compact.contains("안돼") || compact.contains("안되"))))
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

const OUTER_HARNESS_TAGS: &[&str] = &[
    "t3_code_instructions",
    "user_request",
    "runtime_info",
    "additional_metadata",
    "system_message",
    "context_summary",
];

fn match_outer_tag(lower: &str, pos: usize) -> Option<&'static str> {
    let rest = lower.get(pos..)?;
    if !rest.starts_with('<') {
        return None;
    }
    for &tag in OUTER_HARNESS_TAGS {
        let open_end = 1 + tag.len();
        if rest.as_bytes().get(1..open_end) == Some(tag.as_bytes())
            && rest.as_bytes().get(open_end) == Some(&b'>')
        {
            return Some(tag);
        }
    }
    None
}

fn find_next_pair_tag(lower: &str, from: usize, open: &str, close: &str) -> Option<(usize, bool)> {
    let slice = lower.get(from..)?;
    let next_open = slice.find(open).map(|i| from + i);
    let next_close = slice.find(close).map(|i| from + i);
    match (next_open, next_close) {
        (Some(o), Some(c)) if o < c => Some((o, true)),
        (Some(_), Some(c)) => Some((c, false)),
        (Some(o), None) => Some((o, true)),
        (None, Some(c)) => Some((c, false)),
        (None, None) => None,
    }
}

fn find_next_outer_tag(lower: &str, from: usize) -> Option<usize> {
    let mut scan = from;
    while let Some(rel) = lower.get(scan..)?.find('<') {
        let idx = scan + rel;
        if match_outer_tag(lower, idx).is_some() {
            return Some(idx);
        }
        scan = idx + 1;
    }
    None
}

/// Extract the effective user utterance from T3 Code / harness XML-wrapped prompts.
/// Uses a single-pass, depth-aware outer envelope parser so literal XML tags inside
/// `<user_request>` (such as `<runtime_info>` or nested `<user_request>`) are preserved.
/// Returns `raw.trim()` untouched when input does not start with an outer harness tag.
pub fn extract_effective_user_prompt(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let first_pos = match lower.char_indices().find(|&(_, ch)| !ch.is_whitespace()) {
        Some((idx, _)) => idx,
        None => return String::new(),
    };
    if match_outer_tag(&lower, first_pos).is_none() {
        return raw.trim().to_string();
    }

    let mut pos = first_pos;
    let mut found_user_request = false;
    let mut user_requests: Vec<String> = Vec::new();
    let mut plain_parts: Vec<String> = Vec::new();

    while pos < raw.len() {
        let Some(ws_skip) = raw
            .get(pos..)
            .and_then(|s| s.char_indices().find(|&(_, ch)| !ch.is_whitespace()).map(|(i, _)| i))
        else {
            break;
        };
        pos += ws_skip;

        if let Some(tag) = match_outer_tag(&lower, pos) {
            let open = format!("<{}>", tag);
            let close = format!("</{}>", tag);
            let inner_start = pos + open.len();

            if tag == "user_request" {
                found_user_request = true;
                let mut scan = inner_start;
                let mut depth = 1usize;
                let mut closed_end: Option<(usize, usize)> = None;
                let mut last_close: Option<(usize, usize)> = None;

                while let Some((idx, is_open)) = find_next_pair_tag(&lower, scan, &open, &close) {
                    if is_open {
                        depth += 1;
                        scan = idx + open.len();
                    } else {
                        let end_after = idx + close.len();
                        last_close = Some((idx, end_after));
                        depth -= 1;
                        scan = end_after;
                        if depth == 0 {
                            closed_end = Some((idx, end_after));
                            break;
                        }
                    }
                }

                let (body_end, next_pos) = closed_end
                    .or(last_close)
                    .unwrap_or((raw.len(), raw.len()));
                if raw.is_char_boundary(inner_start) && raw.is_char_boundary(body_end) {
                    let body = raw[inner_start..body_end].trim();
                    if !body.is_empty() {
                        user_requests.push(body.to_string());
                    }
                }
                pos = next_pos;
                continue;
            }

            // Skip outer metadata blocks with same-tag nesting awareness.
            let mut scan = inner_start;
            let mut depth = 1usize;
            let mut next_pos: Option<usize> = None;
            while let Some((idx, is_open)) = find_next_pair_tag(&lower, scan, &open, &close) {
                if is_open {
                    depth += 1;
                    scan = idx + open.len();
                } else {
                    depth -= 1;
                    scan = idx + close.len();
                    if depth == 0 {
                        next_pos = Some(scan);
                        break;
                    }
                }
            }
            if let Some(after) = next_pos {
                pos = after;
            } else if tag == "t3_code_instructions" {
                pos = lower
                    .get(inner_start..)
                    .and_then(|s| s.find("<user_request>"))
                    .map(|rel| inner_start + rel)
                    .unwrap_or(raw.len());
            } else {
                pos = raw.len();
            }
            continue;
        }

        // Top-level plain text between/after harness tags (e.g. un-tagged request or t3_feedback line).
        let line_end = raw
            .get(pos..)
            .and_then(|s| s.find('\n'))
            .map(|rel| pos + rel + 1)
            .unwrap_or(raw.len());
        let tag_end = find_next_outer_tag(&lower, pos).unwrap_or(raw.len());
        let end = line_end.min(tag_end);
        if raw.is_char_boundary(pos) && raw.is_char_boundary(end) {
            let chunk = raw[pos..end].trim();
            if !chunk.is_empty()
                && !chunk.starts_with("`t3_feedback` reports are wanted and cheap.")
            {
                plain_parts.push(chunk.to_string());
            }
        }
        pos = if end > pos { end } else { raw.len() };
    }

    if found_user_request {
        user_requests.join("\n\n")
    } else {
        plain_parts.join("\n")
    }
}

/// Detect a nested sub-agent role prompt starting with `"act as the <role> sub-agent"`
/// (or `"act as a <role> sub-agent"`, case-insensitive).
pub fn detect_nested_subagent_role(text: &str) -> Option<&'static str> {
    let lower = text.trim_start().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("act as the ")
        .or_else(|| lower.strip_prefix("act as a "))?;
    let rest = rest.trim_start();
    let role_end = rest.find(char::is_whitespace)?;
    let role_tok = &rest[..role_end];
    let after_role = rest[role_end..].trim_start();
    let after_sub = after_role
        .strip_prefix("sub-agent")
        .or_else(|| after_role.strip_prefix("subagent"))?;
    if let Some(next_ch) = after_sub.chars().next() {
        if next_ch.is_ascii_alphanumeric() || next_ch == '_' {
            return None;
        }
    }
    match role_tok {
        "review" | "reviewer" => Some("review"),
        "research" | "researcher" => Some("research"),
        "design" | "designer" => Some("design"),
        "implementation" | "implementer" => Some("implementation"),
        "test" | "tester" | "testing" => Some("test"),
        "general" => Some("general"),
        _ => None,
    }
}

/// Classify an already-extracted effective user prompt (no wrapper stripping).
pub(crate) fn classify_effective_prompt(effective: &str) -> Classification {
    let trimmed = effective.trim();
    if trimmed.is_empty() {
        return read_only_result(vec!["empty".to_string()], 1.0);
    }

    let nested_role = detect_nested_subagent_role(trimmed);
    if matches!(nested_role, Some("review" | "research" | "design")) {
        return read_only_result(vec!["nested_readonly_subagent".to_string()], 0.98);
    }

    let normalized = normalize_quotes(trimmed);
    let lower = normalized.to_lowercase();
    let compact = compact_ko(&normalized);
    let mut signals = Vec::new();

    if has_explicit_read_only(&compact, &lower) {
        signals.push("explicit_read_only".to_string());
        return read_only_result(signals, 0.96);
    }

    if let Some(role) = nested_role {
        return Classification {
            intent: "single".to_string(),
            category: classify_category(&compact, &lower, false, false, false, 1).to_string(),
            read_only: false,
            should_swarm: false,
            should_boulder: false,
            ultrawork: false,
            estimated_slices: 1,
            signals: vec![format!("nested_subagent:{}", role)],
            confidence: 0.92,
        };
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

/// Classify Korean/English prompt intent, auto-swarm eligibility, and Boulder/Ultrawork mode.
pub fn classify_prompt(text: &str) -> Classification {
    let effective = extract_effective_user_prompt(text);
    classify_effective_prompt(&effective)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessNotification {
    PrMerged {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PrClosed {
        number: Option<u64>,
        url: Option<String>,
        repo: Option<String>,
    },
    PrUpdate {
        number: Option<u64>,
        url: Option<String>,
        has_failure: bool,
    },
    SessionResume,
    DelegatedTaskUpdate {
        task_id: String,
        status: String,
    },
    InterThreadMessage {
        body: String,
    },
    HarnessNoise {
        reason: String,
    },
    ScheduledTask {
        body: String,
    },
}

fn extract_task_id_from_json_substring(text: &str) -> Option<String> {
    let mut scan = 0usize;
    while let Some(rel) = text.get(scan..)?.find('{') {
        let start = scan + rel;
        let mut de =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        if let Some(Ok(serde_json::Value::Object(map))) = de.next() {
            if let Some(id) = map
                .get("taskId")
                .or_else(|| map.get("task_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().any(|c| c.is_alphanumeric()))
            {
                return Some(crate::state::truncate_chars(id, 128));
            }
        }
        scan = start + 1;
    }
    None
}

fn normalize_delegate_status_word(word: &str) -> Option<&'static str> {
    match word {
        "completed" | "finished" => Some("completed"),
        "failed" | "error" => Some("failed"),
        "cancelled" | "canceled" => Some("cancelled"),
        _ => None,
    }
}

fn parse_leading_positive_u64(s: &str) -> Option<u64> {
    let digits_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    s[..digits_len].parse::<u64>().ok().filter(|&n| n >= 1)
}

fn extract_first_http_url(text: &str) -> Option<String> {
    let https_idx = text.find("https://");
    let http_idx = text.find("http://");
    let start = match (https_idx, http_idx) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let tail = &text[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\''))
        .unwrap_or(tail.len());
    let cleaned = tail[..end].trim_end_matches(['.', ',', ';']);
    if cleaned.is_empty() {
        None
    } else {
        Some(crate::state::truncate_chars(cleaned, 512))
    }
}

fn extract_inter_thread_body(trimmed: &str) -> Option<String> {
    if let Some(bracket_idx) = trimmed.find(']') {
        let after_bracket = &trimmed[bracket_idx + 1..];
        if let Some(nl_rel) = after_bracket.find('\n') {
            let before_nl = after_bracket[..nl_rel].trim_end_matches('\r').trim();
            if before_nl.is_empty() {
                let body = after_bracket[nl_rel + 1..].trim();
                return (!body.is_empty()).then(|| body.to_string());
            }
        }
    }
    if let Some((_, after_blank)) = trimmed
        .split_once("\r\n\r\n")
        .or_else(|| trimmed.split_once("\n\n"))
    {
        let body = after_blank.trim();
        return (!body.is_empty()).then(|| body.to_string());
    }
    if let Some(bracket_idx) = trimmed.find(']') {
        let after_bracket = &trimmed[bracket_idx + 1..];
        if let Some(nl_rel) = after_bracket.find('\n') {
            let body = after_bracket[nl_rel + 1..].trim();
            return (!body.is_empty()).then(|| body.to_string());
        }
    }
    None
}

/// Detect structured harness notifications (PR lifecycle, session resume, delegated tasks, inter-thread messages).
pub fn detect_harness_notification(effective_prompt: &str) -> Option<HarnessNotification> {
    let trimmed = effective_prompt.trim();
    if trimmed.is_empty() {
        return None;
    }

    let first_line = trimmed.lines().next().unwrap_or("");

    if let Some(rest) = first_line.strip_prefix("Pull request #") {
        let prefix_num = parse_leading_positive_u64(rest);
        let url = extract_first_http_url(rest);
        let number = url
            .as_deref()
            .and_then(crate::pr::parse_pr_number)
            .or(prefix_num);
        let repo = url.as_deref().and_then(crate::pr::parse_pr_repo);
        let rest_lower = rest.to_ascii_lowercase();
        if rest_lower.contains(" was merged") {
            return Some(HarnessNotification::PrMerged { number, url, repo });
        }
        if rest_lower.contains(" was closed") {
            return Some(HarnessNotification::PrClosed { number, url, repo });
        }
        return None;
    }

    if let Some(rest) = first_line.strip_prefix("Update on pull request #") {
        let prefix_num = parse_leading_positive_u64(rest);
        let url = extract_first_http_url(rest);
        let number = url
            .as_deref()
            .and_then(crate::pr::parse_pr_number)
            .or(prefix_num);
        let lower = trimmed.to_ascii_lowercase();
        let has_failure = lower.contains("checks failed")
            || lower.contains("check failed")
            || lower.contains("review requested changes");
        return Some(HarnessNotification::PrUpdate {
            number,
            url,
            has_failure,
        });
    }

    if trimmed.starts_with("Continue where you left off. Your last turn was cut short") {
        return Some(HarnessNotification::SessionResume);
    }

    if first_line.starts_with("Predict the human user's next message") {
        return Some(HarnessNotification::HarnessNoise {
            reason: "predict_next_message".to_string(),
        });
    }

    if first_line.starts_with("Read the message with t3_thread_read")
        || (trimmed.contains("Read the message with t3_thread_read")
            && (trimmed.contains('{') || trimmed.starts_with("[T3 Code:")))
    {
        return Some(HarnessNotification::HarnessNoise {
            reason: "t3_thread_read".to_string(),
        });
    }

    if trimmed.starts_with("[T3 Code: scheduled task ") {
        return match extract_inter_thread_body(trimmed) {
            Some(body) => Some(HarnessNotification::ScheduledTask { body }),
            None => Some(HarnessNotification::HarnessNoise {
                reason: "empty_scheduled_task".to_string(),
            }),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("Delegated task ") {
        let rest_trimmed = rest.trim_start();
        let (first_tok, after_first) = match rest_trimmed.find(char::is_whitespace) {
            Some(idx) => (&rest_trimmed[..idx], rest_trimmed[idx..].trim()),
            None => (rest_trimmed, ""),
        };
        let clean_first = first_tok.trim_end_matches([':', ',', '.', ';', '!', '?']);
        let first_lower = clean_first.to_ascii_lowercase();
        if let Some(status) = normalize_delegate_status_word(&first_lower) {
            if let Some(task_id) = extract_task_id_from_json_substring(trimmed) {
                return Some(HarnessNotification::DelegatedTaskUpdate {
                    task_id,
                    status: status.to_string(),
                });
            }
            if after_first.to_ascii_lowercase().contains("task_status") {
                return Some(HarnessNotification::DelegatedTaskUpdate {
                    task_id: String::new(),
                    status: status.to_string(),
                });
            }
            return None;
        }

        if after_first.is_empty() {
            return None;
        }
        let task_id = clean_first;
        if task_id.is_empty() || !task_id.chars().any(|c| c.is_alphanumeric()) {
            return None;
        }
        let status_line = after_first.lines().next().unwrap_or("").to_ascii_lowercase();
        let status = status_line
            .split(|c: char| !c.is_ascii_alphanumeric())
            .find_map(normalize_delegate_status_word)?;
        return Some(HarnessNotification::DelegatedTaskUpdate {
            task_id: task_id.to_string(),
            status: status.to_string(),
        });
    }

    if trimmed.starts_with("[T3 Code: the agent in T3 thread ") {
        let body = extract_inter_thread_body(trimmed)?;
        return Some(HarnessNotification::InterThreadMessage { body });
    }

    None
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

    #[test]
    fn t3_code_wrapper_extracts_effective_user_prompt() {
        let wrapped_single = concat!(
            "<t3_code_instructions>\n",
            "## T3 Code interaction mode: Default\n",
            "- Bullet one\n- Bullet two\n- Bullet three\n",
            "### Visuals and preview\n",
            "Show chart and screenshot with preview_open.\n",
            "</t3_code_instructions>\n\n",
            "<user_request>\n실측테스트\n</user_request>",
            "<runtime_info>In case you're asked: harness info.</runtime_info>\n",
            "`t3_feedback` reports are wanted and cheap. Send one, then continue.\n",
            "<ADDITIONAL_METADATA>\n2026-12-21\n</ADDITIONAL_METADATA>\n",
            "<SYSTEM_MESSAGE>\n[agentworkflow:auto-swarm] ignore\n</SYSTEM_MESSAGE>"
        );
        assert_eq!(extract_effective_user_prompt(wrapped_single), "실측테스트");
        let single_cls = classify_prompt(wrapped_single);
        assert_ne!(single_cls.category, "visual");
        assert!(!single_cls.should_swarm);
        assert_ne!(single_cls.intent, "auto_swarm");

        let wrapped_ro = concat!(
            "<t3_code_instructions>\nDo not edit unless asked.\n### Visuals\nchart\n</t3_code_instructions>\n",
            "<user_request>\n왜 안됨?\n</user_request><runtime_info>info</runtime_info>"
        );
        assert_eq!(extract_effective_user_prompt(wrapped_ro), "왜 안됨?");
        let ro_cls = classify_prompt(wrapped_ro);
        assert!(ro_cls.read_only);
        assert_eq!(ro_cls.intent, "read_only");
        assert_eq!(ro_cls.category, "research");

        let wrapped_swarm = concat!(
            "<t3_code_instructions>\n## Mode\n</t3_code_instructions>\n",
            "<user_request>\n프론트엔드와 백엔드 모두 수정하고 테스트해줘\n</user_request>"
        );
        assert_eq!(
            extract_effective_user_prompt(wrapped_swarm),
            "프론트엔드와 백엔드 모두 수정하고 테스트해줘"
        );
        let swarm_cls = classify_prompt(wrapped_swarm);
        assert_eq!(swarm_cls.intent, "auto_swarm");
        assert!(swarm_cls.should_swarm);

        let prose = "Fix the <user_request> parser in src/classifier.rs";
        assert_eq!(extract_effective_user_prompt(prose), prose);

        let multi = concat!(
            "<USER_REQUEST>\n첫 번째 요청\n</USER_REQUEST>\n",
            "<USER_REQUEST>\n두 번째 요청\n</USER_REQUEST>"
        );
        assert_eq!(
            extract_effective_user_prompt(multi),
            "첫 번째 요청\n\n두 번째 요청"
        );

        let unclosed = concat!(
            "<t3_code_instructions>\n### Visuals\nscreenshot chart\n",
            "<user_request>\n한글 질문 왜 안됨?\n</user_request>"
        );
        assert_eq!(extract_effective_user_prompt(unclosed), "한글 질문 왜 안됨?");

        // Literal inner tags inside <user_request> must be preserved verbatim.
        let inner_runtime = "<user_request>왜 <runtime_info> 처리가 안됨?</user_request>";
        assert_eq!(
            extract_effective_user_prompt(inner_runtime),
            "왜 <runtime_info> 처리가 안됨?"
        );
        assert!(classify_prompt(inner_runtime).read_only);

        let nested_balanced =
            "<user_request>예시 <user_request>내용</user_request> 수정해줘</user_request>";
        assert_eq!(
            extract_effective_user_prompt(nested_balanced),
            "예시 <user_request>내용</user_request> 수정해줘"
        );
        assert!(!classify_prompt(nested_balanced).read_only);

        // Unbalanced inner literal tag falls back to last </user_request> and stays clean.
        let nested_unbalanced =
            "<user_request><user_request> 파서 수정해줘</user_request><runtime_info>info</runtime_info>";
        assert_eq!(
            extract_effective_user_prompt(nested_unbalanced),
            "<user_request> 파서 수정해줘"
        );

        let empty_ur = "<t3_code_instructions>chart</t3_code_instructions><user_request>   </user_request>";
        assert_eq!(extract_effective_user_prompt(empty_ur), "");
    }

    #[test]
    fn detect_harness_notification_all_variants_and_non_notifications() {
        // 1. PrMerged (with url + parens, and without parens/url)
        assert_eq!(
            detect_harness_notification(
                "Pull request #42 (https://github.com/owner/repo/pull/42) was merged"
            ),
            Some(HarnessNotification::PrMerged {
                number: Some(42),
                url: Some("https://github.com/owner/repo/pull/42".to_string()),
                repo: Some("owner/repo".to_string()),
            })
        );
        assert_eq!(
            detect_harness_notification("Pull request #77 was merged."),
            Some(HarnessNotification::PrMerged {
                number: Some(77),
                url: None,
                repo: None,
            })
        );
        // Long URL is truncated safely on UTF-8 boundary to 512 chars.
        let long_url = format!(
            "https://github.com/owner/repo/pull/99?note={}",
            "가".repeat(600)
        );
        match detect_harness_notification(&format!("Pull request #99 ({}) was merged", long_url)) {
            Some(HarnessNotification::PrMerged {
                number: Some(99),
                url: Some(u),
                repo: Some(r),
            }) => {
                assert_eq!(u.chars().count(), 512);
                assert_eq!(r, "owner/repo");
            }
            other => panic!("unexpected PrMerged: {:?}", other),
        }

        // 2. PrClosed
        assert_eq!(
            detect_harness_notification(
                "Pull request #18 (https://github.com/owner/repo/pull/18) was closed"
            ),
            Some(HarnessNotification::PrClosed {
                number: Some(18),
                url: Some("https://github.com/owner/repo/pull/18".to_string()),
                repo: Some("owner/repo".to_string()),
            })
        );
        assert_eq!(
            detect_harness_notification("Pull request #19 was closed"),
            Some(HarnessNotification::PrClosed {
                number: Some(19),
                url: None,
                repo: None,
            })
        );

        // 3. PrUpdate (failure vs non-failure)
        assert_eq!(
            detect_harness_notification(
                "Update on pull request #12 (https://github.com/owner/repo/pull/12): CI checks failed"
            ),
            Some(HarnessNotification::PrUpdate {
                number: Some(12),
                url: Some("https://github.com/owner/repo/pull/12".to_string()),
                has_failure: true,
            })
        );
        assert_eq!(
            detect_harness_notification("Update on pull request #13\nBuild check failed on linux"),
            Some(HarnessNotification::PrUpdate {
                number: Some(13),
                url: None,
                has_failure: true,
            })
        );
        assert_eq!(
            detect_harness_notification(
                "Update on pull request #14 (https://github.com/owner/repo/pull/14): Review requested changes"
            ),
            Some(HarnessNotification::PrUpdate {
                number: Some(14),
                url: Some("https://github.com/owner/repo/pull/14".to_string()),
                has_failure: true,
            })
        );
        assert_eq!(
            detect_harness_notification(
                "Update on pull request #15 (https://github.com/owner/repo/pull/15): New review comment"
            ),
            Some(HarnessNotification::PrUpdate {
                number: Some(15),
                url: Some("https://github.com/owner/repo/pull/15".to_string()),
                has_failure: false,
            })
        );
        assert_eq!(
            detect_harness_notification(
                "Update on pull request #16 (https://github.com/owner/repo/pull/16): All checks passed"
            ),
            Some(HarnessNotification::PrUpdate {
                number: Some(16),
                url: Some("https://github.com/owner/repo/pull/16".to_string()),
                has_failure: false,
            })
        );

        // 4. SessionResume
        assert_eq!(
            detect_harness_notification(
                "Continue where you left off. Your last turn was cut short."
            ),
            Some(HarnessNotification::SessionResume)
        );

        // 5. DelegatedTaskUpdate
        assert_eq!(
            detect_harness_notification("Delegated task task-123: finished."),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "task-123".to_string(),
                status: "completed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification("Delegated task worker_1, completed"),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "worker_1".to_string(),
                status: "completed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification("Delegated task worker-2 failed with exit code 1"),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "worker-2".to_string(),
                status: "failed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification("Delegated task worker-3. error"),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "worker-3".to_string(),
                status: "failed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification("Delegated task worker-4 was canceled"),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "worker-4".to_string(),
                status: "cancelled".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification("Delegated task worker-5 cancelled"),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "worker-5".to_string(),
                status: "cancelled".to_string(),
            })
        );
        // Missing/invalid ID or non-terminal status -> None
        assert_eq!(detect_harness_notification("Delegated task : completed"), None);
        assert_eq!(detect_harness_notification("Delegated task task-9 running"), None);
        assert_eq!(detect_harness_notification("Delegated task task-9"), None);

        // 6. InterThreadMessage
        assert_eq!(
            detect_harness_notification(
                "[T3 Code: the agent in T3 thread \"worker-1\" sent a message]\n\nPlease review the patch."
            ),
            Some(HarnessNotification::InterThreadMessage {
                body: "Please review the patch.".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification(
                "[T3 Code: the agent in T3 thread \"worker-2\" sent a message]\nFirst line\n\nSecond paragraph"
            ),
            Some(HarnessNotification::InterThreadMessage {
                body: "First line\n\nSecond paragraph".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification(
                "[T3 Code: the agent in T3 thread \"worker-3\"]:\n\nOnly after blank line"
            ),
            Some(HarnessNotification::InterThreadMessage {
                body: "Only after blank line".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification(
                "[T3 Code: the agent in T3 thread \"worker-4\"]\n   \n  "
            ),
            None
        );

        // Non-notification normal prompts -> None
        for normal in [
            "",
            "   ",
            "src/classifier.rs 수정해줘",
            "Why was Pull request #42 merged?",
            "Explain what 'Continue where you left off. Your last turn was cut short' means",
            "Pull request #42 was opened",
            "Delegated task status check 해줘",
        ] {
            assert_eq!(
                detect_harness_notification(normal),
                None,
                "prompt: {}",
                normal
            );
        }
    }

    #[test]
    fn detect_new_harness_notifications_noise_scheduled_and_task_status_json() {
        assert_eq!(
            detect_harness_notification(
                r#"Delegated task finished. Read the result with task_status {"taskId":"abc-123"}"#
            ),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "abc-123".to_string(),
                status: "completed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification(
                r#"Delegated task failed. Read the result with task_status {"taskId": "job-9"}"#
            ),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "job-9".to_string(),
                status: "failed".to_string(),
            })
        );
        assert_eq!(
            detect_harness_notification(
                r#"Delegated task cancelled. Read the result with task_status {"taskId":"job-10"}"#
            ),
            Some(HarnessNotification::DelegatedTaskUpdate {
                task_id: "job-10".to_string(),
                status: "cancelled".to_string(),
            })
        );

        assert!(matches!(
            detect_harness_notification("Predict the human user's next message based on history."),
            Some(HarnessNotification::HarnessNoise { .. })
        ));
        assert!(matches!(
            detect_harness_notification(
                r#"Read the message with t3_thread_read {"threadId":"t1"}"#
            ),
            Some(HarnessNotification::HarnessNoise { .. })
        ));

        assert_eq!(
            detect_harness_notification(
                "[T3 Code: scheduled task \"nightly-audit\"]\n\nCheck open PRs and report."
            ),
            Some(HarnessNotification::ScheduledTask {
                body: "Check open PRs and report.".to_string(),
            })
        );
        assert!(matches!(
            detect_harness_notification("[T3 Code: scheduled task \"empty\"]\n   "),
            Some(HarnessNotification::HarnessNoise { .. })
        ));
    }

    #[test]
    fn nested_subagent_role_and_expanded_korean_shorthands() {
        assert_eq!(
            detect_nested_subagent_role("Act as the review sub-agent for PR #12."),
            Some("review")
        );
        assert_eq!(
            detect_nested_subagent_role("  act as a research sub-agent and inspect src/a.rs"),
            Some("research")
        );
        assert_eq!(
            detect_nested_subagent_role("Act as the design sub-agent."),
            Some("design")
        );
        assert_eq!(
            detect_nested_subagent_role(
                "Act as the implementation sub-agent. Edit src/a.rs and src/b.rs."
            ),
            Some("implementation")
        );
        assert_eq!(
            detect_nested_subagent_role("Act as a test sub-agent for module X"),
            Some("test")
        );
        assert_eq!(
            detect_nested_subagent_role("Act as a general sub-agent."),
            Some("general")
        );
        assert_eq!(
            detect_nested_subagent_role("Please act as the review sub-agent"),
            None
        );

        // Read-only nested sub-agents stay read_only even with action words & multiple paths
        for ro_prompt in [
            "Act as the review sub-agent. Implement checks across src/a.rs and src/b.rs.",
            "Act as a research sub-agent. Update findings for src/a.rs and src/b.rs.",
            "Act as the design sub-agent. Create architecture across frontend and backend.",
        ] {
            let cls = classify_prompt(ro_prompt);
            assert!(cls.read_only, "prompt: {}", ro_prompt);
            assert_eq!(cls.intent, "read_only");
            assert!(cls.signals.contains(&"nested_readonly_subagent".to_string()));
        }

        // Write nested sub-agents are forced to single (no swarm / boulder / ultrawork)
        let impl_cls = classify_prompt(
            "Act as the implementation sub-agent. ulw update frontend and backend in src/a.rs and src/b.rs",
        );
        assert!(!impl_cls.read_only);
        assert_eq!(impl_cls.intent, "single");
        assert!(!impl_cls.should_swarm);
        assert!(!impl_cls.should_boulder);
        assert!(!impl_cls.ultrawork);
        assert_eq!(impl_cls.estimated_slices, 1);

        // Expanded Korean shorthands and action terms
        for action_prompt in [
            "ㅇ",
            "ㅇㅇ",
            "ㅇㅇㅇ",
            "ㄱ",
            "ㄱㄱ",
            "ㄱㄱㄱ",
            "착수해",
            "리빌드",
            "안정화",
            "최적화",
            "보강",
        ] {
            let cls = classify_prompt(action_prompt);
            assert!(!cls.read_only, "expected action for: {}", action_prompt);
        }

        // Expanded Korean ultrawork terms
        for ulw_prompt in ["싹다 처리해줘", "선별이식 해줘", "다처리해", "모두다 반영해"] {
            let cls = classify_prompt(ulw_prompt);
            assert!(cls.ultrawork, "expected ultrawork for: {}", ulw_prompt);
            assert_eq!(cls.intent, "ultrawork");
        }

        // Evaluation question with 판단좀 stays read_only
        let eval_q = classify_prompt("이거포크해서반입하면좋을까 판단좀");
        assert!(eval_q.read_only);
        assert_eq!(eval_q.intent, "read_only");
    }
}
