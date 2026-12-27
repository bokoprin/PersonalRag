use crate::extraction::{ExtractorConfig, is_extractable_document};
use crate::hyper::{HyperFileInfo, HyperIndex, OwnedIncrementalState, build_and_publish_hyper};
use crate::incremental::load_bundle;
use crate::metadata::MetadataFileKind;
use crate::windows_watch::WatchEvent;
use crate::{SearchLimits, normalize_str};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const GUI_FIRST_BATCH_FILES: usize = 100;
pub const GUI_PREVIEW_CHARS: usize = 180;
const HYPER_INDEX_FILENAME: &str = "hyper.prv3";
const HYPER_DELTA_FILENAME: &str = "hyper.prv3del";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiFileScope {
    Filename,
    FullPath,
}

impl GuiFileScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filename => "filename",
            Self::FullPath => "full-path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiContentMode {
    Literal,
    Regex,
    Wildcard,
}

impl GuiContentMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Literal => "literal",
            Self::Regex => "regex",
            Self::Wildcard => "wildcard",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuiSearchRequest {
    pub file_query: String,
    pub content_query: String,
    pub file_scope: GuiFileScope,
    pub content_mode: GuiContentMode,
    pub case_sensitive: bool,
    pub max_files: usize,
}

impl Default for GuiSearchRequest {
    fn default() -> Self {
        Self {
            file_query: String::new(),
            content_query: String::new(),
            file_scope: GuiFileScope::Filename,
            content_mode: GuiContentMode::Literal,
            case_sensitive: false,
            max_files: GUI_FIRST_BATCH_FILES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuiMatch {
    pub line_number: u32,
    pub byte_offset: u32,
    pub location: String,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuiResultRow {
    pub file_id: u64,
    pub name: String,
    pub relative_path: PathBuf,
    pub absolute_path: PathBuf,
    pub size: u64,
    pub modified_ns: u128,
    pub kind: MetadataFileKind,
    pub matches: Vec<GuiMatch>,
}

impl GuiResultRow {
    pub fn visible_match_count(&self) -> usize {
        self.matches.len()
    }

    pub fn primary_location(&self) -> &str {
        self.matches
            .first()
            .map_or("", |value| value.location.as_str())
    }

    pub fn primary_preview(&self) -> &str {
        self.matches
            .first()
            .map_or("", |value| value.preview.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuiSearchStats {
    pub elapsed: Duration,
    pub candidate_content_hits: usize,
    pub returned_files: usize,
    pub bundle_generation: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuiSearchResponse {
    pub rows: Vec<GuiResultRow>,
    pub stats: GuiSearchStats,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuiIndexStatus {
    pub root: PathBuf,
    pub store: PathBuf,
    pub bundle_generation: u64,
    pub content_generation: u64,
    pub metadata_generation: u64,
    pub delta_generation: u64,
    pub state_generation: u64,
    pub metadata_records: usize,
    pub delta_changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuiError(String);

impl GuiError {
    fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl fmt::Display for GuiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GuiError {}

pub struct GuiSearchSession {
    root: PathBuf,
    store: PathBuf,
    _extractor: ExtractorConfig,
    index: Arc<HyperIndex>,
    incremental: Mutex<OwnedIncrementalState>,
    base_generation: u64,
    /// Relative path -> metadata bundle `file_id`, restoring the Step 1-5
    /// contract that result rows expose metadata file ids. Empty when no
    /// bundle is present; rows then fall back to hyper-internal ids.
    metadata_file_ids: HashMap<PathBuf, u64>,
}

impl GuiSearchSession {
    pub fn load(
        root: impl AsRef<Path>,
        store: impl AsRef<Path>,
        extractor: ExtractorConfig,
    ) -> Result<Self, GuiError> {
        let root = root.as_ref().to_path_buf();
        let store = store.as_ref().to_path_buf();
        let index_path = store.join(HYPER_INDEX_FILENAME);
        let delta_path = store.join(HYPER_DELTA_FILENAME);

        let index = if index_path.exists() {
            match HyperIndex::open(&root, &index_path) {
                Ok(idx) => {
                    if delta_path.exists() {
                        let _ = idx.load_delta(&delta_path);
                    }
                    if let Ok(stats) = idx.reconcile_dir()
                        && (stats.created > 0 || stats.modified > 0 || stats.deleted > 0)
                    {
                        let _ = idx.save_delta(&store);
                    }
                    idx
                }
                Err(_) => {
                    let (built_path, _) = build_and_publish_hyper(&root, &store)
                        .map_err(|e| GuiError::new(format!("failed to build V3.2 index: {e}")))?;
                    let _ = fs::remove_file(&delta_path);
                    HyperIndex::open(&root, &built_path)
                        .map_err(|e| GuiError::new(format!("failed to open V3.2 index: {e}")))?
                }
            }
        } else {
            let (built_path, _) = build_and_publish_hyper(&root, &store)
                .map_err(|e| GuiError::new(format!("failed to build V3.2 index: {e}")))?;
            HyperIndex::open(&root, &built_path)
                .map_err(|e| GuiError::new(format!("failed to open V3.2 index: {e}")))?
        };

        let mut metadata_file_ids = HashMap::new();
        if let Ok(bundle) = load_bundle(&root, &store) {
            for record in bundle.metadata.records() {
                metadata_file_ids.insert(record.path.clone(), record.file_id);
            }
        }

        Ok(Self {
            root,
            store,
            _extractor: extractor,
            index: Arc::new(index),
            incremental: Mutex::new(OwnedIncrementalState::new(
                false,
                GUI_FIRST_BATCH_FILES.saturating_mul(3),
            )),
            base_generation: 1,
            metadata_file_ids,
        })
    }

    pub fn reload(&mut self) -> Result<GuiIndexStatus, GuiError> {
        let delta_path = self.store.join(HYPER_DELTA_FILENAME);
        let (built_path, _) = build_and_publish_hyper(&self.root, &self.store)
            .map_err(|e| GuiError::new(format!("failed to rebuild V3.2 index: {e}")))?;
        let _ = fs::remove_file(&delta_path);
        let index = HyperIndex::open(&self.root, &built_path)
            .map_err(|e| GuiError::new(format!("failed to open rebuilt V3.2 index: {e}")))?;
        self.index = Arc::new(index);
        self.base_generation = self.base_generation.saturating_add(1);
        self.incremental.lock().unwrap().clear();
        Ok(self.status())
    }

    /// Reconciles live filesystem changes into the V3.2 delta overlay (`PRV3DEL1`).
    /// Returns `true` if any create/modify/delete was applied.
    pub fn reconcile_changes(&mut self) -> Result<bool, GuiError> {
        let stats = self
            .index
            .reconcile_dir()
            .map_err(|e| GuiError::new(format!("reconcile failed: {e}")))?;
        let changed = stats.created > 0 || stats.modified > 0 || stats.deleted > 0;
        if changed {
            self.index
                .save_delta(&self.store)
                .map_err(|e| GuiError::new(format!("save_delta failed: {e}")))?;
        }
        Ok(changed)
    }

    /// Applies granular `ReadDirectoryChangesW` events directly onto the live V3.2 delta overlay.
    /// Renames complete in ~2.7 us with zero re-indexing.
    pub fn apply_watch_events(&mut self, events: &[WatchEvent]) -> Result<bool, GuiError> {
        if events.iter().any(|e| matches!(e, WatchEvent::RescanNeeded)) {
            return self.reconcile_changes();
        }
        let store_rel = self
            .store
            .strip_prefix(&self.root)
            .ok()
            .map(Path::to_path_buf);
        let mut any_changed = false;

        for event in events {
            match event {
                WatchEvent::Created(rel) => {
                    let norm = normalize_rel_path(rel);
                    if !should_track_rel(&norm, store_rel.as_deref()) {
                        continue;
                    }
                    if self.root.join(&norm).is_file() && self.index.apply_create(&norm).is_ok() {
                        any_changed = true;
                    }
                }
                WatchEvent::Modified(rel) => {
                    let norm = normalize_rel_path(rel);
                    if !should_track_rel(&norm, store_rel.as_deref()) {
                        continue;
                    }
                    if self.root.join(&norm).is_file() && self.index.apply_modify(&norm).is_ok() {
                        any_changed = true;
                    }
                }
                WatchEvent::Deleted(rel) => {
                    let norm = normalize_rel_path(rel);
                    if !should_track_rel(&norm, store_rel.as_deref()) {
                        continue;
                    }
                    if self.index.apply_delete(&norm) {
                        any_changed = true;
                    }
                }
                WatchEvent::Renamed { old, new } => {
                    let old_norm = normalize_rel_path(old);
                    let new_norm = normalize_rel_path(new);
                    let track_old = should_track_rel(&old_norm, store_rel.as_deref());
                    let track_new = should_track_rel(&new_norm, store_rel.as_deref());
                    if track_old && track_new {
                        match self.index.apply_rename(&old_norm, &new_norm) {
                            Ok(true) => any_changed = true,
                            Ok(false)
                                if self.root.join(&new_norm).is_file()
                                    && self.index.apply_create(&new_norm).is_ok() =>
                            {
                                any_changed = true;
                            }
                            _ => {}
                        }
                    } else if track_old {
                        if self.index.apply_delete(&old_norm) {
                            any_changed = true;
                        }
                    } else if track_new
                        && self.root.join(&new_norm).is_file()
                        && self.index.apply_create(&new_norm).is_ok()
                    {
                        any_changed = true;
                    }
                }
                WatchEvent::RescanNeeded => unreachable!(),
            }
        }

        if any_changed {
            self.index
                .save_delta(&self.store)
                .map_err(|e| GuiError::new(format!("save_delta failed: {e}")))?;
        }
        Ok(any_changed)
    }

    pub fn status(&self) -> GuiIndexStatus {
        let delta_gen = self.index.overlay_generation();
        let active_files = self.index.active_file_count();
        let delta_changes = self.index.delta_change_count();
        GuiIndexStatus {
            root: self.root.clone(),
            store: self.store.clone(),
            bundle_generation: self.base_generation + delta_gen,
            content_generation: self.base_generation,
            metadata_generation: self.base_generation,
            delta_generation: delta_gen,
            state_generation: self.base_generation + delta_gen,
            metadata_records: active_files,
            delta_changes,
        }
    }

    pub fn search(&self, request: &GuiSearchRequest) -> Result<GuiSearchResponse, GuiError> {
        let started = Instant::now();
        let file_query = request.file_query.trim();
        let content_query = request.content_query.trim();
        let max_files = request.max_files.max(1);
        let generation = self.base_generation + self.index.overlay_generation();

        if file_query.is_empty() && content_query.is_empty() {
            return Ok(GuiSearchResponse {
                rows: Vec::new(),
                stats: GuiSearchStats {
                    elapsed: started.elapsed(),
                    candidate_content_hits: 0,
                    returned_files: 0,
                    bundle_generation: generation,
                },
            });
        }

        let (mut rows, candidate_content_hits) = if content_query.is_empty() {
            (self.search_metadata(file_query, request, max_files), 0)
        } else {
            self.search_content(file_query, content_query, request, max_files)?
        };

        rows.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.relative_path.cmp(&right.relative_path))
                .then_with(|| left.file_id.cmp(&right.file_id))
        });
        rows.truncate(max_files);
        let returned_files = rows.len();
        Ok(GuiSearchResponse {
            rows,
            stats: GuiSearchStats {
                elapsed: started.elapsed(),
                candidate_content_hits,
                returned_files,
                bundle_generation: generation,
            },
        })
    }

    fn search_metadata(
        &self,
        file_query: &str,
        request: &GuiSearchRequest,
        max_files: usize,
    ) -> Vec<GuiResultRow> {
        let full_path = request.file_scope == GuiFileScope::FullPath;
        self.index
            .search_filenames(file_query, full_path, request.case_sensitive, max_files)
            .into_iter()
            .map(|info| self.row_from_info(&info, Vec::new()))
            .collect()
    }

    fn search_content(
        &self,
        file_query: &str,
        content_query: &str,
        request: &GuiSearchRequest,
        max_files: usize,
    ) -> Result<(Vec<GuiResultRow>, usize), GuiError> {
        // Fast keystroke-by-keystroke incremental path for literal queries without a file filter
        if request.content_mode == GuiContentMode::Literal && file_query.is_empty() {
            let mut inc = self.incremental.lock().unwrap();
            let max_hits = max_files.saturating_mul(3).max(150);
            inc.configure(request.case_sensitive, max_hits);
            let update = inc
                .update_query(&self.index, content_query)
                .map_err(|e| GuiError::new(format!("incremental search failed: {e}")))?;
            let candidate_content_hits = update.hits.len();
            let mut rows = Vec::<GuiResultRow>::new();
            let mut row_by_file = HashMap::<u32, usize>::new();

            for h in update.hits {
                let Some(info) = self.index.file_info(h.file_id) else {
                    continue;
                };
                let matched = format_gui_match(
                    &info.rel_path,
                    h.line_number,
                    h.byte_offset_in_line,
                    &h.raw_line,
                );
                let index = if let Some(idx) = row_by_file.get(&info.file_id).copied() {
                    idx
                } else {
                    if rows.len() >= max_files {
                        break;
                    }
                    let idx = rows.len();
                    rows.push(self.row_from_info(&info, Vec::new()));
                    row_by_file.insert(info.file_id, idx);
                    idx
                };
                rows[index].matches.push(matched);
            }
            return Ok((rows, candidate_content_hits));
        }

        // General HyperIndex V3.2 SIMD + Parallel Verification path (Regex, Wildcard, or Literal + file_query)
        let _limits = SearchLimits {
            max_files: if file_query.is_empty() {
                max_files
            } else {
                max_files.saturating_mul(8).max(500)
            },
            max_matches_seen: max_files.saturating_mul(12).max(1000),
            max_snippets_per_file: 3,
        };
        let outcome = match request.content_mode {
            GuiContentMode::Literal => self
                .index
                .search_first_batch(content_query, request.case_sensitive)
                .map_err(|e| GuiError::new(format!("content search failed: {e}")))?,
            GuiContentMode::Regex => self
                .index
                .search_regex_first_batch(content_query, request.case_sensitive)
                .map_err(|e| GuiError::new(format!("regex search failed: {e}")))?,
            GuiContentMode::Wildcard => self
                .index
                .search_wildcard_first_batch(content_query, request.case_sensitive)
                .map_err(|e| GuiError::new(format!("wildcard search failed: {e}")))?,
        };

        let candidate_content_hits = outcome.hits.len();
        let mut rows = Vec::<GuiResultRow>::new();
        let mut row_by_file = HashMap::<u32, usize>::new();
        let mut info_cache = HashMap::<u32, Option<HyperFileInfo>>::new();

        for hit in outcome.hits {
            let info_opt = info_cache
                .entry(hit.file_id)
                .or_insert_with(|| self.index.file_info(hit.file_id));
            let Some(info) = info_opt.as_ref() else {
                continue;
            };
            if !file_query.is_empty()
                && !gui_file_query_matches(
                    &info.rel_path,
                    file_query,
                    request.file_scope,
                    request.case_sensitive,
                )
            {
                continue;
            }
            let raw_line = self
                .index
                .preview_line(info.file_id, hit.line_number)
                .unwrap_or_default();
            let matched = format_gui_match(
                &info.rel_path,
                hit.line_number,
                hit.byte_offset_in_line,
                &raw_line,
            );
            let index = if let Some(idx) = row_by_file.get(&info.file_id).copied() {
                idx
            } else {
                if rows.len() >= max_files {
                    break;
                }
                let idx = rows.len();
                rows.push(self.row_from_info(info, Vec::new()));
                row_by_file.insert(info.file_id, idx);
                idx
            };
            rows[index].matches.push(matched);
        }
        Ok((rows, candidate_content_hits))
    }

    fn row_from_info(&self, info: &HyperFileInfo, matches: Vec<GuiMatch>) -> GuiResultRow {
        let name = info
            .rel_path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| info.rel_path.to_string_lossy().into_owned());
        GuiResultRow {
            file_id: self
                .metadata_file_ids
                .get(&info.rel_path)
                .copied()
                .unwrap_or(info.file_id as u64),
            name,
            relative_path: info.rel_path.clone(),
            absolute_path: self.root.join(&info.rel_path),
            size: info.size,
            modified_ns: info.modified_ns,
            kind: MetadataFileKind::File,
            matches,
        }
    }
}

#[inline]
fn push_u32_decimal(dst: &mut String, mut n: u32) {
    let mut buf = [0_u8; 10];
    let mut idx = 10;
    loop {
        idx -= 1;
        buf[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // SAFETY: buf[idx..] contains only ASCII digits '0'..='9'
    dst.push_str(unsafe { std::str::from_utf8_unchecked(&buf[idx..]) });
}

pub(crate) fn format_gui_match(
    relative_path: &Path,
    line_number: u32,
    byte_offset: u32,
    raw_line: &str,
) -> GuiMatch {
    let preview = context_preview(raw_line, byte_offset as usize, GUI_PREVIEW_CHARS);
    let mut location = String::with_capacity(32);
    if is_extractable_document(relative_path) {
        location.push_str("Unit ");
    } else {
        location.push_str("Line ");
    }
    push_u32_decimal(&mut location, line_number);
    location.push_str(" · byte ");
    push_u32_decimal(&mut location, byte_offset);
    GuiMatch {
        line_number,
        byte_offset,
        location,
        preview,
    }
}

fn normalize_rel_path(rel: &Path) -> PathBuf {
    let s = rel.to_string_lossy();
    if s.contains('\\') {
        PathBuf::from(s.replace('\\', "/"))
    } else {
        rel.to_path_buf()
    }
}

fn should_track_rel(rel: &Path, store_rel: Option<&Path>) -> bool {
    if let Some(sr) = store_rel
        && rel.starts_with(sr)
    {
        return false;
    }
    for comp in rel.components() {
        if let Component::Normal(os) = comp
            && let Some(name) = os.to_str()
            && matches!(
                name,
                ".git" | "target" | "node_modules" | ".venv" | "venv" | "dist" | "build"
            )
        {
            return false;
        }
    }
    true
}

pub fn gui_file_query_matches(
    path: &Path,
    query: &str,
    scope: GuiFileScope,
    case_sensitive: bool,
) -> bool {
    let text = match scope {
        GuiFileScope::Filename => path.file_name().and_then(|value| value.to_str()),
        GuiFileScope::FullPath => path.to_str(),
    };
    let Some(text) = text else {
        return false;
    };
    let (text, query) = if scope == GuiFileScope::FullPath {
        (
            canonicalize_separators(text),
            canonicalize_separators(query),
        )
    } else {
        (text.to_owned(), query.to_owned())
    };
    let haystack = normalize_str(&text, case_sensitive);
    let needle = normalize_str(&query, case_sensitive);
    contains_subslice(haystack.bytes(), needle.bytes())
}

fn canonicalize_separators(value: &str) -> String {
    if value.contains('\\') {
        value.replace('\\', "/")
    } else {
        value.to_owned()
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || needle.len() <= haystack.len()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
}

pub fn format_file_size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
        ("B", 1),
    ];
    for (unit, divisor) in UNITS {
        if bytes >= divisor || divisor == 1 {
            if divisor == 1 {
                return format!("{bytes} B");
            }
            return format!("{:.1} {unit}", bytes as f64 / divisor as f64);
        }
    }
    "0 B".to_string()
}

pub fn format_modified_ns_utc(modified_ns: u128) -> String {
    if modified_ns == 0 {
        return "—".to_string();
    }
    let seconds = (modified_ns / 1_000_000_000).min(i64::MAX as u128) as i64;
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 }.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

pub fn context_preview(text: &str, byte_offset: usize, max_chars: usize) -> String {
    if text.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut center = byte_offset.min(text.len());
    while center > 0 && !text.is_char_boundary(center) {
        center -= 1;
    }
    let chars = text.char_indices().collect::<Vec<_>>();
    let center_char = chars
        .partition_point(|(offset, _)| *offset < center)
        .min(chars.len());
    let half = max_chars / 2;
    let start_char = center_char.saturating_sub(half);
    let end_char = (start_char + max_chars).min(chars.len());
    let start = chars.get(start_char).map_or(text.len(), |value| value.0);
    let end = chars.get(end_char).map_or(text.len(), |value| value.0);
    let mut result = String::new();
    if start > 0 {
        result.push('…');
    }
    result.push_str(&text[start..end]);
    if end < text.len() {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_query_uses_frozen_unicode_and_separator_semantics() {
        let path = Path::new("Docs\\Cafe\u{301}/Report.TXT");
        assert!(gui_file_query_matches(
            path,
            "Café/REPORT",
            GuiFileScope::FullPath,
            false
        ));
        assert!(!gui_file_query_matches(
            path,
            "report.txt",
            GuiFileScope::Filename,
            true
        ));
        assert!(gui_file_query_matches(
            path,
            "Report.TXT",
            GuiFileScope::Filename,
            true
        ));
    }

    #[test]
    fn file_size_and_modified_time_are_human_readable() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(1536), "1.5 KiB");
        assert_eq!(format_modified_ns_utc(0), "—");
        assert_eq!(
            format_modified_ns_utc(1_609_459_200_000_000_000),
            "2021-01-01 00:00:00Z"
        );
    }

    #[test]
    fn context_preview_is_utf8_safe_and_bounded() {
        let text = "0123456789日本語abcdefghij";
        let offset = text.find("日本").unwrap() + 1;
        let preview = context_preview(text, offset, 10);
        assert!(preview.contains("日本語"));
        assert!(preview.chars().count() <= 12);
    }

    #[test]
    fn gui_session_uses_hyper_v3_incremental_and_live_delta_overlay() {
        let tmp = std::env::temp_dir().join("personalrag_gui_v32_test");
        let _ = fs::remove_dir_all(&tmp);
        let root = tmp.join("root");
        let store = tmp.join("store");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("alpha.rs"), "fn alpha_needle() {}\n").unwrap();

        let mut session =
            GuiSearchSession::load(&root, &store, ExtractorConfig::default()).unwrap();

        // Keystroke-by-keystroke incremental search
        let r1 = session
            .search(&GuiSearchRequest {
                content_query: "alpha".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r1.rows.len(), 1);
        assert!(r1.rows[0].primary_preview().contains("alpha_needle"));

        let r2 = session
            .search(&GuiSearchRequest {
                content_query: "alpha_needle".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r2.rows.len(), 1);

        // Live create + rename + delete via WatchEvent
        fs::write(root.join("beta.txt"), "beta_watch_needle\n").unwrap();
        assert!(
            session
                .apply_watch_events(&[WatchEvent::Created(PathBuf::from("beta.txt"))])
                .unwrap()
        );
        let r3 = session
            .search(&GuiSearchRequest {
                content_query: "beta_watch_needle".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r3.rows.len(), 1);
        assert_eq!(r3.rows[0].name, "beta.txt");

        fs::rename(root.join("beta.txt"), root.join("beta_renamed.txt")).unwrap();
        assert!(
            session
                .apply_watch_events(&[WatchEvent::Renamed {
                    old: PathBuf::from("beta.txt"),
                    new: PathBuf::from("beta_renamed.txt"),
                }])
                .unwrap()
        );

        // Reopen session from disk: PRV3DEL1 delta overlay must persist!
        drop(session);
        let mut reloaded =
            GuiSearchSession::load(&root, &store, ExtractorConfig::default()).unwrap();
        let r4 = reloaded
            .search(&GuiSearchRequest {
                content_query: "beta_watch_needle".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r4.rows.len(), 1);
        assert_eq!(r4.rows[0].name, "beta_renamed.txt");

        fs::remove_file(root.join("beta_renamed.txt")).unwrap();
        assert!(
            reloaded
                .apply_watch_events(&[WatchEvent::Deleted(PathBuf::from("beta_renamed.txt"))])
                .unwrap()
        );
        let r5 = reloaded
            .search(&GuiSearchRequest {
                content_query: "beta_watch_needle".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r5.rows.len(), 0);

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod send_tests {
    use super::GuiSearchSession;

    fn assert_send<T: Send>() {}

    #[test]
    fn gui_session_can_live_on_background_search_thread() {
        assert_send::<GuiSearchSession>();
    }
}
