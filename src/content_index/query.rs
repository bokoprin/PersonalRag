//! Pre-compiled filename and content query matchers for `ContentIndex`.
//!
//! Pre-compiles query expressions once per search request (extensions, wildcards,
//! regexes, normalized literals, and Unicode gram anchors) instead of reparsing
//! and re-normalizing per candidate file.

use crate::gui::{GuiContentMode, GuiFileScope, GuiMatch, GuiSearchRequest, format_gui_match};
use crate::{RegexPattern, WildcardPattern, normalize_str, normalize_utf8, simd};
use std::collections::HashSet;
use std::path::Path;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Pre-compiled filename/path filter term.
enum CompiledTerm {
    FileOnly,
    FolderOnly,
    Extensions(Vec<String>),
    ExactName(Vec<u8>),
    WholeWord {
        needle: Vec<u8>,
        full_path: bool,
    },
    Wildcard {
        pattern: WildcardPattern,
        full_path: bool,
    },
    Substring {
        needle: Vec<u8>,
        ascii_only: bool,
        cjk_exact_safe: bool,
        pure_cjk_exact: bool,
        full_path: bool,
    },
}

pub(crate) struct NegatableTerm {
    negate: bool,
    term: CompiledTerm,
}

/// Pre-compiled filename query supporting OR (`|`), AND, quotes (`"`), negation (`!`),
/// `ext:`, `*.`, `exact:`, `file:`, `folder:`, wildcards, whole-word, and regex.
pub(crate) enum CompiledNameQuery {
    MatchAll,
    Regex {
        pattern: RegexPattern,
        full_path: bool,
    },
    /// Disjunction (`|`) of conjunctions (whitespace/quoted terms).
    OrGroups {
        groups: Vec<Vec<NegatableTerm>>,
        case_sensitive: bool,
    },
}

/// Returns `true` if `bytes` contains any non-ASCII character that could decompose,
/// combine under NFC, or case-fold (e.g. accented Latin, `ß`, Greek/Cyrillic, combining marks).
/// Pure ASCII + CJK Unified Ideographs / Hiragana / Katakana / CJK punctuation returns `false`,
/// enabling zero-allocation whole-buffer SIMD verification for both ASCII and CJK queries.
pub(crate) fn has_foldable_non_ascii(bytes: &[u8]) -> bool {
    let Some(first_non_ascii) = simd::find_non_ascii(bytes) else {
        return false;
    };
    let Ok(tail) = std::str::from_utf8(&bytes[first_non_ascii..]) else {
        return true;
    };
    for c in tail.chars() {
        let cp = c as u32;
        if cp < 0x80 {
            continue;
        }
        if !matches!(
            cp,
            0x3000..=0x303F // CJK punctuation
                | 0x3041..=0x3096 // Hiragana (excluding combining voiced marks 0x3099..0x309A)
                | 0x30A1..=0x30FC // Katakana including ・ and ー
                | 0x3400..=0x4DBF // CJK Extension A
                | 0x4E00..=0x9FFF // CJK Unified Ideographs
                | 0xFF01..=0xFF20 // Fullwidth ASCII & punctuation (below fullwidth letters)
                | 0xFF3B..=0xFF60 // Fullwidth symbols/punctuation (above fullwidth letters)
        ) {
            // NOTE: U+FF21..=U+FF3A (fullwidth uppercase) case-fold to
            // U+FF41..=U+FF5A, so they are deliberately NOT in the safe
            // ranges above and correctly report `true` here.
            return true;
        }
    }
    false
}

/// Returns `true` if every character in `s` is immune to Unicode NFC decomposition
/// and case folding (e.g., CJK Unified Ideographs, Hiragana, Katakana, ASCII digits/punct).
#[inline]
fn is_exact_utf8_safe(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| {
            matches!(
                c as u32,
                0x20..=0x40
                    | 0x5B..=0x60
                    | 0x7B..=0x7E
                    | 0x3000..=0x303F // CJK punctuation
                    | 0x3041..=0x3096 // Hiragana (excluding combining voiced marks)
                    | 0x30A1..=0x30FA // Katakana
                    | 0x4E00..=0x9FFF // CJK Unified Ideographs
                    | 0x3400..=0x4DBF // CJK Extension A
            )
        })
}

/// Returns `true` if every character in `s` is a CJK Unified Ideograph or CJK punctuation,
/// which has zero NFC decomposition, zero canonical composition, and zero case folding.
/// Safe to match directly on raw valid UTF-8 bytes regardless of surrounding characters.
#[inline]
fn is_pure_cjk_exact(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| {
            matches!(
                c as u32,
                0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
            )
        })
}

impl CompiledNameQuery {
    pub(crate) fn compile_catalog(
        request: &GuiSearchRequest,
        filename_regex: bool,
        whole_word: bool,
    ) -> Result<Self> {
        let expr = request.file_query.trim();
        if expr.is_empty() {
            return Ok(Self::MatchAll);
        }
        if filename_regex {
            return Ok(Self::Regex {
                pattern: RegexPattern::compile(expr, request.case_sensitive)?,
                full_path: request.file_scope == GuiFileScope::FullPath,
            });
        }
        let mut groups = Vec::new();
        for group_tokens in tokenize_catalog_expr(expr) {
            groups.push(
                group_tokens
                    .into_iter()
                    .map(|token| compile_catalog_term(&token, request, whole_word))
                    .collect(),
            );
        }
        Ok(Self::OrGroups {
            groups,
            case_sensitive: request.case_sensitive,
        })
    }

    pub(crate) fn compile_content_filter(
        request: &GuiSearchRequest,
        filename_regex: bool,
    ) -> Result<Self> {
        let expr = request.file_query.trim();
        if expr.is_empty() {
            return Ok(Self::MatchAll);
        }
        if filename_regex {
            return Ok(Self::Regex {
                pattern: RegexPattern::compile(expr, request.case_sensitive)?,
                full_path: request.file_scope == GuiFileScope::FullPath,
            });
        }
        let mut terms = Vec::new();
        for (i, part) in request.file_query.split('"').enumerate() {
            if i % 2 == 1 {
                terms.push(NegatableTerm {
                    negate: false,
                    term: compile_basic_term(part, request),
                });
            } else {
                for token in part.split_whitespace() {
                    terms.push(NegatableTerm {
                        negate: false,
                        term: compile_basic_term(token, request),
                    });
                }
            }
        }
        Ok(Self::OrGroups {
            groups: vec![terms],
            case_sensitive: request.case_sensitive,
        })
    }

    /// If the query is a single conjunction containing an `ext:`/`*.` filter, returns those extensions.
    pub(crate) fn is_pure_extensions(&self) -> bool {
        if let Self::OrGroups { groups, .. } = self
            && groups.len() == 1
            && groups[0].len() == 1
            && !groups[0][0].negate
            && matches!(groups[0][0].term, CompiledTerm::Extensions(_))
        {
            return true;
        }
        false
    }

    pub(crate) fn required_extensions(&self) -> Option<&[String]> {
        if let Self::OrGroups { groups, .. } = self
            && groups.len() == 1
        {
            for nt in &groups[0] {
                if !nt.negate
                    && let CompiledTerm::Extensions(exts) = &nt.term
                {
                    return Some(exts.as_slice());
                }
            }
        }
        None
    }

    /// Extracts an optional safe substring anchor for pre-filtering via the name gram index.
    pub(crate) fn anchor_grams(&self, _request: &GuiSearchRequest) -> Vec<u64> {
        match self {
            Self::MatchAll => Vec::new(),
            Self::Regex { pattern, .. } => {
                let mut grams = Vec::new();
                for lit in pattern.mandatory_literals() {
                    if let Ok(s) = std::str::from_utf8(lit) {
                        for g in extract_query_grams(s) {
                            if !grams.contains(&g) {
                                grams.push(g);
                            }
                        }
                    }
                }
                grams
            }
            Self::OrGroups { groups, .. } => {
                // Only a single AND group may supply an anchor: with OR
                // groups, a literal from one group is not necessary for
                // matches in the other groups.
                if groups.len() != 1 {
                    return Vec::new();
                }
                // Pick the longest positive literal anchor from the compiled
                // terms. Negated terms and ext:/file:/folder: terms never
                // restrict the result set positively, so they are skipped;
                // wildcards contribute their longest mandatory literal run.
                // This is only a prefilter: `matches_path` still verifies
                // every candidate, so any positive literal is safe here.
                let mut best: Option<&[u8]> = None;
                for group in groups {
                    for nt in group {
                        if nt.negate {
                            continue;
                        }
                        let literal: Option<&[u8]> = match &nt.term {
                            CompiledTerm::Substring { needle, .. }
                            | CompiledTerm::WholeWord { needle, .. }
                            | CompiledTerm::ExactName(needle) => Some(needle),
                            CompiledTerm::Wildcard { pattern, .. } => pattern.mandatory_literal(),
                            CompiledTerm::FileOnly
                            | CompiledTerm::FolderOnly
                            | CompiledTerm::Extensions(_) => None,
                        };
                        if let Some(lit) = literal
                            && (best.is_none() || lit.len() > best.unwrap().len())
                        {
                            best = Some(lit);
                        }
                    }
                }
                match best.and_then(|b| std::str::from_utf8(b).ok()) {
                    Some(anchor) => extract_query_grams(anchor),
                    None => Vec::new(),
                }
            }
        }
    }

    #[inline]
    pub(crate) fn matches_path(&self, path: &Path, path_str: &str, directory: bool) -> bool {
        match self {
            Self::MatchAll => true,
            Self::Regex { pattern, full_path } => {
                let target = if *full_path {
                    path_str
                } else {
                    file_name_str(path_str)
                };
                pattern.is_match(target.as_bytes())
            }
            Self::OrGroups {
                groups,
                case_sensitive,
            } => groups.iter().any(|terms| {
                terms.iter().all(|nt| {
                    let matched = eval_term(&nt.term, path, path_str, directory, *case_sensitive);
                    matched != nt.negate
                })
            }),
        }
    }
}

#[inline]
fn file_name_str(path_str: &str) -> &str {
    match path_str.rfind(['/', '\\']) {
        Some(pos) if pos + 1 < path_str.len() => &path_str[pos + 1..],
        _ => path_str,
    }
}

/// Splits a catalog expression into OR groups of term strings, honouring
/// double quotes: `|` and whitespace inside quotes stay part of a single
/// term instead of splitting the expression.
fn tokenize_catalog_expr(expr: &str) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut current_group: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let flush = |current: &mut String, group: &mut Vec<String>| {
        if !current.is_empty() {
            group.push(std::mem::take(current));
        }
    };
    for ch in expr.chars() {
        match ch {
            '"' => {
                flush(&mut current, &mut current_group);
                in_quote = !in_quote;
            }
            '|' if !in_quote => {
                flush(&mut current, &mut current_group);
                groups.push(std::mem::take(&mut current_group));
            }
            _ if !in_quote && ch.is_whitespace() => flush(&mut current, &mut current_group),
            _ => current.push(ch),
        }
    }
    flush(&mut current, &mut current_group);
    groups.push(current_group);
    groups
}

fn compile_catalog_term(raw: &str, request: &GuiSearchRequest, whole_word: bool) -> NegatableTerm {
    let (negate, term) = raw
        .strip_prefix('!')
        .map_or((false, raw), |stripped| (true, stripped));
    let compiled = match term {
        "file:" => CompiledTerm::FileOnly,
        "folder:" => CompiledTerm::FolderOnly,
        _ if whole_word && !term.contains([':', '\\', '/', '*', '?']) => CompiledTerm::WholeWord {
            needle: normalize_str(term, request.case_sensitive).bytes().to_vec(),
            full_path: request.file_scope == GuiFileScope::FullPath,
        },
        _ if (term.contains('*') || term.contains('?')) && !term.starts_with("*.") => {
            if let Ok(pattern) = WildcardPattern::compile(term, request.case_sensitive) {
                CompiledTerm::Wildcard {
                    pattern,
                    full_path: request.file_scope == GuiFileScope::FullPath,
                }
            } else {
                CompiledTerm::Extensions(Vec::new())
            }
        }
        _ => compile_basic_term(term, request),
    };
    NegatableTerm {
        negate,
        term: compiled,
    }
}

fn compile_basic_term(term: &str, request: &GuiSearchRequest) -> CompiledTerm {
    if let Some(extensions) = term
        .strip_prefix("ext:")
        .or_else(|| term.strip_prefix("*."))
    {
        let exts = extensions
            .split(';')
            .map(|e| e.to_ascii_lowercase())
            .collect();
        return CompiledTerm::Extensions(exts);
    }
    if let Some(exact) = term.strip_prefix("exact:") {
        return CompiledTerm::ExactName(
            normalize_str(exact, request.case_sensitive)
                .bytes()
                .to_vec(),
        );
    }
    let full_path = term.contains(['/', '\\']) || request.file_scope == GuiFileScope::FullPath;
    let needle = normalize_str(term, request.case_sensitive).bytes().to_vec();
    let ascii_only = simd::is_all_ascii(&needle);
    let pure_cjk_exact = !ascii_only && std::str::from_utf8(&needle).is_ok_and(is_pure_cjk_exact);
    let cjk_exact_safe =
        pure_cjk_exact || std::str::from_utf8(&needle).is_ok_and(is_exact_utf8_safe);
    CompiledTerm::Substring {
        needle,
        ascii_only,
        cjk_exact_safe,
        pure_cjk_exact,
        full_path,
    }
}

#[inline]
fn eval_term(
    term: &CompiledTerm,
    path: &Path,
    path_str: &str,
    directory: bool,
    case_sensitive: bool,
) -> bool {
    match term {
        CompiledTerm::FileOnly => !directory,
        CompiledTerm::FolderOnly => directory,
        CompiledTerm::Extensions(exts) => path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| exts.iter().any(|w| ext.eq_ignore_ascii_case(w))),
        CompiledTerm::ExactName(expected) => {
            let name = file_name_str(path_str);
            if simd::is_all_ascii(name.as_bytes()) && simd::is_all_ascii(expected) {
                if case_sensitive {
                    name.as_bytes() == expected.as_slice()
                } else {
                    name.as_bytes().eq_ignore_ascii_case(expected)
                }
            } else {
                normalize_str(name, case_sensitive).bytes() == expected.as_slice()
            }
        }
        CompiledTerm::WholeWord { needle, full_path } => {
            let target = if *full_path {
                path_str
            } else {
                file_name_str(path_str)
            };
            target
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(|word| {
                    if simd::is_all_ascii(word.as_bytes()) && simd::is_all_ascii(needle) {
                        if case_sensitive {
                            word.as_bytes() == needle.as_slice()
                        } else {
                            word.as_bytes().eq_ignore_ascii_case(needle)
                        }
                    } else {
                        normalize_str(word, case_sensitive).bytes() == needle.as_slice()
                    }
                })
        }
        CompiledTerm::Wildcard { pattern, full_path } => {
            let target = if *full_path {
                path_str
            } else {
                file_name_str(path_str)
            };
            pattern.is_match(target.as_bytes())
        }
        CompiledTerm::Substring {
            needle,
            ascii_only,
            cjk_exact_safe,
            pure_cjk_exact,
            full_path,
        } => {
            if needle.is_empty() {
                return true;
            }
            let target = if *full_path {
                path_str
            } else {
                file_name_str(path_str)
            };
            let hay = target.as_bytes();
            if *pure_cjk_exact {
                return simd::memmem_cs(hay, needle).is_some();
            }
            if *cjk_exact_safe
                && crate::unicode::is_byte_preserving_fast_path(target, case_sensitive)
            {
                return simd::memmem_cs(hay, needle).is_some();
            }
            if *ascii_only && simd::is_all_ascii(hay) {
                if case_sensitive {
                    simd::memmem_cs(hay, needle).is_some()
                } else {
                    simd::memmem_ascii_ci(hay, needle).is_some()
                }
            } else {
                let norm = normalize_str(target, case_sensitive);
                simd::memmem_cs(norm.bytes(), needle).is_some()
            }
        }
    }
}

/// Pre-compiled content search pattern with SIMD-accelerated exact verification.
pub(crate) enum CompiledContentPattern {
    Literal {
        needle: Vec<u8>,
        case_sensitive: bool,
        ascii_only: bool,
        exact_utf8_safe: bool,
        pure_cjk_exact: bool,
    },
    Regex(RegexPattern),
    Wildcard(WildcardPattern),
}

impl CompiledContentPattern {
    pub(crate) fn compile(request: &GuiSearchRequest) -> Result<Self> {
        let query = &request.content_query;
        let case = request.case_sensitive;
        Ok(match request.content_mode {
            GuiContentMode::Literal => {
                let needle = normalize_str(query, case).bytes().to_vec();
                let ascii_only = simd::is_all_ascii(&needle);
                let pure_cjk_exact =
                    !ascii_only && std::str::from_utf8(&needle).is_ok_and(is_pure_cjk_exact);
                let exact_utf8_safe =
                    pure_cjk_exact || std::str::from_utf8(&needle).is_ok_and(is_exact_utf8_safe);
                Self::Literal {
                    needle,
                    case_sensitive: case,
                    ascii_only,
                    exact_utf8_safe,
                    pure_cjk_exact,
                }
            }
            GuiContentMode::Regex => Self::Regex(RegexPattern::compile(query, case)?),
            GuiContentMode::Wildcard => Self::Wildcard(WildcardPattern::compile(query, case)?),
        })
    }

    pub(crate) fn candidate_grams(&self) -> Vec<u64> {
        let anchor = match self {
            Self::Literal { needle, .. } => Some(needle.as_slice()),
            Self::Regex(pattern) => pattern.mandatory_literal(),
            Self::Wildcard(pattern) => pattern.mandatory_literal(),
        };
        let Some(anchor) = anchor.and_then(|bytes| std::str::from_utf8(bytes).ok()) else {
            return Vec::new();
        };
        extract_query_grams(anchor)
    }

    /// Finds up to 3 exact matches in `body` using whole-buffer SIMD fast paths whenever safe.
    pub(crate) fn find_matches(
        &self,
        path: &Path,
        body: &str,
        doc_foldable_non_ascii: bool,
    ) -> Vec<GuiMatch> {
        match self {
            Self::Literal {
                needle,
                case_sensitive,
                ascii_only,
                exact_utf8_safe,
                pure_cjk_exact,
            } => {
                if needle.is_empty() {
                    return Vec::new();
                }
                // Fast path 1: Pure CJK (zero NFC/folding interactions) or non-folding doc -> whole-buffer SIMD memmem_cs!
                if *pure_cjk_exact || (*exact_utf8_safe && !doc_foldable_non_ascii) {
                    return find_whole_buffer_simd_matches(path, body, needle, true);
                }
                // Use the raw bytes only when the source does not need Unicode normalization.
                if *ascii_only && !doc_foldable_non_ascii {
                    return find_whole_buffer_simd_matches(path, body, needle, *case_sensitive);
                }
                // General Unicode fallback with per-line ASCII fast path
                find_unicode_literal_matches(path, body, needle, *case_sensitive, *ascii_only)
            }
            Self::Regex(pattern) => find_pattern_matches(
                path,
                body,
                pattern.mandatory_literal(),
                pattern.case_sensitive(),
                doc_foldable_non_ascii,
                |line| pattern.find_starts(line),
            ),
            Self::Wildcard(pattern) => find_pattern_matches(
                path,
                body,
                pattern.mandatory_literal(),
                pattern.case_sensitive(),
                doc_foldable_non_ascii,
                |line| pattern.find_starts(line),
            ),
        }
    }
}

/// Whole-buffer SIMD mandatory-literal pre-jump for Regex/Wildcard:
/// jumps directly to lines containing `mandatory_literal` instead of scanning every line.
fn find_pattern_matches<F: Fn(&[u8]) -> Vec<u32>>(
    path: &Path,
    body: &str,
    mandatory_literal: Option<&[u8]>,
    case_sensitive: bool,
    doc_foldable_non_ascii: bool,
    find_starts: F,
) -> Vec<GuiMatch> {
    if let Some(lit) = mandatory_literal
        && !lit.is_empty()
    {
        let lit_ascii = simd::is_all_ascii(lit);
        let lit_exact = std::str::from_utf8(lit).is_ok_and(is_exact_utf8_safe);
        let can_simd_jump = (lit_exact || lit_ascii) && !doc_foldable_non_ascii;
        if can_simd_jump {
            let bytes = body.as_bytes();
            let mut matches = Vec::new();
            let mut search_pos = 0_usize;
            let mut counted_pos = 0_usize;
            let mut line_num = 1_u32;
            let mut last_line_start = usize::MAX;

            while matches.len() < 3 && search_pos < bytes.len() {
                let rel = if lit_exact || case_sensitive {
                    simd::memmem_cs(&bytes[search_pos..], lit)
                } else {
                    simd::memmem_ascii_ci(&bytes[search_pos..], lit)
                };
                let Some(rel) = rel else {
                    break;
                };
                let hit = search_pos + rel;
                let line_start = simd::memrchr(&bytes[..hit], b'\n').map_or(0, |p| p + 1);
                let mut line_end =
                    simd::memchr(&bytes[hit..], b'\n').map_or(bytes.len(), |p| hit + p);
                let next_search = if line_end < bytes.len() {
                    line_end + 1
                } else {
                    bytes.len()
                };
                if line_end > line_start && bytes[line_end - 1] == b'\r' {
                    line_end -= 1;
                }
                if line_start != last_line_start {
                    last_line_start = line_start;
                    line_num += simd::count_byte(&bytes[counted_pos..line_start], b'\n') as u32;
                    counted_pos = line_start;
                    let line_str = &body[line_start..line_end];
                    for offset in find_starts(line_str.as_bytes())
                        .into_iter()
                        .take(3 - matches.len())
                    {
                        matches.push(format_gui_match(path, line_num, offset, line_str));
                    }
                }
                search_pos = next_search;
            }
            return matches;
        }
    }

    let mut matches = Vec::new();
    for (i, line) in body.lines().enumerate() {
        for offset in find_starts(line.as_bytes())
            .into_iter()
            .take(3 - matches.len())
        {
            matches.push(format_gui_match(path, (i + 1) as u32, offset, line));
        }
        if matches.len() == 3 {
            break;
        }
    }
    matches
}

/// Whole-body SIMD literal match finder (zero line iteration until a hit is found).
fn find_whole_buffer_simd_matches(
    path: &Path,
    body: &str,
    needle: &[u8],
    case_sensitive: bool,
) -> Vec<GuiMatch> {
    let bytes = body.as_bytes();
    let mut matches = Vec::with_capacity(3);
    let mut search_pos = 0_usize;
    let mut counted_pos = 0_usize;
    let mut line_num = 1_u32;

    while matches.len() < 3 && search_pos < bytes.len() {
        let rel = if case_sensitive {
            simd::memmem_cs(&bytes[search_pos..], needle)
        } else {
            simd::memmem_ascii_ci(&bytes[search_pos..], needle)
        };
        let Some(rel) = rel else {
            break;
        };
        let hit = search_pos + rel;
        if simd::memchr(&bytes[hit..hit + needle.len()], b'\n').is_some()
            || simd::memchr(&bytes[hit..hit + needle.len()], b'\r').is_some()
        {
            search_pos = hit + 1;
            continue;
        }
        line_num += simd::count_byte(&bytes[counted_pos..hit], b'\n') as u32;
        counted_pos = hit;

        let line_start = simd::memrchr(&bytes[..hit], b'\n').map_or(0, |p| p + 1);
        let mut line_end = simd::memchr(&bytes[hit..], b'\n').map_or(bytes.len(), |p| hit + p);
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line_str = &body[line_start..line_end];
        let col = (hit - line_start) as u32;
        matches.push(format_gui_match(path, line_num, col, line_str));
        search_pos = hit + 1;
    }
    matches
}

/// Literal matching on a decoded prefix. Returns `None` when a match's
/// line has no terminating `\n` inside the prefix yet (caller must decode
/// more), `Some` otherwise. Only valid for the SIMD fast-path cases
/// (pure-CJK / exact-UTF8-safe / ASCII non-foldable bodies).
pub(crate) fn prefix_literal_matches(
    path: &Path,
    bytes: &[u8],
    needle: &[u8],
    case_sensitive: bool,
    complete: bool,
) -> Option<Vec<GuiMatch>> {
    let mut matches = Vec::with_capacity(3);
    let mut search_pos = 0_usize;
    let mut counted_pos = 0_usize;
    let mut line_num = 1_u32;
    while matches.len() < 3 && search_pos < bytes.len() {
        let rel = if case_sensitive {
            simd::memmem_cs(&bytes[search_pos..], needle)
        } else {
            simd::memmem_ascii_ci(&bytes[search_pos..], needle)
        };
        let Some(rel) = rel else {
            break;
        };
        let hit = search_pos + rel;
        if simd::memchr(&bytes[hit..hit + needle.len()], b'\n').is_some()
            || simd::memchr(&bytes[hit..hit + needle.len()], b'\r').is_some()
        {
            search_pos = hit + 1;
            continue;
        }
        let line_end_rel = simd::memchr(&bytes[hit..], b'\n');
        if line_end_rel.is_none() && !complete {
            return None;
        }
        line_num += simd::count_byte(&bytes[counted_pos..hit], b'\n') as u32;
        counted_pos = hit;
        let line_start = simd::memrchr(&bytes[..hit], b'\n').map_or(0, |p| p + 1);
        let mut line_end = line_end_rel.map_or(bytes.len(), |p| hit + p);
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        // line_start/line_end are at ASCII boundaries of the original
        // valid UTF-8 body, so this sub-slice is valid UTF-8.
        let Ok(line_str) = std::str::from_utf8(&bytes[line_start..line_end]) else {
            return None;
        };
        let col = (hit - line_start) as u32;
        matches.push(format_gui_match(path, line_num, col, line_str));
        search_pos = hit + 1;
    }
    Some(matches)
}

fn find_unicode_literal_matches(
    path: &Path,
    body: &str,
    needle: &[u8],
    case_sensitive: bool,
    ascii_only: bool,
) -> Vec<GuiMatch> {
    let mut matches = Vec::new();
    for (i, line) in body.lines().enumerate() {
        let line_bytes = line.as_bytes();
        let line_is_ascii = simd::is_all_ascii(line_bytes);
        if line_is_ascii {
            if !ascii_only {
                continue;
            }
            // Zero-alloc ASCII line fast path!
            let mut pos = 0_usize;
            while matches.len() < 3 && pos + needle.len() <= line_bytes.len() {
                let rel = if case_sensitive {
                    simd::memmem_cs(&line_bytes[pos..], needle)
                } else {
                    simd::memmem_ascii_ci(&line_bytes[pos..], needle)
                };
                let Some(rel) = rel else {
                    break;
                };
                let offset = pos + rel;
                matches.push(format_gui_match(path, (i + 1) as u32, offset as u32, line));
                pos = offset + 1;
            }
            if matches.len() == 3 {
                break;
            }
            continue;
        }
        let normalized = normalize_utf8(line_bytes, case_sensitive);
        let hay = normalized.as_ref().map_or(line_bytes, |n| n.bytes());
        let mut pos = 0_usize;
        while matches.len() < 3 && pos + needle.len() <= hay.len() {
            let Some(rel) = simd::memmem_cs(&hay[pos..], needle) else {
                break;
            };
            let offset = pos + rel;
            let origin = normalized
                .as_ref()
                .map_or(offset as u32, |n| n.origin_at(offset));
            matches.push(format_gui_match(path, (i + 1) as u32, origin, line));
            pos = offset + 1;
        }
        if matches.len() == 3 {
            break;
        }
    }
    matches
}

/// Extracts compact 64-bit Unicode 1/2/3-gram keys for a query anchor string.
pub(crate) fn extract_query_grams(anchor: &str) -> Vec<u64> {
    let normalized = normalize_str(anchor, false);
    let chars: Vec<char> = std::str::from_utf8(normalized.bytes())
        .unwrap_or_default()
        .chars()
        .collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let width = chars.len().min(3);
    let step = (chars.len() - width + 1).div_ceil(8);
    let mut seen = HashSet::new();
    let mut grams = Vec::with_capacity(8);
    for window in chars.windows(width).step_by(step) {
        let gram = window
            .iter()
            .fold(1_u64, |key, ch| (key << 21) | u64::from(*ch));
        if seen.insert(gram) {
            grams.push(gram);
        }
    }
    grams
}

/// Extracts all unique Unicode 1/2/3-gram keys from a document or path string.
/// Uses O(1) stack bitsets for ASCII 1-grams/2-grams and a fast L1-resident open-addressed
/// hash set for 3-grams/non-ASCII grams, eliminating O(N log N) sorting per file.
pub(crate) fn extract_document_grams(text: &str, out: &mut Vec<u64>) {
    out.clear();
    // Short-string fast path (filenames, paths, tiny snippets): avoids zeroing 34 KiB of stack bitsets/hash tables!
    if text.len() <= 256 {
        for line in text.lines() {
            let line_bytes = line.as_bytes();
            if simd::is_all_ascii(line_bytes) {
                let mut c1 = 0_u64;
                let mut c2 = 0_u64;
                for (count, &raw_b) in line_bytes.iter().enumerate() {
                    let c = u64::from(raw_b.to_ascii_lowercase());
                    out.push((1_u64 << 21) | c);
                    if count >= 1 {
                        out.push((1_u64 << 42) | (c1 << 21) | c);
                    }
                    if count >= 2 {
                        out.push((1_u64 << 63) | (c2 << 42) | (c1 << 21) | c);
                    }
                    c2 = c1;
                    c1 = c;
                }
            } else {
                let normalized = normalize_str(line, false);
                let mut prev = 0_u64;
                let mut prev2 = 0_u64;
                for ch in std::str::from_utf8(normalized.bytes())
                    .unwrap_or_default()
                    .chars()
                {
                    let c = u64::from(ch);
                    let single = (1_u64 << 21) | c;
                    out.push(single);
                    if prev != 0 {
                        out.push((prev << 21) | c);
                    }
                    if prev2 != 0 {
                        let pair = (prev2 << 21) | (prev & ((1_u64 << 21) - 1));
                        out.push((pair << 21) | c);
                    }
                    prev2 = prev;
                    prev = single;
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        return;
    }
    let mut ascii1 = [0_u64; 2]; // 128 bits
    let mut ascii2 = [0_u64; 256]; // 16384 bits = 2 KiB
    let mut has_ascii1 = false;
    let mut has_ascii2 = false;

    // 4096-slot L1-friendly open-addressed set (32 KiB on stack; zero heap alloc!).
    // If load > 50% (very large/high-entropy file), fall back to sort+dedup on `out`.
    const SET_BITS: usize = 12;
    const SET_SIZE: usize = 1 << SET_BITS;
    const SET_MASK: usize = SET_SIZE - 1;
    let mut table = [0_u64; SET_SIZE];
    let mut table_count = 0_usize;
    let mut overflowed = false;

    #[inline(always)]
    fn insert_key(
        key: u64,
        table: &mut [u64; SET_SIZE],
        table_count: &mut usize,
        overflowed: &mut bool,
        out: &mut Vec<u64>,
    ) {
        if *overflowed {
            out.push(key);
            return;
        }
        let mut idx = (key.wrapping_mul(0x517c_c1b7_2722_0a95) >> (64 - SET_BITS)) as usize;
        loop {
            let slot = table[idx];
            if slot == key {
                return;
            }
            if slot == 0 {
                table[idx] = key;
                *table_count += 1;
                out.push(key);
                if *table_count >= SET_SIZE / 2 {
                    *overflowed = true;
                }
                return;
            }
            idx = (idx + 1) & SET_MASK;
        }
    }

    for line in text.lines() {
        let line_bytes = line.as_bytes();
        if simd::is_all_ascii(line_bytes) {
            let mut c1 = 0_usize;
            let mut c2 = 0_usize;
            for (count, &raw_b) in line_bytes.iter().enumerate() {
                let c = raw_b.to_ascii_lowercase() as usize;
                ascii1[c >> 6] |= 1_u64 << (c & 63);
                has_ascii1 = true;
                if count >= 1 {
                    let idx2 = (c1 << 7) | c;
                    ascii2[idx2 >> 6] |= 1_u64 << (idx2 & 63);
                    has_ascii2 = true;
                }
                if count >= 2 {
                    let gram3 =
                        (1_u64 << 63) | ((c2 as u64) << 42) | ((c1 as u64) << 21) | (c as u64);
                    insert_key(gram3, &mut table, &mut table_count, &mut overflowed, out);
                }
                c2 = c1;
                c1 = c;
            }
        } else {
            let normalized = normalize_str(line, false);
            let mut prev = 0_u64;
            let mut prev2 = 0_u64;
            for ch in std::str::from_utf8(normalized.bytes())
                .unwrap_or_default()
                .chars()
            {
                let c = u64::from(ch);
                let single = (1_u64 << 21) | c;
                insert_key(single, &mut table, &mut table_count, &mut overflowed, out);
                if prev != 0 {
                    insert_key(
                        (prev << 21) | c,
                        &mut table,
                        &mut table_count,
                        &mut overflowed,
                        out,
                    );
                }
                if prev2 != 0 {
                    let pair = (prev2 << 21) | (prev & ((1_u64 << 21) - 1));
                    insert_key(
                        (pair << 21) | c,
                        &mut table,
                        &mut table_count,
                        &mut overflowed,
                        out,
                    );
                }
                prev2 = prev;
                prev = single;
            }
        }
    }

    if has_ascii1 {
        for (word_idx, &bits) in ascii1.iter().enumerate() {
            let mut b = bits;
            while b != 0 {
                let tz = b.trailing_zeros() as u64;
                let c = (word_idx as u64) * 64 + tz;
                let k = (1_u64 << 21) | c;
                insert_key(k, &mut table, &mut table_count, &mut overflowed, out);
                b &= b - 1;
            }
        }
    }
    if has_ascii2 {
        for (word_idx, &bits) in ascii2.iter().enumerate() {
            let mut b = bits;
            while b != 0 {
                let tz = b.trailing_zeros() as u64;
                let idx = (word_idx as u64) * 64 + tz;
                let c1 = idx >> 7;
                let c0 = idx & 0x7f;
                let k = (1_u64 << 42) | (c1 << 21) | c0;
                insert_key(k, &mut table, &mut table_count, &mut overflowed, out);
                b &= b - 1;
            }
        }
    }
    if overflowed {
        out.sort_unstable();
        out.dedup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_keeps_pipes_inside_quotes() {
        assert_eq!(
            tokenize_catalog_expr(r#""a|b" c|d"#),
            vec![
                vec!["a|b".to_string(), "c".to_string()],
                vec!["d".to_string()]
            ]
        );
        assert_eq!(
            tokenize_catalog_expr("foo bar|baz"),
            vec![
                vec!["foo".to_string(), "bar".to_string()],
                vec!["baz".to_string()]
            ]
        );
        assert_eq!(tokenize_catalog_expr(""), vec![Vec::<String>::new()]);
    }

    #[test]
    fn fullwidth_uppercase_needs_folding() {
        // U+FF21..=U+FF3A fold to lowercase; fullwidth lowercase and CJK are safe.
        assert!(has_foldable_non_ascii("\u{FF21}BC".as_bytes()));
        assert!(!has_foldable_non_ascii("\u{FF41}bc".as_bytes()));
        assert!(!has_foldable_non_ascii("\u{4E2D}\u{6587}".as_bytes()));
        assert!(has_foldable_non_ascii("Stra\u{DF}e".as_bytes()));
    }
}
