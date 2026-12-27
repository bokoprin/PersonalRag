//! Persistent full-text & filename index for Windows desktop search (`PRV4CNT1`).
//!
//! Architecture:
//! - `decoder`: Stable file reading, BOM/UTF-8/Shift_JIS decoding, in-process OOXML/PDF extraction
//! - `compress`: Zero-dependency LZ4-style block compression for compact saved text previews
//! - `query`: Pre-compiled filename/content query matchers with SIMD exact verification
//! - `storage`: Lock-free atomic binary snapshot (`PRV4CNT1`) with delta-varint posting lists

mod codec;
pub mod compress;
mod decoder;
mod query;
pub(crate) mod storage;

pub use decoder::supports_content;

use crate::MetadataFileKind;
use crate::extraction::ExtractorConfig;
use crate::governor::{BackgroundPacer, ForegroundSearchGuard, recommended_bg_threads};
use crate::gui::{GuiResultRow, GuiSearchRequest, GuiSearchResponse, GuiSearchStats};
use decoder::read_stable_text;
use query::{
    CompiledContentPattern, CompiledNameQuery, extract_document_grams, has_foldable_non_ascii,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use storage::{IndexState, current_generation, next_generation};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone)]
pub struct ContentSource {
    pub path: PathBuf,
    pub size: u64,
    pub modified_ns: u128,
    pub directory: bool,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct ContentProgress {
    pub visited: usize,
    pub skipped: usize,
}

#[inline]
fn split_parent_name(full: &str) -> (&str, &str) {
    let trimmed = full.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return (full, full);
    }
    match trimmed.rfind(['/', '\\']) {
        Some(pos) => {
            let parent = if pos == 0 {
                &trimmed[..1]
            } else {
                &trimmed[..pos]
            };
            (parent, &trimmed[pos + 1..])
        }
        None => ("", trimmed),
    }
}

pub struct ContentIndex {
    store: PathBuf,
    state: IndexState,
    gram_scratch: Vec<u64>,
    pacer: BackgroundPacer,
    snapshot_stamp: Option<(SystemTime, u64)>,
    segments_stamp: Option<(SystemTime, u64)>,
}

impl ContentIndex {
    pub fn open(store: &Path) -> Result<Self> {
        Self::open_inner(store, false)
    }

    pub fn open_for_scan(store: &Path) -> Result<Self> {
        Self::open_inner(store, true)
    }

    fn open_inner(store: &Path, rebuild_invalid: bool) -> Result<Self> {
        fs::create_dir_all(store)?;
        let snapshot_stamp = IndexState::snapshot_stamp(store)?;
        let segments_stamp = IndexState::segments_stamp(store)?;
        let state = match IndexState::load(store) {
            Ok(state) => state,
            Err(error)
                if rebuild_invalid
                    && matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    ) =>
            {
                IndexState {
                    dirty_snapshot: true,
                    ..IndexState::default()
                }
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            store: store.to_path_buf(),
            state,
            gram_scratch: Vec::with_capacity(2048),
            pacer: BackgroundPacer::low_impact(),
            snapshot_stamp,
            segments_stamp,
        })
    }

    pub fn begin_scan(&mut self) -> Result<i64> {
        Ok(next_generation(&self.store)?)
    }

    /// Refreshes an already open reader after a snapshot or delta segment
    /// is published.
    pub fn refresh(&mut self) -> Result<()> {
        let stamp = IndexState::snapshot_stamp(&self.store)?;
        let seg_stamp = IndexState::segments_stamp(&self.store)?;
        if self.snapshot_stamp != stamp || self.segments_stamp != seg_stamp {
            self.state = IndexState::load(&self.store)?;
            self.snapshot_stamp = stamp;
            self.segments_stamp = seg_stamp;
        }
        Ok(())
    }

    /// Makes the files processed so far searchable without pruning files yet to be scanned.
    /// Writes only changed documents as a delta segment.
    pub fn publish_checkpoint(&mut self, scan: i64) -> Result<bool> {
        if self.state.dirty_docs.is_empty() {
            return Ok(false);
        }
        let published = self.state.save_delta(&self.store, scan)?;
        self.state.dirty_snapshot = false;
        Ok(published)
    }

    pub fn update_batch(
        &mut self,
        scan: i64,
        sources: &[ContentSource],
        extractor: &ExtractorConfig,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<ContentProgress> {
        let latest = current_generation(&self.store)?;
        if latest != scan {
            return Err(io::Error::other("a newer content scan has started").into());
        }
        let mut progress = ContentProgress::default();
        let mut to_index: Vec<(&ContentSource, String, bool)> = Vec::new();

        for source in sources {
            if stopped() {
                break;
            }
            progress.visited += 1;
            let path_str = source.path.to_string_lossy();
            let wants_body = !source.directory && supports_content(&source.path);

            if let Some(&slot) = self.state.path_to_slot.get(path_str.as_ref()) {
                let doc = &mut self.state.docs[slot];
                if doc.size == source.size
                    && doc.modified_ns == source.modified_ns
                    && (!wants_body || (source.modified_ns != 0 && doc.has_body))
                    && doc.directory == source.directory
                {
                    doc.seen = scan;
                    continue;
                }
            }
            to_index.push((source, path_str.into_owned(), wants_body));
        }

        let workers = recommended_bg_threads().max(2).min(to_index.len());
        if to_index.len() >= 16 && workers > 1 {
            struct PrecomputedMeta {
                path: String,
                size: u64,
                modified_ns: u128,
                directory: bool,
                skipped: bool,
                has_body: bool,
                foldable_non_ascii: bool,
                comp_start: usize,
                comp_end: usize,
                raw_len: u32,
                name_start: usize,
                name_end: usize,
                body_start: usize,
                body_end: usize,
            }
            #[derive(Default)]
            struct WorkerBatch {
                items: Vec<PrecomputedMeta>,
                comp_arena: Vec<u8>,
                name_grams_arena: Vec<u64>,
                body_grams_arena: Vec<u64>,
            }
            let chunk_size = to_index.len().div_ceil(workers);
            let chunks: Vec<Vec<(ContentSource, String, bool)>> = to_index
                .chunks(chunk_size)
                .map(|c| {
                    c.iter()
                        .map(|(src, path, wants)| ((*src).clone(), path.clone(), *wants))
                        .collect()
                })
                .collect();
            let results: Vec<WorkerBatch> = std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for mut chunk in chunks {
                    let extractor = extractor.clone();
                    handles.push(scope.spawn(move || {
                        let mut pacer = BackgroundPacer::low_impact();
                        let mut items = Vec::with_capacity(chunk.len());
                        let mut comp_arena = Vec::with_capacity(chunk.len() * 1024);
                        let mut name_grams_arena = Vec::with_capacity(chunk.len() * 24);
                        let mut body_grams_arena = Vec::with_capacity(chunk.len() * 128);
                        let mut gram_tmp = Vec::with_capacity(2048);
                        for (source, path_str, wants_body) in chunk.iter_mut() {
                            pacer.checkpoint();
                            let name_start = name_grams_arena.len();
                            if path_str.contains('\\') {
                                let norm_path = path_str.replace('\\', "/");
                                extract_document_grams(&norm_path, &mut gram_tmp);
                            } else {
                                extract_document_grams(path_str, &mut gram_tmp);
                            }
                            name_grams_arena.extend_from_slice(&gram_tmp);
                            let name_end = name_grams_arena.len();
                            let owned_path = std::mem::take(path_str);
                            if *wants_body {
                                match read_stable_text(&source.path, &extractor) {
                                    Ok(text) => {
                                        let raw = text.as_bytes();
                                        let foldable = has_foldable_non_ascii(raw);
                                        let comp_start = comp_arena.len();
                                        compress::compress_into(raw, &mut comp_arena);
                                        let comp_end = comp_arena.len();
                                        extract_document_grams(&text, &mut gram_tmp);
                                        let body_start = body_grams_arena.len();
                                        body_grams_arena.extend_from_slice(&gram_tmp);
                                        let body_end = body_grams_arena.len();
                                        items.push(PrecomputedMeta {
                                            path: owned_path,
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: false,
                                            has_body: true,
                                            foldable_non_ascii: foldable,
                                            comp_start,
                                            comp_end,
                                            raw_len: raw.len() as u32,
                                            name_start,
                                            name_end,
                                            body_start,
                                            body_end,
                                        });
                                    }
                                    Err(_) => {
                                        items.push(PrecomputedMeta {
                                            path: owned_path,
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: true,
                                            has_body: false,
                                            foldable_non_ascii: false,
                                            comp_start: 0,
                                            comp_end: 0,
                                            raw_len: 0,
                                            name_start,
                                            name_end,
                                            body_start: 0,
                                            body_end: 0,
                                        });
                                    }
                                }
                            } else {
                                items.push(PrecomputedMeta {
                                    path: owned_path,
                                    size: source.size,
                                    modified_ns: source.modified_ns,
                                    directory: source.directory,
                                    skipped: false,
                                    has_body: false,
                                    foldable_non_ascii: false,
                                    comp_start: 0,
                                    comp_end: 0,
                                    raw_len: 0,
                                    name_start,
                                    name_end,
                                    body_start: 0,
                                    body_end: 0,
                                });
                            }
                        }
                        WorkerBatch {
                            items,
                            comp_arena,
                            name_grams_arena,
                            body_grams_arena,
                        }
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("index worker"))
                    .collect()
            });
            for batch in results {
                for item in batch.items {
                    if item.skipped {
                        progress.skipped += 1;
                    }
                    self.state.upsert_precomputed(
                        item.path,
                        item.size,
                        item.modified_ns,
                        scan,
                        item.directory,
                        item.has_body,
                        item.foldable_non_ascii,
                        &batch.comp_arena[item.comp_start..item.comp_end],
                        item.raw_len,
                        &batch.name_grams_arena[item.name_start..item.name_end],
                        &batch.body_grams_arena[item.body_start..item.body_end],
                    );
                }
            }
        } else {
            for (source, path_str, wants_body) in to_index {
                if stopped() {
                    break;
                }
                self.pacer.checkpoint();
                let body = if wants_body {
                    match read_stable_text(&source.path, extractor) {
                        Ok(text) => Some(text),
                        Err(_) => {
                            progress.skipped += 1;
                            None
                        }
                    }
                } else {
                    None
                };
                self.state.upsert_doc(
                    path_str,
                    source.size,
                    source.modified_ns,
                    scan,
                    source.directory,
                    body.as_deref(),
                    &mut self.gram_scratch,
                );
            }
        }
        Ok(progress)
    }

    pub fn finish_scan(&mut self, scan: i64) -> Result<usize> {
        let latest = current_generation(&self.store)?;
        let with_body = if latest == scan {
            self.state.prune_unseen_and_compact(scan)
        } else {
            self.state.docs.iter().filter(|d| d.has_body).count()
        };
        if latest == scan {
            self.state.save(&self.store, scan)?;
            self.state.dirty_snapshot = false;
        }
        Ok(with_body)
    }

    pub fn preserve_unreadable_folder(&mut self, scan: i64, folder: &Path) -> Result<()> {
        let prefix = format!(
            "{}{}",
            folder.display().to_string().trim_end_matches(['\\', '/']),
            std::path::MAIN_SEPARATOR
        );
        self.state.mark_seen_prefix(scan, &prefix);
        Ok(())
    }

    pub fn search(
        &self,
        request: &GuiSearchRequest,
        filename_regex: bool,
    ) -> Result<(GuiSearchResponse, bool)> {
        let _fg = ForegroundSearchGuard::enter();
        let started = Instant::now();
        let pattern = CompiledContentPattern::compile(request)?;
        let name_filter = CompiledNameQuery::compile_content_filter(request, filename_regex)?;
        let grams = pattern.candidate_grams();
        let candidates = IndexState::intersect_postings(&self.state.body_postings, &grams);

        let limit = request.max_files.max(1);
        let slots: Vec<usize> = match candidates {
            Some(slots) => slots.into_iter().map(|s| s as usize).collect(),
            None => (0..self.state.docs.len()).collect(),
        };
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        // Parallel evaluation only pays off when per-candidate work is
        // substantial (large bodies); for small bodies thread spawn/join
        // overhead dominates and the sequential early-stop is faster.
        let avg_body_len = if slots.is_empty() {
            0
        } else {
            slots
                .iter()
                .map(|&s| self.state.docs[s].body_raw_len as u64)
                .sum::<u64>()
                / slots.len() as u64
        };
        if slots.len() >= 1024 && threads > 1 && avg_body_len >= 32_768 {
            // Parallel decompress + match in windows of `limit + 1` candidates,
            // merged in slot order. A window is enough to fill `limit` matches
            // (plus one extra to detect `more`), so dense queries never
            // evaluate more candidates than the sequential path.
            let state = &self.state;
            let pattern = &pattern;
            let name_filter = &name_filter;
            let mut rows = Vec::with_capacity(limit.min(128));
            let mut examined = 0_usize;
            let mut more = false;
            'chunks: for chunk in slots.chunks(limit + 1) {
                if chunk.len() < 32 {
                    // Small window: evaluate sequentially (thread spawn cost
                    // would dominate).
                    let mut body_buf = Vec::with_capacity(8192);
                    let mut chunk_rows = Vec::new();
                    for &slot in chunk {
                        let doc = &state.docs[slot];
                        if !doc.has_body {
                            continue;
                        }
                        let path = Path::new(&doc.path);
                        if !name_filter.matches_path(path, &doc.path, doc.directory) {
                            continue;
                        }
                        examined += 1;
                        if state.decompress_body(slot, &mut body_buf).is_err() {
                            continue;
                        }
                        let body = if crate::simd::is_all_ascii(&body_buf) {
                            // SAFETY: all bytes are < 0x80, hence valid UTF-8
                            unsafe { std::str::from_utf8_unchecked(&body_buf) }
                        } else {
                            let Ok(s) = std::str::from_utf8(&body_buf) else {
                                continue;
                            };
                            s
                        };
                        let matches = pattern.find_matches(path, body, doc.foldable_non_ascii);
                        if matches.is_empty() {
                            continue;
                        }
                        let (parent, name) = split_parent_name(&doc.path);
                        chunk_rows.push(GuiResultRow {
                            file_id: doc.id,
                            name: name.to_owned(),
                            relative_path: PathBuf::from(parent),
                            absolute_path: PathBuf::from(&doc.path),
                            size: doc.size,
                            modified_ns: doc.modified_ns,
                            kind: MetadataFileKind::File,
                            matches,
                        });
                    }
                    for row in chunk_rows {
                        if rows.len() == limit {
                            more = true;
                            break 'chunks;
                        }
                        rows.push(row);
                    }
                    continue;
                }
                // Search jobs borrow `state`/`pattern`/`name_filter`, so
                // Scoped spawn (only reached for large-candidate, large-body queries).
                // here (only reached for large-candidate, large-body queries).
                let sub_size = chunk.len().div_ceil(threads);
                let mut chunk_results: Vec<(Vec<GuiResultRow>, usize)> = Vec::new();
                std::thread::scope(|scope| {
                    let mut handles = Vec::new();
                    for sub in chunk.chunks(sub_size) {
                        handles.push(scope.spawn(move || {
                            let mut body_buf = Vec::with_capacity(8192);
                            let mut out = Vec::new();
                            let mut examined = 0_usize;
                            for &slot in sub {
                                let doc = &state.docs[slot];
                                if !doc.has_body {
                                    continue;
                                }
                                let path = Path::new(&doc.path);
                                if !name_filter.matches_path(path, &doc.path, doc.directory) {
                                    continue;
                                }
                                examined += 1;
                                if state.decompress_body(slot, &mut body_buf).is_err() {
                                    continue;
                                }
                                let body = if crate::simd::is_all_ascii(&body_buf) {
                                    // SAFETY: all bytes are < 0x80, hence valid UTF-8
                                    unsafe { std::str::from_utf8_unchecked(&body_buf) }
                                } else {
                                    let Ok(s) = std::str::from_utf8(&body_buf) else {
                                        continue;
                                    };
                                    s
                                };
                                let matches =
                                    pattern.find_matches(path, body, doc.foldable_non_ascii);
                                if matches.is_empty() {
                                    continue;
                                }
                                let (parent, name) = split_parent_name(&doc.path);
                                out.push(GuiResultRow {
                                    file_id: doc.id,
                                    name: name.to_owned(),
                                    relative_path: PathBuf::from(parent),
                                    absolute_path: PathBuf::from(&doc.path),
                                    size: doc.size,
                                    modified_ns: doc.modified_ns,
                                    kind: MetadataFileKind::File,
                                    matches,
                                });
                            }
                            (out, examined)
                        }));
                    }
                    for handle in handles {
                        chunk_results.push(handle.join().expect("content search worker"));
                    }
                });
                for (chunk_rows, chunk_examined) in chunk_results {
                    examined += chunk_examined;
                    for row in chunk_rows {
                        if rows.len() == limit {
                            more = true;
                            break 'chunks;
                        }
                        rows.push(row);
                    }
                }
            }
            let stats = GuiSearchStats {
                elapsed: started.elapsed(),
                candidate_content_hits: examined,
                returned_files: rows.len(),
                ..GuiSearchStats::default()
            };
            return Ok((GuiSearchResponse { rows, stats }, more));
        }
        let mut rows = Vec::with_capacity(limit.min(128));
        let mut examined = 0_usize;
        let mut more = false;
        let mut body_buf = Vec::with_capacity(8192);

        let mut check_slot = |slot: usize| -> bool {
            let doc = &self.state.docs[slot];
            if !doc.has_body {
                return false;
            }
            let path = Path::new(&doc.path);
            if !name_filter.matches_path(path, &doc.path, doc.directory) {
                return false;
            }
            examined += 1;
            // Early-exit prefix decode for SIMD fast-path literal queries:
            // decode geometrically and stop once matches are fully formed.
            let literal_fast = match &pattern {
                CompiledContentPattern::Literal {
                    needle,
                    case_sensitive,
                    ascii_only,
                    exact_utf8_safe,
                    pure_cjk_exact,
                } if !needle.is_empty()
                    && (*pure_cjk_exact
                        || (*exact_utf8_safe && !doc.foldable_non_ascii)
                        || (*ascii_only && !doc.foldable_non_ascii)) =>
                {
                    Some((needle.as_slice(), *case_sensitive))
                }
                _ => None,
            };
            if let Some((needle, case_sensitive)) = literal_fast {
                let mut decode_limit = 16_384_usize;
                loop {
                    let Ok(decoded) =
                        self.state
                            .decompress_body_prefix(slot, &mut body_buf, decode_limit)
                    else {
                        return false;
                    };
                    let complete = decoded >= doc.body_raw_len as usize;
                    if let Some(matches) = query::prefix_literal_matches(
                        path,
                        &body_buf[..decoded],
                        needle,
                        case_sensitive,
                        complete,
                    ) {
                        if matches.is_empty() && complete {
                            return false;
                        }
                        if !matches.is_empty() {
                            if rows.len() == limit {
                                more = true;
                                return true;
                            }
                            let (parent, name) = split_parent_name(&doc.path);
                            rows.push(GuiResultRow {
                                file_id: doc.id,
                                name: name.to_owned(),
                                relative_path: PathBuf::from(parent),
                                absolute_path: PathBuf::from(&doc.path),
                                size: doc.size,
                                modified_ns: doc.modified_ns,
                                kind: MetadataFileKind::File,
                                matches,
                            });
                            return false;
                        }
                    }
                    if complete {
                        return false;
                    }
                    decode_limit = (decode_limit * 2).max(decoded + 1);
                }
            }
            if self.state.decompress_body(slot, &mut body_buf).is_err() {
                return false;
            }
            let body = if crate::simd::is_all_ascii(&body_buf) {
                // SAFETY: all bytes are < 0x80, hence valid UTF-8
                unsafe { std::str::from_utf8_unchecked(&body_buf) }
            } else {
                let Ok(s) = std::str::from_utf8(&body_buf) else {
                    return false;
                };
                s
            };
            let matches = pattern.find_matches(path, body, doc.foldable_non_ascii);
            if matches.is_empty() {
                return false;
            }
            if rows.len() == limit {
                more = true;
                return true;
            }
            let (parent, name) = split_parent_name(&doc.path);
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: name.to_owned(),
                relative_path: PathBuf::from(parent),
                absolute_path: PathBuf::from(&doc.path),
                size: doc.size,
                modified_ns: doc.modified_ns,
                kind: MetadataFileKind::File,
                matches,
            });
            false
        };

        for slot in slots {
            if check_slot(slot) {
                break;
            }
        }

        let stats = GuiSearchStats {
            elapsed: started.elapsed(),
            candidate_content_hits: examined,
            returned_files: rows.len(),
            ..GuiSearchStats::default()
        };
        Ok((GuiSearchResponse { rows, stats }, more))
    }

    pub fn search_names(
        &self,
        request: &GuiSearchRequest,
        filename_regex: bool,
        whole_word: bool,
    ) -> Result<(GuiSearchResponse, bool)> {
        let _fg = ForegroundSearchGuard::enter();
        let started = Instant::now();
        let compiled = CompiledNameQuery::compile_catalog(request, filename_regex, whole_word)?;
        let grams = compiled.anchor_grams(request);
        if grams.is_empty()
            && let Some(exts) = compiled.required_extensions()
        {
            let limit = request.max_files.max(1);
            let mut rows = Vec::with_capacity(limit.min(128));
            let mut more = false;
            let pure_ext = compiled.is_pure_extensions();
            'outer: for ext in exts {
                if let Some(list) = self.state.ext_postings.get(ext) {
                    for &slot in list {
                        let doc = &self.state.docs[slot as usize];
                        let path = Path::new(&doc.path);
                        if !pure_ext && !compiled.matches_path(path, &doc.path, doc.directory) {
                            continue;
                        }
                        if rows.len() >= limit {
                            more = true;
                            break 'outer;
                        }
                        let (parent, name) = split_parent_name(&doc.path);
                        rows.push(GuiResultRow {
                            file_id: doc.id,
                            name: name.to_owned(),
                            relative_path: PathBuf::from(parent),
                            absolute_path: PathBuf::from(&doc.path),
                            size: doc.size,
                            modified_ns: doc.modified_ns,
                            kind: MetadataFileKind::File,
                            matches: Vec::new(),
                        });
                    }
                }
            }
            let stats = GuiSearchStats {
                elapsed: started.elapsed(),
                returned_files: rows.len(),
                ..GuiSearchStats::default()
            };
            return Ok((GuiSearchResponse { rows, stats }, more));
        }
        let candidates = IndexState::intersect_postings(&self.state.name_postings, &grams);

        let limit = request.max_files.max(1);
        let mut rows = Vec::with_capacity(limit.min(128));
        let mut more = false;

        let mut check_slot = |slot: usize| -> bool {
            let doc = &self.state.docs[slot];
            let path = Path::new(&doc.path);
            if !compiled.matches_path(path, &doc.path, doc.directory) {
                return false;
            }
            if rows.len() >= limit {
                more = true;
                return true;
            }
            let (parent, name) = split_parent_name(&doc.path);
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: name.to_owned(),
                relative_path: PathBuf::from(parent),
                absolute_path: PathBuf::from(&doc.path),
                size: doc.size,
                modified_ns: doc.modified_ns,
                kind: if doc.directory {
                    MetadataFileKind::Directory
                } else {
                    MetadataFileKind::File
                },
                matches: Vec::new(),
            });
            false
        };

        if let Some(slots) = candidates {
            for slot in slots {
                if check_slot(slot as usize) {
                    break;
                }
            }
        } else {
            for slot in 0..self.state.docs.len() {
                if check_slot(slot) {
                    break;
                }
            }
        }

        let stats = GuiSearchStats {
            elapsed: started.elapsed(),
            returned_files: rows.len(),
            ..GuiSearchStats::default()
        };
        Ok((GuiSearchResponse { rows, stats }, more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::GuiContentMode;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parallel_content_search_preserves_limit_and_more_semantics() {
        // 300 large-body docs (>= 16 KiB avg) so the parallel search path
        // is exercised; the needle appears in every body.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "personalrag-parallel-{nonce}-{}",
            std::process::id()
        ));
        let root = base.join("root");
        let store = base.join("store");
        fs::create_dir_all(&root).unwrap();
        let mut sources = Vec::new();
        for i in 0..300 {
            let file = root.join(format!("doc_{i:03}.txt"));
            let mut body = String::from("NEEDLE_PARALLEL_42\n");
            while body.len() < 20_000 {
                body.push_str("filler line for large body documents\n");
            }
            fs::write(&file, &body).unwrap();
            sources.push(ContentSource {
                path: file,
                size: fs::metadata(root.join(format!("doc_{i:03}.txt")))
                    .unwrap()
                    .len(),
                modified_ns: 1,
                directory: false,
            });
        }
        let mut index = ContentIndex::open(&store).unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(generation, &sources, &ExtractorConfig::default(), &|| false)
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 300);
        // limit=100 with 300 matches: exactly 100 rows, more=true.
        let (response, more) = index
            .search(
                &GuiSearchRequest {
                    content_query: "NEEDLE_PARALLEL_42".into(),
                    max_files: 100,
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(response.rows.len(), 100);
        assert!(more);
        // limit above match count: all rows, more=false.
        let (response, more) = index
            .search(
                &GuiSearchRequest {
                    content_query: "NEEDLE_PARALLEL_42".into(),
                    max_files: 500,
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(response.rows.len(), 300);
        assert!(!more);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_segment_checkpoint_is_visible_after_reopen() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("personalrag-delta-{nonce}-{}", std::process::id()));
        let root = base.join("root");
        let store = base.join("store");
        fs::create_dir_all(&root).unwrap();
        let file_a = root.join("a.txt");
        let file_b = root.join("b.txt");
        fs::write(&file_a, "alpha original").unwrap();
        fs::write(&file_b, "beta original").unwrap();
        let src = |path: &Path, stamp| ContentSource {
            path: path.to_path_buf(),
            size: fs::metadata(path).unwrap().len(),
            modified_ns: stamp,
            directory: false,
        };
        let config = ExtractorConfig::default();
        let mut index = ContentIndex::open(&store).unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(
                generation,
                &[src(&file_a, 1), src(&file_b, 1)],
                &config,
                &|| false,
            )
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 2);
        drop(index);
        // Second scan: change only file_a, publish a checkpoint (no finish).
        fs::write(&file_a, "alpha changed delta marker").unwrap();
        let mut index = ContentIndex::open(&store).unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(generation, &[src(&file_a, 2)], &config, &|| false)
            .unwrap();
        assert!(index.publish_checkpoint(generation).unwrap());
        drop(index);
        // Reopen: delta segment must be applied (new content visible,
        // untouched file still present).
        let index = ContentIndex::open(&store).unwrap();
        let (response, _) = index
            .search(
                &GuiSearchRequest {
                    content_query: "changed delta marker".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(response.rows.len(), 1);
        assert_eq!(response.rows[0].absolute_path, file_a);
        let (response, _) = index
            .search(
                &GuiSearchRequest {
                    content_query: "beta original".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(response.rows.len(), 1);
        assert_eq!(response.rows[0].absolute_path, file_b);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn japanese_queries_and_previews_use_saved_text_across_restarts() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "personalrag-content-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&base).unwrap();
        let file = base.join("sample.txt");
        let second = base.join("spread.txt");
        let store = base.join("store");
        fs::write(&file, "明細\n今月の給与です\nStraße").unwrap();
        fs::write(&second, "給\n与\n今月の給付").unwrap();
        let src = |path: &Path, stamp| ContentSource {
            path: path.to_path_buf(),
            size: fs::metadata(path).unwrap().len(),
            modified_ns: stamp,
            directory: false,
        };
        let config = ExtractorConfig::default();
        let mut index = ContentIndex::open(&store).unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(
                generation,
                &[src(&file, 1), src(&second, 1)],
                &config,
                &|| false,
            )
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 2);
        assert_eq!(
            index
                .search_names(
                    &GuiSearchRequest {
                        file_query: "sam".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                    false
                )
                .unwrap()
                .0
                .rows[0]
                .absolute_path,
            file
        );

        drop(index);
        fs::remove_file(&file).unwrap();
        let mut index = ContentIndex::open(&store).unwrap();
        let query = |text: &str, mode| GuiSearchRequest {
            content_query: text.into(),
            content_mode: mode,
            ..GuiSearchRequest::default()
        };
        for (text, mode) in [
            ("給与", GuiContentMode::Literal),
            ("今月の給[与]", GuiContentMode::Regex),
            ("今月の給?です", GuiContentMode::Wildcard),
        ] {
            let (response, more) = index.search(&query(text, mode), false).unwrap();
            assert!(!more);
            assert_eq!(response.rows.len(), 1, "{text}");
            let row = &response.rows[0];
            assert_eq!(row.absolute_path, file);
            assert_eq!(row.matches[0].line_number, 2);
            assert!(row.matches[0].preview.contains("給与"));
        }
        assert_eq!(
            index
                .search(&query("給", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .len(),
            2
        );
        assert_eq!(
            index
                .search(&query("STRASSE", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .len(),
            1
        );
        assert!(
            index
                .search(&query("給与額", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .is_empty()
        );

        // A successful new catalog removes absent files and replaces modified text.
        fs::write(&second, "新しい給与情報").unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(generation, &[src(&second, 2)], &config, &|| false)
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 1);
        assert!(
            index
                .search_names(
                    &GuiSearchRequest {
                        file_query: "sample".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                    false
                )
                .unwrap()
                .0
                .rows
                .is_empty()
        );
        let result = index
            .search(&query("給与", GuiContentMode::Literal), false)
            .unwrap()
            .0;
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].absolute_path, second);
        assert!(
            index
                .search(&query("給付", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .is_empty()
        );
        drop(index);
        fs::remove_dir_all(base).unwrap();
    }
}
