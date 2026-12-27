//! PersonalRag V3.2 HyperEngine (`PRV3HYP1` + `PRV3DEL1`):
//! - Ultra-fast single-pass parallel index builder (SIMD ASCII lowercasing, L1/L2 bitsets, zero HashSets).
//! - Zero-copy `mmap` persistent index capped at 0.30% of source bytes or the required layout size.
//! - Multi-block parallel SIMD verification (`std::thread::scope` + AVX-512BW/AVX2 + atomic early-stop).
//! - Live & durable delta overlay (`PRV3DEL1`) for create / modify / rename / delete without base rebuild.
//! - Native in-process DOCX/XLSX/PPTX/PDF support with zero disk-bloat + bounded RAM cache.
//! - Persistent `MmapPool` + `IncrementalSearchSession` for sub-50us keystroke-by-keystroke search.

use crate::hyper_doc::{self, DocKind};
use crate::pattern::{PatternError, RegexPattern, WildcardPattern};
use crate::simd;
use crate::unicode::{normalize_str, normalize_utf8};
use crate::{
    ExactMatcher, SearchHit, SearchLimits, SearchMetrics, SearchOutcome, fold_for_index, ratio,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const HYPER_INDEX_MAGIC: &[u8; 8] = b"PRV3HYP1";
pub const HYPER_DELTA_MAGIC: &[u8; 8] = b"PRV3DEL1";
pub const HYPER_INDEX_VERSION: u32 = 4;
pub const HYPER_SEMANTIC_ID: u32 = 0x0003_0001;
pub const HYPER_BLOCK_TARGET_BYTES: usize = 1024 * 1024; // 1 MiB logical blocks
// Leave room below the hard limit for the delta overlay.
const HYPER_ANCHOR_TARGET_NUM: u128 = 9;
const HYPER_HARD_LIMIT_NUM: u128 = 30;
const HYPER_RATIO_DEN: u128 = 10_000;
const HEADER_BYTES: usize = 80;
const CHECKSUM_BYTES: usize = size_of::<u64>();
const INLINE_DF1_FLAG: u64 = 1_u64 << 23;
const VALUE_MASK_23: u64 = (1_u64 << 23) - 1;
const SUB_SHIFT: usize = 13; // 8 KiB sub-chunks
const SUB_FULL_BLOCK: u8 = 254;
const Q3_L1_EMPTY: u32 = u32::MAX;
const MAX_RARE_DF: u8 = 16;
const DOC_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
#[cfg(not(windows))]
const MMAP_POOL_MAX_FILES: usize = 512;

#[derive(Debug)]
pub enum HyperError {
    Io(io::Error),
    InvalidFormat(&'static str),
    ChecksumMismatch,
    SourceDrift(PathBuf),
    CapacityExceeded(f64),
    Pattern(PatternError),
}

impl fmt::Display for HyperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::InvalidFormat(s) => write!(f, "invalid PRV3HYP1 index: {s}"),
            Self::ChecksumMismatch => write!(f, "PRV3HYP1 checksum mismatch"),
            Self::SourceDrift(p) => write!(f, "source changed: {}", p.display()),
            Self::CapacityExceeded(r) => {
                write!(f, "index ratio {:.4}% exceeds 0.30% hard limit", r * 100.0)
            }
            Self::Pattern(e) => write!(f, "pattern error: {e}"),
        }
    }
}

impl std::error::Error for HyperError {}

impl From<io::Error> for HyperError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<PatternError> for HyperError {
    fn from(e: PatternError) -> Self {
        Self::Pattern(e)
    }
}

type Result<T> = std::result::Result<T, HyperError>;

#[derive(Default)]
struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxBuildHasher = std::hash::BuildHasherDefault<FxHasher>;
type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
type FxHashSet<K> = HashSet<K, FxBuildHasher>;

mod codec;
mod incremental;
mod ingest;
mod mmap;
mod search;

use codec::*;
pub use incremental::{
    IncrementalHit, IncrementalSearchSession, IncrementalUpdate, OwnedIncrementalState,
};
use incremental::{extract_line_at, record_hit};
pub use ingest::build_and_publish_hyper;
use ingest::{base_line_at_offset, collect_files, compute_span_sub_window};
pub use mmap::MmapView;

// Caches, Delta Overlay & Core Structs
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DocVerifyCache {
    map: FxHashMap<u32, Arc<Vec<u8>>>,
    order: VecDeque<u32>,
    total_bytes: usize,
}

impl DocVerifyCache {
    fn get(&self, file_id: u32) -> Option<Arc<Vec<u8>>> {
        self.map.get(&file_id).cloned()
    }

    fn invalidate(&mut self, file_id: u32) {
        if let Some(old) = self.map.remove(&file_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
    }

    fn insert(&mut self, file_id: u32, data: Arc<Vec<u8>>) {
        let len = data.len();
        if len > DOC_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = self.map.insert(file_id, data) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        } else {
            self.order.push_back(file_id);
        }
        self.total_bytes += len;
        while self.total_bytes > DOC_CACHE_MAX_BYTES {
            let Some(evict_id) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&evict_id) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
    }
}

#[cfg(not(windows))]
#[derive(Default)]
struct MmapPool {
    map: FxHashMap<u32, Arc<MmapView>>,
    order: VecDeque<u32>,
}

#[cfg(not(windows))]
impl MmapPool {
    fn get(&self, file_id: u32) -> Option<Arc<MmapView>> {
        self.map.get(&file_id).cloned()
    }

    fn invalidate(&mut self, file_id: u32) {
        self.map.remove(&file_id);
    }

    fn insert(&mut self, file_id: u32, view: Arc<MmapView>) {
        if self.map.insert(file_id, view).is_none() {
            self.order.push_back(file_id);
            while self.order.len() > MMAP_POOL_MAX_FILES {
                if let Some(evict) = self.order.pop_front() {
                    self.map.remove(&evict);
                }
            }
        }
    }
}

pub(super) enum MmapSlice<'a> {
    Borrowed(&'a MmapView),
    Owned(Arc<MmapView>),
}

impl<'a> MmapSlice<'a> {
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(v) => v.as_slice(),
            Self::Owned(v) => v.as_slice(),
        }
    }
}

/// Compact in-memory mini-filter for a created or content-modified file in the delta overlay.
#[derive(Clone, Debug)]
struct DeltaFileEntry {
    file_id: u32,
    rel_path: PathBuf,
    kind: DocKind,
    size: u64,
    modified_ns: u128,
    is_pure_ascii: bool,
    unigram_mask: [u64; 4],
    /// Tiny 256-bit (32-byte) bigram Bloom filter per delta file for O(1) rejection!
    bigram_bloom: [u64; 4],
}

impl DeltaFileEntry {
    #[inline]
    fn may_match(&self, folded: &[u8]) -> bool {
        for &b in folded {
            if ((self.unigram_mask[(b >> 6) as usize] >> (b & 63)) & 1) == 0 {
                return false;
            }
        }
        for w in folded.windows(2) {
            let bg = k2(w[0], w[1]) as u64;
            let (h1, h2) = bloom_pair(bg, 255);
            if ((self.bigram_bloom[(h1 >> 6) as usize] >> (h1 & 63)) & 1) == 0
                || ((self.bigram_bloom[(h2 >> 6) as usize] >> (h2 & 63)) & 1) == 0
            {
                return false;
            }
        }
        true
    }
}

fn build_delta_entry(
    root: &Path,
    file_id: u32,
    rel_path: PathBuf,
    kind: DocKind,
) -> io::Result<(DeltaFileEntry, Option<Arc<Vec<u8>>>)> {
    let full = root.join(&rel_path);
    let meta = fs::metadata(&full)?;
    let size = meta.len();
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());

    let mapped_holder;
    let doc_arc: Option<Arc<Vec<u8>>>;
    let bytes: &[u8] = if kind.is_document() {
        let extracted = Arc::new(hyper_doc::extract_logical_units_bytes(&full, kind)?);
        doc_arc = Some(extracted);
        doc_arc.as_ref().unwrap().as_slice()
    } else {
        doc_arc = None;
        mapped_holder = MmapView::open(&full)?;
        mapped_holder.as_slice()
    };

    let is_pure_ascii = simd::is_all_ascii(bytes);
    let mut unigram_mask = [0_u64; 4];
    let mut bigram_bloom = [0_u64; 4];
    let mut fold_buf = Vec::new();
    let folded_all: &[u8] = if is_pure_ascii {
        simd::fold_ascii_lower_into(bytes, &mut fold_buf);
        &fold_buf
    } else {
        fold_buf = fold_for_index(bytes);
        &fold_buf
    };

    for &b in folded_all {
        unigram_mask[(b >> 6) as usize] |= 1_u64 << (b & 63);
    }
    for w in folded_all.windows(2) {
        let bg = k2(w[0], w[1]) as u64;
        let (h1, h2) = bloom_pair(bg, 255);
        bigram_bloom[(h1 >> 6) as usize] |= 1_u64 << (h1 & 63);
        bigram_bloom[(h2 >> 6) as usize] |= 1_u64 << (h2 & 63);
    }

    Ok((
        DeltaFileEntry {
            file_id,
            rel_path,
            kind,
            size,
            modified_ns,
            is_pure_ascii,
            unigram_mask,
            bigram_bloom,
        },
        doc_arc,
    ))
}

#[derive(Default)]
struct HyperOverlay {
    generation: u64,
    next_delta_file_id: u32,
    tombstones: FxHashSet<u32>,
    path_overrides: FxHashMap<u32, PathBuf>,
    upserts: FxHashMap<u32, DeltaFileEntry>,
    /// Current path -> active file_id (for O(1) modify/rename/delete lookup)
    path_to_id: HashMap<PathBuf, u32>,
}

#[derive(Clone, Debug, Default)]
pub struct ReconcileStats {
    pub created: usize,
    pub modified: usize,
    pub deleted: usize,
    pub delta_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperFileInfo {
    pub file_id: u32,
    pub rel_path: PathBuf,
    pub size: u64,
    pub modified_ns: u128,
    pub kind: DocKind,
}

#[derive(Clone, Debug)]
pub struct HyperCapacityReport {
    pub selected_source_bytes: u64,
    pub total_index_bytes: u64,
    pub block_count: usize,
    pub file_count: usize,
    pub observed_bigrams: usize,
    pub bloom_bytes: usize,
    pub anchor_count: usize,
    pub anchor_section_bytes: usize,
    pub catalog_and_map_bytes: usize,
}

impl HyperCapacityReport {
    pub fn index_source_ratio(&self) -> f64 {
        ratio(self.total_index_bytes, self.selected_source_bytes)
    }
}

#[derive(Clone, Debug)]
struct FileEntry {
    rel_path: PathBuf,
    size: u64,
    modified_ns: u128,
    kind: DocKind,
}

#[derive(Clone, Copy, Debug)]
struct BlockSpan {
    file_id: u32,
    start: u64,
    len: u32,
    start_line: u32,
    line_count: u32,
}

#[derive(Clone, Debug)]
struct BlockMeta {
    searchable_bytes: u64,
    is_pure_ascii: bool,
    has_special_fold: bool,
    spans: Vec<BlockSpan>,
}

struct PoolShared {
    tasks: Vec<Box<dyn FnOnce() + Send + 'static>>,
    active_tasks: usize,
    shutdown: bool,
}

struct HyperPool {
    exec_lock: Mutex<()>,
    shared: Arc<(Mutex<PoolShared>, Condvar, Condvar)>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

struct ScopeWaitGuard<'a>(&'a (Mutex<PoolShared>, Condvar, Condvar));
impl Drop for ScopeWaitGuard<'_> {
    fn drop(&mut self) {
        let (mtx, _, cv_done) = self.0;
        let mut g = mtx.lock().unwrap();
        while g.active_tasks > 0 {
            g = cv_done.wait(g).unwrap();
        }
    }
}

impl HyperPool {
    fn new(num_workers: usize) -> Self {
        let shared = Arc::new((
            Mutex::new(PoolShared {
                tasks: Vec::with_capacity(num_workers),
                active_tasks: 0,
                shutdown: false,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let mut threads = Vec::with_capacity(num_workers);
        for idx in 0..num_workers {
            let shared_cl = Arc::clone(&shared);
            let handle = std::thread::Builder::new()
                .name(format!("hyper-worker-{idx}"))
                .spawn(move || {
                    let (mtx, cv_worker, cv_done) = &*shared_cl;
                    loop {
                        let task = {
                            let mut g = mtx.lock().unwrap();
                            while !g.shutdown && g.tasks.is_empty() {
                                g = cv_worker.wait(g).unwrap();
                            }
                            if g.shutdown && g.tasks.is_empty() {
                                return;
                            }
                            g.tasks.pop().unwrap()
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                        let mut g = mtx.lock().unwrap();
                        g.active_tasks -= 1;
                        if g.active_tasks == 0 {
                            cv_done.notify_one();
                        }
                    }
                })
                .expect("failed to spawn hyper worker thread");
            threads.push(handle);
        }
        Self {
            exec_lock: Mutex::new(()),
            shared,
            threads,
        }
    }

    fn scope<'scope, F>(&self, mut tasks: Vec<F>)
    where
        F: FnOnce() + Send + 'scope,
    {
        if tasks.is_empty() {
            return;
        }
        let local_task = tasks.remove(0);
        if tasks.is_empty() {
            local_task();
            return;
        }
        let _exec_guard = self.exec_lock.lock().unwrap();
        let (mtx, cv_worker, _) = &*self.shared;
        {
            let mut g = mtx.lock().unwrap();
            g.active_tasks = tasks.len();
            for t in tasks {
                let boxed: Box<dyn FnOnce() + Send + 'scope> = Box::new(t);
                // SAFETY: `ScopeWaitGuard` below blocks unconditionally until `active_tasks == 0`,
                // ensuring all worker executions finish strictly before `'scope` ends.
                let static_boxed: Box<dyn FnOnce() + Send + 'static> =
                    unsafe { std::mem::transmute(boxed) };
                g.tasks.push(static_boxed);
            }
            cv_worker.notify_all();
        }
        let _wait_guard = ScopeWaitGuard(&self.shared);
        local_task();
    }
}

impl Drop for HyperPool {
    fn drop(&mut self) {
        let (mtx, cv_worker, _) = &*self.shared;
        {
            let mut g = mtx.lock().unwrap();
            g.shutdown = true;
            cv_worker.notify_all();
        }
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

/// Zero-copy `mmap`-backed PersonalRag V3.4 HyperIndex with persistent worker pool & live delta overlay.
pub struct HyperIndex {
    root: PathBuf,
    #[cfg(not(windows))]
    mmap: MmapView,
    #[cfg(windows)]
    mmap: Vec<u8>,
    selected_source_bytes: u64,
    block_count: usize,
    words_per_bitmap: usize,
    bloom_bits_mask: u64,
    anchor_count: usize,
    unigram_offset: usize,
    bigram_offset: usize,
    bloom_offset: usize,
    anchor_offset: usize,
    postings_offset: usize,
    files: Vec<FileEntry>,
    blocks: Vec<BlockMeta>,
    #[cfg(not(windows))]
    base_mmaps: Vec<OnceLock<MmapView>>,
    #[cfg(not(windows))]
    mmap_pool: Mutex<MmapPool>,
    doc_cache: Mutex<DocVerifyCache>,
    overlay: RwLock<HyperOverlay>,
    pool: OnceLock<HyperPool>,
    avail_threads: usize,
}
