//! Persistent full-text & filename index for Windows desktop search (`PRV4CNT1`).
//!
//! Architecture:
//! - `decoder`: Stable file reading, BOM/UTF-8/Shift_JIS decoding, in-process OOXML/PDF extraction
//! - `compress`: Zero-dependency LZ4-style block compression for compact saved text previews
//! - `query`: Pre-compiled filename/content query matchers with SIMD exact verification
//! - `storage`: Lock-free atomic binary snapshot (`PRV4CNT1`) with delta-varint posting lists

pub mod compress;
mod decoder;
mod query;
mod storage;

pub use decoder::supports_content;

use crate::MetadataFileKind;
use crate::extraction::ExtractorConfig;
use crate::governor::{
    BackgroundPacer, BackgroundPriorityGuard, ForegroundSearchGuard, recommended_bg_threads,
};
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

pub struct ContentIndex {
    store: PathBuf,
    state: IndexState,
    gram_scratch: Vec<u64>,
    pacer: BackgroundPacer,
    snapshot_stamp: Option<(SystemTime, u64)>,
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
        })
    }

    pub fn begin_scan(&mut self) -> Result<i64> {
        Ok(next_generation(&self.store)?)
    }

    /// Refreshes an already open reader after a complete snapshot is published.
    pub fn refresh(&mut self) -> Result<()> {
        let stamp = IndexState::snapshot_stamp(&self.store)?;
        if self.snapshot_stamp != stamp {
            self.state = IndexState::load(&self.store)?;
            self.snapshot_stamp = stamp;
        }
        Ok(())
    }

    /// Makes the files processed so far searchable without pruning files yet to be scanned.
    pub fn publish_checkpoint(&mut self, scan: i64) -> Result<bool> {
        if !self.state.dirty_snapshot {
            return Ok(false);
        }
        self.state.save(&self.store, scan)?;
        self.state.dirty_snapshot = false;
        Ok(true)
    }

    pub fn update_batch(
        &mut self,
        scan: i64,
        sources: &[ContentSource],
        extractor: &ExtractorConfig,
        stopped: &impl Fn() -> bool,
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
            struct Precomputed {
                path: String,
                size: u64,
                modified_ns: u128,
                directory: bool,
                skipped: bool,
                has_body: bool,
                foldable_non_ascii: bool,
                comp_body: Vec<u8>,
                raw_len: u32,
                name_grams: Vec<u64>,
                body_grams: Vec<u64>,
            }
            let chunk_size = to_index.len().div_ceil(workers);
            let mut results: Vec<Vec<Precomputed>> = (0..workers).map(|_| Vec::new()).collect();
            std::thread::scope(|scope| {
                for (chunk, out_slot) in to_index.chunks(chunk_size).zip(results.iter_mut()) {
                    scope.spawn(move || {
                        let _bg = BackgroundPriorityGuard::enter();
                        let mut pacer = BackgroundPacer::low_impact();
                        let mut local = Vec::with_capacity(chunk.len());
                        for (source, path_str, wants_body) in chunk {
                            pacer.checkpoint();
                            let mut name_grams = Vec::new();
                            let norm_path = path_str.replace('\\', "/");
                            extract_document_grams(&norm_path, &mut name_grams);
                            if *wants_body {
                                match read_stable_text(&source.path, extractor) {
                                    Ok(text) => {
                                        let raw = text.as_bytes();
                                        let foldable = has_foldable_non_ascii(raw);
                                        let mut comp_body = Vec::with_capacity(raw.len() / 2);
                                        compress::compress_into(raw, &mut comp_body);
                                        let mut body_grams = Vec::new();
                                        extract_document_grams(&text, &mut body_grams);
                                        local.push(Precomputed {
                                            path: path_str.clone(),
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: false,
                                            has_body: true,
                                            foldable_non_ascii: foldable,
                                            comp_body,
                                            raw_len: raw.len() as u32,
                                            name_grams,
                                            body_grams,
                                        });
                                    }
                                    Err(_) => {
                                        local.push(Precomputed {
                                            path: path_str.clone(),
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: true,
                                            has_body: false,
                                            foldable_non_ascii: false,
                                            comp_body: Vec::new(),
                                            raw_len: 0,
                                            name_grams,
                                            body_grams: Vec::new(),
                                        });
                                    }
                                }
                            } else {
                                local.push(Precomputed {
                                    path: path_str.clone(),
                                    size: source.size,
                                    modified_ns: source.modified_ns,
                                    directory: source.directory,
                                    skipped: false,
                                    has_body: false,
                                    foldable_non_ascii: false,
                                    comp_body: Vec::new(),
                                    raw_len: 0,
                                    name_grams,
                                    body_grams: Vec::new(),
                                });
                            }
                        }
                        *out_slot = local;
                    });
                }
            });
            for batch_res in results {
                for item in batch_res {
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
                        &item.comp_body,
                        item.raw_len,
                        &item.name_grams,
                        &item.body_grams,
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
            self.publish_checkpoint(scan)?;
        }
        Ok(with_body)
    }

    pub fn preserve_unreadable_folder(&mut self, scan: i64, folder: &Path) -> Result<()> {
        let prefix = format!(
            "{}{}",
            folder.display().to_string().trim_end_matches(['\\', '/']),
            std::path::MAIN_SEPARATOR
        );
        for doc in &mut self.state.docs {
            if doc.seen < scan && doc.path.starts_with(&prefix) {
                doc.seen = scan;
            }
        }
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

        let mut rows = Vec::new();
        let mut examined = 0_usize;
        let mut more = false;
        let limit = request.max_files.max(1);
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
            if self.state.decompress_body(slot, &mut body_buf).is_err() {
                return false;
            }
            let Ok(body) = std::str::from_utf8(&body_buf) else {
                return false;
            };
            let matches = pattern.find_matches(path, body, doc.foldable_non_ascii);
            if matches.is_empty() {
                return false;
            }
            if rows.len() == limit {
                more = true;
                return true;
            }
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                relative_path: path.parent().unwrap_or(path).to_path_buf(),
                absolute_path: path.to_path_buf(),
                size: doc.size,
                modified_ns: doc.modified_ns,
                kind: MetadataFileKind::File,
                matches,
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
            let mut rows = Vec::new();
            let mut more = false;
            let limit = request.max_files.max(1);
            'outer: for ext in exts {
                if let Some(list) = self.state.ext_postings.get(ext) {
                    for &slot in list {
                        let doc = &self.state.docs[slot as usize];
                        let path = Path::new(&doc.path);
                        if !compiled.matches_path(path, &doc.path, doc.directory) {
                            continue;
                        }
                        if rows.len() >= limit {
                            more = true;
                            break 'outer;
                        }
                        rows.push(GuiResultRow {
                            file_id: doc.id,
                            name: path
                                .file_name()
                                .unwrap_or(path.as_os_str())
                                .to_string_lossy()
                                .into_owned(),
                            relative_path: path.parent().unwrap_or(path).to_path_buf(),
                            absolute_path: path.to_path_buf(),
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

        let mut rows = Vec::new();
        let mut more = false;
        let limit = request.max_files.max(1);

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
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                relative_path: path.parent().unwrap_or(path).to_path_buf(),
                absolute_path: path.to_path_buf(),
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
