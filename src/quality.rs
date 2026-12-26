//! Lightweight post-edit incomplete-work, merge-conflict, and comment-slop guard.

use crate::state::truncate_chars;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

const MAX_SCAN_BYTES: u64 = 256 * 1024;
const MAX_SNIPPET_CHARS: usize = 80;
const MIN_SLOP_NON_EMPTY_LINES: usize = 40;
const SLOP_COMMENT_PERCENT_THRESHOLD: usize = 45;

const SKIPPED_EXTENSIONS: &[&str] = &[
    "md", "markdown", "txt", "json", "jsonl", "yaml", "yml", "toml", "lock", "csv", "svg", "png",
    "jpg", "jpeg", "gif", "webp", "pdf", "zip", "zst", "tar", "gz", "wasm", "bin",
];

const NO_HASH_COMMENT_EXTENSIONS: &[&str] = &[
    "rs", "c", "h", "cc", "cpp", "cxx", "hpp", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts",
    "cts", "go", "java", "kt", "kts", "swift", "cs", "zig", "css", "scss", "sql", "lua",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityFinding {
    pub path: String,
    pub line: usize,
    pub kind: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct QualityOptions {
    pub check_comment_slop: bool,
}

fn file_extension_lower(path: &str) -> Option<String> {
    let ext = Path::new(path).extension()?.to_str()?;
    Some(ext.to_ascii_lowercase())
}

fn is_skipped_extension(ext: Option<&str>) -> bool {
    match ext {
        Some(e) => SKIPPED_EXTENSIONS.contains(&e),
        None => false,
    }
}

fn is_test_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return false;
    }
    let dir_segments = &segments[..segments.len() - 1];
    if dir_segments.iter().any(|s| *s == "tests") {
        return true;
    }
    let file_name = segments[segments.len() - 1];
    if file_name.starts_with("test_") && file_name.contains('.') {
        return true;
    }
    if file_name.contains(".spec.") || file_name.contains(".test.") {
        return true;
    }
    if let Some((stem, ext)) = file_name.rsplit_once('.') {
        if !ext.is_empty() && stem.ends_with("_test") {
            return true;
        }
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_conflict_marker(line: &str) -> bool {
    const OPEN: &str = concat!("<", "<", "<", "<", "<", "<", "<");
    const MID: &str = concat!("=", "=", "=", "=", "=", "=", "=");
    const CLOSE: &str = concat!(">", ">", ">", ">", ">", ">", ">");

    let trimmed_end = line.trim_end();
    if trimmed_end == MID {
        return true;
    }
    if let Some(rest) = trimmed_end.strip_prefix(OPEN) {
        return rest.is_empty() || rest.starts_with(' ');
    }
    if let Some(rest) = trimmed_end.strip_prefix(CLOSE) {
        return rest.is_empty() || rest.starts_with(' ');
    }
    false
}

fn is_comment_only_line(trimmed: &str, ext: Option<&str>) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("///") || trimmed.starts_with("//!") {
        return false;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("--") || trimmed.starts_with("/*") {
        return true;
    }
    if trimmed == "*" || trimmed.starts_with("* ") || trimmed.starts_with("*/") {
        return true;
    }
    let hash_allowed = match ext {
        Some(e) => !NO_HASH_COMMENT_EXTENSIONS.contains(&e),
        None => true,
    };
    if hash_allowed
        && trimmed.starts_with('#')
        && !trimmed.starts_with("#!")
        && !trimmed.starts_with("#[")
    {
        return true;
    }
    false
}

fn contains_macro_call(line: &str, name: &str) -> bool {
    let bytes = line.as_bytes();
    let name_bytes = name.as_bytes();
    let mut start = 0;
    while let Some(rel) = line[start..].find(name) {
        let pos = start + rel;
        let after_name = pos + name_bytes.len();
        let before_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
        if before_ok && after_name < bytes.len() && bytes[after_name] == b'!' {
            let rest = &line[after_name + 1..];
            if rest.trim_start().starts_with('(') {
                return true;
            }
        }
        start = pos + 1;
    }
    false
}

fn contains_raise_not_implemented(line: &str) -> bool {
    let bytes = line.as_bytes();
    let raise_kw = "raise";
    let exc_name = "NotImplementedError";
    let mut start = 0;
    while let Some(rel) = line[start..].find(raise_kw) {
        let pos = start + rel;
        let before_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
        if before_ok {
            let after_raise = &line[pos + raise_kw.len()..];
            if after_raise.starts_with([' ', '\t']) {
                let candidate = after_raise.trim_start();
                if let Some(tail) = candidate.strip_prefix(exc_name) {
                    let after_ok = tail
                        .as_bytes()
                        .first()
                        .map(|b| !is_word_byte(*b))
                        .unwrap_or(true);
                    if after_ok {
                        return true;
                    }
                }
            }
        }
        start = pos + 1;
    }
    false
}

fn contains_debugger_stmt(line: &str) -> bool {
    let bytes = line.as_bytes();
    let kw = "debugger";
    let mut start = 0;
    while let Some(rel) = line[start..].find(kw) {
        let pos = start + rel;
        let before_ok = pos == 0 || (!is_word_byte(bytes[pos - 1]) && bytes[pos - 1] != b'$');
        if before_ok {
            let rest = &line[pos + kw.len()..];
            if rest.trim_start_matches([' ', '\t']).starts_with(';') {
                return true;
            }
        }
        start = pos + 1;
    }
    false
}

fn contains_placeholder_comment_tag(line: &str) -> bool {
    let bytes = line.as_bytes();
    for tag in ["TODO", "FIXME", "TBD"] {
        let mut start = 0;
        while let Some(rel) = line[start..].find(tag) {
            let pos = start + rel;
            let before_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
            if before_ok {
                let after_tag = &line[pos + tag.len()..];
                if let Some(after_colon) = after_tag.strip_prefix(':') {
                    let candidate = after_colon.trim_start_matches([' ', '\t']);
                    let kw = "implement";
                    if candidate.len() >= kw.len()
                        && candidate.as_bytes()[..kw.len()].eq_ignore_ascii_case(kw.as_bytes())
                    {
                        let after_ok = candidate
                            .as_bytes()
                            .get(kw.len())
                            .map(|b| !b.is_ascii_alphanumeric())
                            .unwrap_or(true);
                        if after_ok {
                            return true;
                        }
                    }
                }
            }
            start = pos + 1;
        }
    }
    false
}

fn detect_incomplete_marker(code_part: &str, comment_part: &str) -> Option<&'static str> {
    if contains_placeholder_comment_tag(comment_part) {
        return Some("placeholder_comment");
    }
    if contains_macro_call(code_part, "todo") {
        return Some("todo_macro");
    }
    if contains_macro_call(code_part, "unimplemented") {
        return Some("unimplemented_macro");
    }
    if contains_raise_not_implemented(code_part) {
        return Some("not_implemented_error");
    }
    if contains_debugger_stmt(code_part) {
        return Some("debugger_statement");
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleQuoteMode {
    CharLiteral,
    StringEscaped,
    StringRaw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BacktickMode {
    None,
    Escaped,
    Raw,
}

#[derive(Debug, Clone, Copy)]
struct LexProfile {
    rust_strings: bool,
    python_strings: bool,
    triple_double_quote: bool,
    slash_line_comment: bool,
    dash_line_comment: bool,
    hash_line_comment: bool,
    block_comment: bool,
    nested_block_comment: bool,
    double_quote_multiline: bool,
    single_quote_mode: SingleQuoteMode,
    backtick_mode: BacktickMode,
}

impl LexProfile {
    const BASE: Self = Self {
        rust_strings: false,
        python_strings: false,
        triple_double_quote: false,
        slash_line_comment: false,
        dash_line_comment: false,
        hash_line_comment: false,
        block_comment: false,
        nested_block_comment: false,
        double_quote_multiline: false,
        single_quote_mode: SingleQuoteMode::StringEscaped,
        backtick_mode: BacktickMode::None,
    };

    fn for_extension(ext: Option<&str>) -> Self {
        match ext {
            Some("rs") => Self {
                rust_strings: true,
                slash_line_comment: true,
                block_comment: true,
                nested_block_comment: true,
                double_quote_multiline: true,
                single_quote_mode: SingleQuoteMode::CharLiteral,
                ..Self::BASE
            },
            Some("py" | "pyi") => Self {
                python_strings: true,
                hash_line_comment: true,
                ..Self::BASE
            },
            Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts") => Self {
                slash_line_comment: true,
                block_comment: true,
                backtick_mode: BacktickMode::Escaped,
                ..Self::BASE
            },
            Some("go") => Self {
                slash_line_comment: true,
                block_comment: true,
                single_quote_mode: SingleQuoteMode::CharLiteral,
                backtick_mode: BacktickMode::Raw,
                ..Self::BASE
            },
            Some("sql") => Self {
                dash_line_comment: true,
                block_comment: true,
                single_quote_mode: SingleQuoteMode::StringRaw,
                ..Self::BASE
            },
            Some("lua") => Self {
                dash_line_comment: true,
                ..Self::BASE
            },
            Some("css" | "scss") => Self {
                slash_line_comment: true,
                block_comment: true,
                ..Self::BASE
            },
            Some(e) if NO_HASH_COMMENT_EXTENSIONS.contains(&e) => Self {
                triple_double_quote: matches!(e, "java" | "kt" | "kts" | "swift" | "cs"),
                slash_line_comment: true,
                block_comment: true,
                nested_block_comment: matches!(e, "kt" | "kts" | "swift"),
                single_quote_mode: SingleQuoteMode::CharLiteral,
                ..Self::BASE
            },
            Some("sh" | "bash" | "zsh" | "ksh" | "fish") => Self {
                hash_line_comment: true,
                single_quote_mode: SingleQuoteMode::StringRaw,
                ..Self::BASE
            },
            _ => Self {
                hash_line_comment: true,
                ..Self::BASE
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexMode {
    Code,
    BlockComment { depth: usize },
    RustRawString { hashes: usize },
    DoubleQuote,
    SingleQuote,
    TripleQuote { quote: u8 },
    Backtick { escaped: bool },
}

/// Fast, single-pass, language-aware per-file lexical splitter that separates
/// executable code from string literals and comments across lines.
struct LineLexState {
    profile: LexProfile,
    mode: LexMode,
}

fn push_space_boundary(buf: &mut String) {
    if !buf.ends_with(' ') {
        buf.push(' ');
    }
}

fn match_python_string_open(bytes: &[u8], pos: usize) -> Option<(usize, u8, bool)> {
    let prefix_allowed = pos == 0 || !is_word_byte(bytes[pos - 1]);
    let mut i = pos;

    if prefix_allowed {
        let b0 = bytes.get(i).copied().map(|b| b.to_ascii_lowercase());
        let b1 = bytes.get(i + 1).copied().map(|b| b.to_ascii_lowercase());
        let two_char = matches!(
            (b0, b1),
            (Some(b'r'), Some(b'f'))
                | (Some(b'f'), Some(b'r'))
                | (Some(b'r'), Some(b'b'))
                | (Some(b'b'), Some(b'r'))
        );
        if two_char && matches!(bytes.get(i + 2), Some(b'"' | b'\'')) {
            i += 2;
        } else if matches!(b0, Some(b'r' | b'f' | b'b' | b'u'))
            && matches!(bytes.get(i + 1), Some(b'"' | b'\''))
        {
            i += 1;
        }
    }

    let quote = match bytes.get(i) {
        Some(&q @ (b'"' | b'\'')) => q,
        _ => return None,
    };
    if bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
        Some((i + 3, quote, true))
    } else {
        Some((i + 1, quote, false))
    }
}

impl LineLexState {
    fn for_extension(ext: Option<&str>) -> Self {
        Self {
            profile: LexProfile::for_extension(ext),
            mode: LexMode::Code,
        }
    }

    /// Split `line` into `(code_part, comment_part)`, replacing non-code spans
    /// in `code_part` with ASCII spaces so word boundaries remain intact.
    fn split_line(&mut self, line: &str) -> (String, String) {
        let bytes = line.as_bytes();
        let mut code = String::with_capacity(line.len());
        let mut comment = String::new();
        let mut i = 0usize;
        let mut line_continued = false;

        while i < bytes.len() {
            match self.mode {
                LexMode::BlockComment { mut depth } => {
                    let start = i;
                    while i < bytes.len() {
                        if self.profile.nested_block_comment
                            && bytes[i] == b'/'
                            && bytes.get(i + 1) == Some(&b'*')
                        {
                            depth += 1;
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                            continue;
                        }
                        i += 1;
                    }
                    if !comment.is_empty() && start == 0 {
                        push_space_boundary(&mut comment);
                    }
                    comment.push_str(&line[start..i]);
                    push_space_boundary(&mut code);
                    self.mode = if depth == 0 {
                        LexMode::Code
                    } else {
                        LexMode::BlockComment { depth }
                    };
                }
                LexMode::RustRawString { hashes } => {
                    let mut closed = false;
                    while i < bytes.len() {
                        if bytes[i] == b'"'
                            && (0..hashes).all(|k| bytes.get(i + 1 + k) == Some(&b'#'))
                        {
                            i += 1 + hashes;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    push_space_boundary(&mut code);
                    if closed {
                        self.mode = LexMode::Code;
                    }
                }
                LexMode::TripleQuote { quote } => {
                    let mut closed = false;
                    while i < bytes.len() {
                        if self.profile.python_strings && bytes[i] == b'\\' {
                            if i + 1 < bytes.len() {
                                i += 1;
                                let step = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                                i += step;
                            } else {
                                i += 1;
                            }
                            continue;
                        }
                        if bytes[i] == quote
                            && bytes.get(i + 1) == Some(&quote)
                            && bytes.get(i + 2) == Some(&quote)
                        {
                            i += 3;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    push_space_boundary(&mut code);
                    if closed {
                        self.mode = LexMode::Code;
                    }
                }
                LexMode::Backtick { escaped } => {
                    let mut closed = false;
                    while i < bytes.len() {
                        if escaped && bytes[i] == b'\\' {
                            if i + 1 < bytes.len() {
                                i += 1;
                                let step = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                                i += step;
                            } else {
                                i += 1;
                            }
                            continue;
                        }
                        if bytes[i] == b'`' {
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    push_space_boundary(&mut code);
                    if closed {
                        self.mode = LexMode::Code;
                    }
                }
                LexMode::DoubleQuote => {
                    let mut closed = false;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            if i + 1 < bytes.len() {
                                i += 1;
                                let step = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                                i += step;
                            } else {
                                line_continued = true;
                                i += 1;
                            }
                            continue;
                        }
                        if bytes[i] == b'"' {
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    push_space_boundary(&mut code);
                    if closed {
                        self.mode = LexMode::Code;
                    }
                }
                LexMode::SingleQuote => {
                    let allow_escape =
                        self.profile.single_quote_mode == SingleQuoteMode::StringEscaped;
                    let mut closed = false;
                    while i < bytes.len() {
                        if allow_escape && bytes[i] == b'\\' {
                            if i + 1 < bytes.len() {
                                i += 1;
                                let step = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                                i += step;
                            } else {
                                line_continued = true;
                                i += 1;
                            }
                            continue;
                        }
                        if bytes[i] == b'\'' {
                            i += 1;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    push_space_boundary(&mut code);
                    if closed {
                        self.mode = LexMode::Code;
                    }
                }
                LexMode::Code => {
                    if (self.profile.slash_line_comment
                        && bytes[i] == b'/'
                        && bytes.get(i + 1) == Some(&b'/'))
                        || (self.profile.dash_line_comment
                            && bytes[i] == b'-'
                            && bytes.get(i + 1) == Some(&b'-'))
                        || (self.profile.hash_line_comment && bytes[i] == b'#')
                    {
                        if !comment.is_empty() {
                            push_space_boundary(&mut comment);
                        }
                        comment.push_str(&line[i..]);
                        push_space_boundary(&mut code);
                        break;
                    }

                    if self.profile.block_comment
                        && bytes[i] == b'/'
                        && bytes.get(i + 1) == Some(&b'*')
                    {
                        if !comment.is_empty() {
                            push_space_boundary(&mut comment);
                        }
                        comment.push_str("/*");
                        push_space_boundary(&mut code);
                        self.mode = LexMode::BlockComment { depth: 1 };
                        i += 2;
                        continue;
                    }

                    if self.profile.rust_strings {
                        if let Some((after_open, hashes)) = match_raw_string_open(bytes, i) {
                            push_space_boundary(&mut code);
                            self.mode = LexMode::RustRawString { hashes };
                            i = after_open;
                            continue;
                        }
                        if (bytes[i] == b'b' || bytes[i] == b'c')
                            && bytes.get(i + 1) == Some(&b'"')
                            && (i == 0 || !is_word_byte(bytes[i - 1]))
                        {
                            push_space_boundary(&mut code);
                            self.mode = LexMode::DoubleQuote;
                            i += 2;
                            continue;
                        }
                    }

                    if self.profile.python_strings {
                        if let Some((after_open, quote, is_triple)) =
                            match_python_string_open(bytes, i)
                        {
                            push_space_boundary(&mut code);
                            self.mode = if is_triple {
                                LexMode::TripleQuote { quote }
                            } else if quote == b'"' {
                                LexMode::DoubleQuote
                            } else {
                                LexMode::SingleQuote
                            };
                            i = after_open;
                            continue;
                        }
                    }

                    if self.profile.triple_double_quote
                        && bytes[i] == b'"'
                        && bytes.get(i + 1) == Some(&b'"')
                        && bytes.get(i + 2) == Some(&b'"')
                    {
                        push_space_boundary(&mut code);
                        self.mode = LexMode::TripleQuote { quote: b'"' };
                        i += 3;
                        continue;
                    }

                    if bytes[i] == b'"' {
                        push_space_boundary(&mut code);
                        self.mode = LexMode::DoubleQuote;
                        i += 1;
                        continue;
                    }

                    if bytes[i] == b'\'' {
                        match self.profile.single_quote_mode {
                            SingleQuoteMode::CharLiteral => {
                                if let Some(after_char) = skip_char_literal(line, i) {
                                    push_space_boundary(&mut code);
                                    i = after_char;
                                    continue;
                                }
                            }
                            SingleQuoteMode::StringEscaped | SingleQuoteMode::StringRaw => {
                                push_space_boundary(&mut code);
                                self.mode = LexMode::SingleQuote;
                                i += 1;
                                continue;
                            }
                        }
                    }

                    if bytes[i] == b'`' {
                        match self.profile.backtick_mode {
                            BacktickMode::Escaped => {
                                push_space_boundary(&mut code);
                                self.mode = LexMode::Backtick { escaped: true };
                                i += 1;
                                continue;
                            }
                            BacktickMode::Raw => {
                                push_space_boundary(&mut code);
                                self.mode = LexMode::Backtick { escaped: false };
                                i += 1;
                                continue;
                            }
                            BacktickMode::None => {}
                        }
                    }

                    if bytes[i] < 0x80 {
                        code.push(bytes[i] as char);
                        i += 1;
                    } else if let Some(ch) = line[i..].chars().next() {
                        code.push(ch);
                        i += ch.len_utf8();
                    } else {
                        i += 1;
                    }
                }
            }
        }

        if self.mode == LexMode::DoubleQuote
            && !self.profile.double_quote_multiline
            && !line_continued
        {
            self.mode = LexMode::Code;
        }
        if self.mode == LexMode::SingleQuote && !line_continued {
            self.mode = LexMode::Code;
        }

        (code, comment)
    }
}

fn read_text_file_bounded(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SCAN_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(MAX_SCAN_BYTES) as usize);
    file.take(MAX_SCAN_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_SCAN_BYTES || buf.contains(&0) {
        return None;
    }
    String::from_utf8(buf).ok()
}

enum RustCfgTestState {
    None,
    PendingItem,
    InBlock { start_depth: usize },
}

#[derive(Default)]
struct RustCfgTestTracker {
    in_normal_string: bool,
    in_raw_string: Option<usize>,
    block_comment_depth: usize,
    brace_depth: usize,
    attr_bracket_depth: usize,
    attr_buf: String,
    cfg_state: RustCfgTestState,
}

impl Default for RustCfgTestState {
    fn default() -> Self {
        Self::None
    }
}

fn match_raw_string_open(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    // Reject identifier suffixes like `foo_r#"..."#`.
    if pos > 0 && is_word_byte(bytes[pos - 1]) {
        return None;
    }
    let mut i = pos;
    if bytes.get(i) == Some(&b'b') && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') && bytes.get(i + 1) == Some(&b'b') {
        i += 2;
    } else if bytes.get(i) == Some(&b'c') && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') {
        i += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) == Some(&b'"') {
        Some((i + 1, hashes))
    } else {
        None
    }
}

/// Skip a Rust char literal starting at `pos` (`bytes[pos] == b'\'`), returning the
/// index immediately after the closing quote. Returns `None` for lifetimes like `'a`.
fn skip_char_literal(line: &str, pos: usize) -> Option<usize> {
    let rest = &line[pos + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\'' {
        return None;
    }
    if first == '\\' {
        let (_, _escaped) = chars.next()?;
        let mut depth = 0usize;
        for (idx, ch) in chars {
            depth += 1;
            if ch == '\'' {
                return Some(pos + 1 + idx + 1);
            }
            if depth > 12 {
                return None;
            }
        }
        None
    } else {
        let (idx, second) = chars.next()?;
        if second == '\'' {
            Some(pos + 1 + idx + 1)
        } else {
            None
        }
    }
}

fn is_cfg_test_attr(raw_attr: &str) -> bool {
    let compact: String = raw_attr.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "cfg(test)"
}

impl RustCfgTestTracker {
    /// Advance lexical and `#[cfg(test)]` scope state over `line`.
    /// Returns `true` if `line` belongs to a `#[cfg(test)]` attribute, item, or block.
    fn process_line(&mut self, line: &str) -> bool {
        let bytes = line.as_bytes();
        let mut line_in_cfg = !matches!(self.cfg_state, RustCfgTestState::None);
        let mut i = 0usize;

        while i < bytes.len() {
            if self.block_comment_depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    self.block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    self.block_comment_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }

            if let Some(hashes) = self.in_raw_string {
                if bytes[i] == b'"' {
                    let matches_end = (0..hashes).all(|k| bytes.get(i + 1 + k) == Some(&b'#'));
                    if matches_end {
                        self.in_raw_string = None;
                        i += 1 + hashes;
                        continue;
                    }
                }
                i += 1;
                continue;
            }

            if self.in_normal_string {
                if bytes[i] == b'\\' {
                    if i + 1 < bytes.len() {
                        i += 1;
                        let step = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                        i += step;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    self.in_normal_string = false;
                }
                i += 1;
                continue;
            }

            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                break;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                self.block_comment_depth = 1;
                i += 2;
                continue;
            }
            if let Some((after_open, hashes)) = match_raw_string_open(bytes, i) {
                self.in_raw_string = Some(hashes);
                i = after_open;
                continue;
            }
            if bytes[i] == b'b'
                && bytes.get(i + 1) == Some(&b'"')
                && (i == 0 || !is_word_byte(bytes[i - 1]))
            {
                self.in_normal_string = true;
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                self.in_normal_string = true;
                i += 1;
                continue;
            }
            if bytes[i] == b'\'' {
                if let Some(after_char) = skip_char_literal(line, i) {
                    i = after_char;
                    continue;
                }
                i += 1;
                continue;
            }

            if self.attr_bracket_depth > 0 {
                match bytes[i] {
                    b'[' => {
                        self.attr_bracket_depth += 1;
                        self.attr_buf.push('[');
                    }
                    b']' => {
                        self.attr_bracket_depth -= 1;
                        if self.attr_bracket_depth == 0 {
                            if is_cfg_test_attr(&self.attr_buf) {
                                self.cfg_state = RustCfgTestState::PendingItem;
                                line_in_cfg = true;
                            }
                            self.attr_buf.clear();
                        } else {
                            self.attr_buf.push(']');
                        }
                    }
                    _ => {
                        if let Some(ch) = line[i..].chars().next() {
                            self.attr_buf.push(ch);
                            i += ch.len_utf8();
                            continue;
                        }
                    }
                }
                i += 1;
                continue;
            }

            if bytes[i] == b'#' {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'[') {
                    self.attr_bracket_depth = 1;
                    self.attr_buf.clear();
                    i = j + 1;
                    continue;
                }
                i += 1;
                continue;
            }

            match bytes[i] {
                b'{' => {
                    if matches!(self.cfg_state, RustCfgTestState::PendingItem) {
                        self.cfg_state = RustCfgTestState::InBlock {
                            start_depth: self.brace_depth,
                        };
                        line_in_cfg = true;
                    }
                    self.brace_depth += 1;
                }
                b'}' => {
                    if self.brace_depth > 0 {
                        self.brace_depth -= 1;
                    }
                    if matches!(
                        self.cfg_state,
                        RustCfgTestState::InBlock { start_depth } if self.brace_depth == start_depth
                    ) {
                        self.cfg_state = RustCfgTestState::None;
                    }
                }
                b';' => {
                    if matches!(self.cfg_state, RustCfgTestState::PendingItem) {
                        line_in_cfg = true;
                        self.cfg_state = RustCfgTestState::None;
                    }
                }
                _ => {}
            }

            let step = if bytes[i] < 0x80 {
                1
            } else {
                line[i..].chars().next().map(char::len_utf8).unwrap_or(1)
            };
            i += step;
        }

        line_in_cfg
    }
}

/// Scan modified code files for merge conflict markers, incomplete-work stubs,
/// and optional excessive comment-only line density.
pub fn scan_files_for_issues(paths: &[String], options: QualityOptions) -> Vec<QualityFinding> {
    let mut findings = Vec::new();

    for path in paths {
        if path.is_empty() {
            continue;
        }
        let ext = file_extension_lower(path);
        if is_skipped_extension(ext.as_deref()) {
            continue;
        }
        let Some(content) = read_text_file_bounded(Path::new(path)) else {
            continue;
        };

        let is_rust = ext.as_deref() == Some("rs");
        let check_incomplete = !is_test_path(path);
        let mut cfg_tracker = RustCfgTestTracker::default();
        let mut lex_state = LineLexState::for_extension(ext.as_deref());
        let mut non_empty_lines = 0usize;
        let mut comment_only_lines = 0usize;

        for (idx, line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = line.trim();

            if !trimmed.is_empty() {
                non_empty_lines += 1;
                if is_comment_only_line(trimmed, ext.as_deref()) {
                    comment_only_lines += 1;
                }
            }

            if is_conflict_marker(line) {
                findings.push(QualityFinding {
                    path: path.clone(),
                    line: line_no,
                    kind: "merge_conflict".to_string(),
                    snippet: truncate_chars(trimmed, MAX_SNIPPET_CHARS),
                });
                continue;
            }

            let in_rust_cfg_test = if is_rust {
                cfg_tracker.process_line(line)
            } else {
                false
            };

            if check_incomplete {
                let (code_part, comment_part) = lex_state.split_line(line);
                if !in_rust_cfg_test {
                    if let Some(kind) = detect_incomplete_marker(&code_part, &comment_part) {
                        findings.push(QualityFinding {
                            path: path.clone(),
                            line: line_no,
                            kind: kind.to_string(),
                            snippet: truncate_chars(trimmed, MAX_SNIPPET_CHARS),
                        });
                    }
                }
            }
        }

        if options.check_comment_slop
            && non_empty_lines >= MIN_SLOP_NON_EMPTY_LINES
            && comment_only_lines * 100 > non_empty_lines * SLOP_COMMENT_PERCENT_THRESHOLD
        {
            findings.push(QualityFinding {
                path: path.clone(),
                line: 1,
                kind: "comment_slop".to_string(),
                snippet: truncate_chars(
                    &format!("{comment_only_lines}/{non_empty_lines} comment-only lines"),
                    MAX_SNIPPET_CHARS,
                ),
            });
        }
    }

    findings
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
            "agentwf_quality_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_file(path: &Path, content: &str) -> String {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, content).expect("write file");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn detects_conflict_markers_even_in_test_files() {
        let dir = make_temp_dir("conflict");
        let open = "<".repeat(7);
        let mid = "=".repeat(7);
        let close = ">".repeat(7);
        let content = format!(
            "fn f() {{\n{open} HEAD\nlet x = 1;\n{mid}\nlet x = 2;\n{close} branch\n}}\n"
        );
        let p = write_file(&dir.join("tests/sample_test.rs"), &content);
        let findings = scan_files_for_issues(&[p], QualityOptions::default());
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().all(|f| f.kind == "merge_conflict"));
        assert_eq!(findings[0].line, 2);
        assert_eq!(findings[1].line, 4);
        assert_eq!(findings[2].line, 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_incomplete_work_markers_and_skips_false_positives() {
        let dir = make_temp_dir("markers");
        let rs_src = format!(
            "fn a() {{ {}! (); }}\n\
fn b() {{ {}!(); }}\n\
fn c() {{ my_{}!(); }}\n\
// comment referencing {}!()\n\
// {}: Implement handler\n\
// {}: revisit later\n\
// {}: implementation note\n",
            "todo", "unimplemented", "todo", "todo", "TODO", "TODO", "TBD"
        );
        let rs_path = write_file(&dir.join("src/app.rs"), &rs_src);

        let py_src = "def f():\n    raise NotImplementedError('later')\n    # FIXME: implement me\n";
        let py_path = write_file(&dir.join("src/app.py"), py_src);

        let js_src = "function run() {\n  mydebugger;\n  debugger;\n  // TBD: implement\n}\n";
        let js_path = write_file(&dir.join("src/app.js"), js_src);

        let findings = scan_files_for_issues(&[rs_path, py_path, js_path], QualityOptions::default());
        let kinds: Vec<&str> = findings.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "todo_macro",
                "unimplemented_macro",
                "placeholder_comment",
                "not_implemented_error",
                "placeholder_comment",
                "debugger_statement",
                "placeholder_comment",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_rust_cfg_test_tail_for_stubs_but_keeps_conflict_check() {
        let dir = make_temp_dir("cfgtest");
        let open = "<".repeat(7);
        let src = format!(
            "pub fn prod() {{}}\n\
#[cfg(test)]\n\
mod tests {{\n\
    fn helper() {{ {}!(); }}\n\
{open} HEAD\n\
}}\n",
            "todo"
        );
        let p = write_file(&dir.join("src/lib.rs"), &src);
        let findings = scan_files_for_issues(&[p], QualityOptions::default());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, "merge_conflict");
        assert_eq!(findings[0].line, 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_rust_cfg_test_item_scope_and_ignores_raw_string_fake_attr() {
        let dir = make_temp_dir("cfgtest-scope");
        let src_use = format!(
            "#[cfg(test)]\nuse std::env;\npub fn prod() {{ {}!(); }}\n",
            "todo"
        );
        let p_use = write_file(&dir.join("src/a.rs"), &src_use);
        let f_use = scan_files_for_issues(&[p_use], QualityOptions::default());
        assert_eq!(f_use.len(), 1);
        assert_eq!(f_use[0].line, 3);
        assert_eq!(f_use[0].kind, "todo_macro");

        let src_mod = format!(
            "#[cfg(test)]\nmod tests {{\n    fn t() {{ {}!(); }}\n}}\npub fn prod() {{ {}!(); }}\n",
            "todo", "todo"
        );
        let p_mod = write_file(&dir.join("src/b.rs"), &src_mod);
        let f_mod = scan_files_for_issues(&[p_mod], QualityOptions::default());
        assert_eq!(f_mod.len(), 1);
        assert_eq!(f_mod[0].line, 5);
        assert_eq!(f_mod[0].kind, "todo_macro");

        let src_raw = format!(
            "pub fn sample() -> &'static str {{\n    r#\"\n#[cfg(test)]\n\"#\n}}\npub fn prod() {{ {}!(); }}\n",
            "todo"
        );
        let p_raw = write_file(&dir.join("src/c.rs"), &src_raw);
        let f_raw = scan_files_for_issues(&[p_raw], QualityOptions::default());
        assert_eq!(f_raw.len(), 1);
        assert_eq!(f_raw[0].line, 6);
        assert_eq!(f_raw[0].kind, "todo_macro");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_test_paths_docs_binaries_missing_and_oversized() {
        let dir = make_temp_dir("skips");
        let stub = format!("{}!();\n", "todo");
        let p1 = write_file(&dir.join("tests/integration.rs"), &stub);
        let p2 = write_file(&dir.join("src/foo_test.go"), &stub);
        let p3 = write_file(&dir.join("src/test_mod.py"), "raise NotImplementedError\n");
        let p4 = write_file(&dir.join("src/ui.spec.ts"), "debugger;\n");
        let p5 = write_file(&dir.join("src/ui.test.tsx"), "debugger;\n");
        let p6 = write_file(&dir.join("README.md"), &stub);
        let p7 = write_file(&dir.join("config.json"), &stub);
        let p8 = dir.join("binary.rs").to_string_lossy().into_owned();
        fs::write(&p8, b"fn a() {}\0todo!();\n").expect("write bin");
        let p9 = dir.join("big.rs").to_string_lossy().into_owned();
        let mut big = File::create(&p9).expect("create big");
        big.write_all(&vec![b'x'; (MAX_SCAN_BYTES as usize) + 1])
            .expect("write big");
        let p10 = dir.join("missing.rs").to_string_lossy().into_owned();

        let findings = scan_files_for_issues(
            &[p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
            QualityOptions::default(),
        );
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comment_slop_respects_flag_and_excludes_doc_comments_and_shebang() {
        let dir = make_temp_dir("slop");
        let mut noisy = String::new();
        for i in 0..20 {
            noisy.push_str(&format!("// noise comment {i}\n"));
        }
        for i in 0..20 {
            noisy.push_str(&format!("let v{i} = {i};\n"));
        }
        let noisy_path = write_file(&dir.join("src/noisy.rs"), &noisy);

        assert!(scan_files_for_issues(&[noisy_path.clone()], QualityOptions::default()).is_empty());
        let flagged = scan_files_for_issues(
            &[noisy_path],
            QualityOptions {
                check_comment_slop: true,
            },
        );
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].kind, "comment_slop");

        let mut documented = String::from("#!/usr/bin/env python3\n");
        for i in 0..20 {
            documented.push_str(&format!("/// doc line {i}\n"));
        }
        for i in 0..20 {
            documented.push_str(&format!("x{i} = {i}\n"));
        }
        let doc_path = write_file(&dir.join("src/documented.py"), &documented);
        let doc_findings = scan_files_for_issues(
            &[doc_path],
            QualityOptions {
                check_comment_slop: true,
            },
        );
        assert!(doc_findings.is_empty(), "unexpected: {doc_findings:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snippet_truncates_korean_utf8_safely() {
        let dir = make_temp_dir("utf8");
        let long_ko = "한".repeat(120);
        let src = format!("// {}: implement {long_ko}\n", "TODO");
        let p = write_file(&dir.join("src/ko.rs"), &src);
        let findings = scan_files_for_issues(&[p], QualityOptions::default());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].snippet.chars().count(), MAX_SNIPPET_CHARS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_rust_markers_inside_strings_raw_strings_byte_strings_and_inline_comments() {
        let dir = make_temp_dir("rust-lex");
        let src = concat!(
            "pub const HINT: &str = \"Replace ", "todo", "!() before shipping.\";\n",
            "pub const RAW: &str = r#\"", "unimplemented", "!()\"#;\n",
            "pub const RAW_BYTE: &[u8] = br#\"", "todo", "!()\"#;\n",
            "pub const BYTE_STR: &[u8] = b\"", "todo", "!()\";\n",
            "pub const ESCAPED: &str = \"quote \\\" ", "todo", "!() \\\"\";\n",
            "pub const MULTILINE_RAW: &str = r##\"\n",
            "    ", "todo", "!();\n",
            "    ", "TODO", ": implement inside raw string\n",
            "\"##;\n",
            "pub const CHAR_QUOTE: char = '\"';\n",
            "pub const CHAR_ESC: char = '\\'';\n",
            "pub fn ok<'a, 'b>(x: &'a str, _y: &'b str) -> &'a str {\n",
            "    let n = 1; // ", "todo", "!() in inline comment\n",
            "    /* nested /* block */ ", "unimplemented", "!() */\n",
            "    let _ = x;\n",
            "    \"ok\"\n",
            "}\n",
        );
        let p = write_file(&dir.join("src/clean.rs"), src);
        let findings = scan_files_for_issues(&[p], QualityOptions::default());
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");

        let same_line_src = concat!(
            "pub fn mixed<'a>(s: &'a str) {\n",
            "    let _c = '\\'';\n",
            "    let _s = \"ok\"; ", "todo", "!();\n",
            "    let _ = s;\n",
            "}\n",
        );
        let p_mixed = write_file(&dir.join("src/mixed.rs"), same_line_src);
        let mixed_findings = scan_files_for_issues(&[p_mixed], QualityOptions::default());
        assert_eq!(mixed_findings.len(), 1);
        assert_eq!(mixed_findings[0].kind, "todo_macro");
        assert_eq!(mixed_findings[0].line, 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn python_strings_and_multiline_triple_quotes_avoid_false_positives() {
        let dir = make_temp_dir("py-lex");
        let clean_src = concat!(
            "MSG = \"raise NotImplementedError\"\n",
            "SINGLE = 'raise NotImplementedError'\n",
            "DOC = \"\"\"\n",
            "Example:\n",
            "    raise NotImplementedError('demo')\n",
            "    ", "TODO", ": implement inside docstring\n",
            "\"\"\"\n",
            "RAW_DOC = r'''\n",
            "raise NotImplementedError\n",
            "'''\n",
            "FMT_DOC = f\"\"\"raise NotImplementedError\"\"\"\n",
            "x = 1  # raise NotImplementedError in comment\n",
        );
        let p_clean = write_file(&dir.join("src/clean.py"), clean_src);
        let clean_findings = scan_files_for_issues(&[p_clean], QualityOptions::default());
        assert!(
            clean_findings.is_empty(),
            "unexpected findings: {clean_findings:?}"
        );

        let real_src = concat!(
            "def f():\n",
            "    msg = \"ok\"\n",
            "    raise NotImplementedError(msg)\n",
        );
        let p_real = write_file(&dir.join("src/real.py"), real_src);
        let real_findings = scan_files_for_issues(&[p_real], QualityOptions::default());
        assert_eq!(real_findings.len(), 1);
        assert_eq!(real_findings[0].kind, "not_implemented_error");
        assert_eq!(real_findings[0].line, 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn js_ts_strings_and_template_literals_avoid_false_positives() {
        let dir = make_temp_dir("js-lex");
        let clean_src = concat!(
            "const a = \"debugger;\";\n",
            "const b = 'debugger;';\n",
            "const c = `debugger;`;\n",
            "const d = `\n",
            "  debugger;\n",
            "  ", "TODO", ": implement inside template\n",
            "`;\n",
            "const e = 1; // debugger;\n",
            "/* debugger; */\n",
        );
        let p_clean = write_file(&dir.join("src/clean.ts"), clean_src);
        let clean_findings = scan_files_for_issues(&[p_clean], QualityOptions::default());
        assert!(
            clean_findings.is_empty(),
            "unexpected findings: {clean_findings:?}"
        );

        let real_src = concat!(
            "function run() {\n",
            "  const s = `ok`; debugger;\n",
            "}\n",
        );
        let p_real = write_file(&dir.join("src/real.ts"), real_src);
        let real_findings = scan_files_for_issues(&[p_real], QualityOptions::default());
        assert_eq!(real_findings.len(), 1);
        assert_eq!(real_findings[0].kind, "debugger_statement");
        assert_eq!(real_findings[0].line, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn placeholder_tags_trigger_only_in_comments_not_strings() {
        let dir = make_temp_dir("placeholder-lex");
        let rs_src = concat!(
            "pub const S1: &str = \"", "TODO", ": implement\";\n",
            "pub const S2: &str = \"", "FIXME", ": implement\";\n",
            "/// ", "TODO", ": implement doc\n",
            "let x = 1; // ", "TODO", ": implement inline\n",
            "/* ", "TBD", ": implement block */\n",
        );
        let p_rs = write_file(&dir.join("src/tags.rs"), rs_src);

        let py_src = concat!(
            "S = \"", "TODO", ": implement\"\n",
            "x = 1 # ", "FIXME", ": implement\n",
        );
        let p_py = write_file(&dir.join("src/tags.py"), py_src);

        let sh_src = concat!(
            "echo \"", "TODO", ": implement\"\n",
            "echo '", "FIXME", ": implement'\n",
            "# ", "TODO", ": implement shell\n",
        );
        let p_sh = write_file(&dir.join("src/tags.sh"), sh_src);

        let sql_src = concat!(
            "SELECT '", "TODO", ": implement';\n",
            "-- ", "TODO", ": implement sql\n",
        );
        let p_sql = write_file(&dir.join("src/tags.sql"), sql_src);

        let findings = scan_files_for_issues(&[p_rs, p_py, p_sh, p_sql], QualityOptions::default());
        let summary: Vec<(&str, usize, &str)> = findings
            .iter()
            .map(|f| {
                let name = Path::new(&f.path)
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                (name, f.line, f.kind.as_str())
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("tags.rs", 3, "placeholder_comment"),
                ("tags.rs", 4, "placeholder_comment"),
                ("tags.rs", 5, "placeholder_comment"),
                ("tags.py", 2, "placeholder_comment"),
                ("tags.sh", 3, "placeholder_comment"),
                ("tags.sql", 2, "placeholder_comment"),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
