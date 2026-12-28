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
}

mod scan;
mod search;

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
