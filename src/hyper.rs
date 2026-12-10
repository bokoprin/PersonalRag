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

// ---------------------------------------------------------------------------
// Zero-dependency OS mmap wrapper (Linux/Unix & Windows)
// ---------------------------------------------------------------------------

pub struct MmapView {
    ptr: *const u8,
    len: usize,
    #[cfg(windows)]
    mapping_handle: *mut core::ffi::c_void,
}

// SAFETY: MmapView owns an immutable read-only OS memory mapping.
unsafe impl Send for MmapView {}
unsafe impl Sync for MmapView {}

impl MmapView {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len == 0 {
            return Ok(Self {
                ptr: std::ptr::NonNull::dangling().as_ptr(),
                len: 0,
                #[cfg(windows)]
                mapping_handle: std::ptr::null_mut(),
            });
        }
        Self::from_file(&file, len)
    }

    #[cfg(unix)]
    fn from_file(file: &File, len: usize) -> io::Result<Self> {
        use std::os::unix::io::AsRawFd;
        const PROT_READ: i32 = 1;
        const MAP_PRIVATE: i32 = 2;
        const MADV_SEQUENTIAL: i32 = 2;
        const MAP_FAILED: *mut core::ffi::c_void = !0usize as *mut core::ffi::c_void;

        unsafe extern "C" {
            fn mmap(
                addr: *mut core::ffi::c_void,
                length: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut core::ffi::c_void;
            fn madvise(addr: *mut core::ffi::c_void, length: usize, advice: i32) -> i32;
        }

        // SAFETY: Valid fd and positive length; read-only private mapping.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ,
                MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Best-effort hint on valid mapping.
        unsafe {
            let _ = madvise(ptr, len, MADV_SEQUENTIAL);
        }
        Ok(Self {
            ptr: ptr as *const u8,
            len,
        })
    }

    #[cfg(windows)]
    fn from_file(file: &File, len: usize) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        const PAGE_READONLY: u32 = 0x02;
        const FILE_MAP_READ: u32 = 0x04;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileMappingW(
                hfile: *mut core::ffi::c_void,
                attrs: *const core::ffi::c_void,
                protect: u32,
                max_high: u32,
                max_low: u32,
                name: *const u16,
            ) -> *mut core::ffi::c_void;
            fn MapViewOfFile(
                hmapping: *mut core::ffi::c_void,
                access: u32,
                off_high: u32,
                off_low: u32,
                bytes: usize,
            ) -> *mut core::ffi::c_void;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }

        // SAFETY: Valid file handle and read-only mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Valid mapping handle.
        let ptr = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(mapping);
            }
            return Err(err);
        }
        Ok(Self {
            ptr: ptr as *const u8,
            len,
            mapping_handle: mapping,
        })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: Mapping is valid and immutable for `self.len` bytes until Drop.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for MmapView {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn munmap(addr: *mut core::ffi::c_void, length: usize) -> i32;
            }
            // SAFETY: `self.ptr` and `self.len` came from `mmap`.
            unsafe {
                let _ = munmap(self.ptr as *mut core::ffi::c_void, self.len);
            }
        }
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn UnmapViewOfFile(base: *const core::ffi::c_void) -> i32;
                fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
            }
            // SAFETY: Handles came from MapViewOfFile / CreateFileMappingW.
            unsafe {
                let _ = UnmapViewOfFile(self.ptr as *const core::ffi::c_void);
                if !self.mapping_handle.is_null() {
                    let _ = CloseHandle(self.mapping_handle);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Fast CRC64-ECMA & Hashing
// ---------------------------------------------------------------------------

fn crc64_ecma(bytes: &[u8]) -> u64 {
    const POLY: u64 = 0xC96C_5795_D787_0F42;
    static TABLE: std::sync::OnceLock<[u64; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0_u64; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u64;
            for _ in 0..8 {
                if (c & 1) != 0 {
                    c = (c >> 1) ^ POLY;
                } else {
                    c >>= 1;
                }
            }
            *slot = c;
        }
        t
    });
    let mut crc = !0_u64;
    for &b in bytes {
        crc = table[((crc as u8) ^ b) as usize] ^ (crc >> 8);
    }
    !crc
}

#[inline]
fn bloom_pair(tagged: u64, mask: u64) -> (u64, u64) {
    let h = tagged.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (h & mask, (h >> 32) & mask)
}

#[inline]
fn k2(a: u8, b: u8) -> usize {
    ((a as usize) << 8) | (b as usize)
}

#[inline]
fn k3(a: u8, b: u8, c: u8) -> u32 {
    ((a as u32) << 16) | ((b as u32) << 8) | (c as u32)
}

#[inline]
fn pack_anchor_key(_kind: u64, gram: u64) -> u64 {
    (gram & 0x00FF_FFFF) << 40
}

#[inline]
fn anchor_key_of(entry: u64) -> u64 {
    entry & 0xFFFF_FF00_0000_0000
}

// ---------------------------------------------------------------------------
// Varint helpers
// ---------------------------------------------------------------------------

#[inline]
fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn read_varint(data: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0_u64;
    let mut shift = 0_u32;
    loop {
        if *cursor >= data.len() {
            return Err(HyperError::InvalidFormat("truncated varint"));
        }
        let b = data[*cursor];
        *cursor += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err(HyperError::InvalidFormat("varint overflow"));
        }
    }
}

#[inline]
fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

#[inline]
fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

#[inline]
fn read_u64_le(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

// ---------------------------------------------------------------------------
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
    base_mmaps: Vec<OnceLock<Arc<MmapView>>>,
    #[cfg(not(windows))]
    mmap_pool: Mutex<MmapPool>,
    doc_cache: Mutex<DocVerifyCache>,
    overlay: RwLock<HyperOverlay>,
    pool: OnceLock<HyperPool>,
    avail_threads: usize,
}

// ---------------------------------------------------------------------------
// Ultra-Fast Single-Pass Parallel Index Builder
// ---------------------------------------------------------------------------

fn collect_files(root: &Path) -> io::Result<Vec<FileEntry>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel_path = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                let modified_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                let kind = DocKind::from_path(&rel_path);
                out.push(FileEntry {
                    rel_path,
                    size: meta.len(),
                    modified_ns,
                    kind,
                });
            }
        }
    }
    out.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

struct BuiltBlock {
    searchable_bytes: u64,
    is_pure_ascii: bool,
    has_special_fold: bool,
    spans: Vec<BlockSpan>,
    unigram_mask: [u64; 4],
    bigrams: Vec<u16>,
    trigrams: Vec<u32>,
}

const Q3_L1_SIZE: usize = 8192;
const Q3_L1_SHIFT: u32 = 19; // 32 - log2(8192)
const FULL_SUB_TAG: u32 = (SUB_FULL_BLOCK as u32) << 24;
const Q3_ASCII_LEN: usize = 128 * 128 * 128; // 2 MiB: 0=unseen, 1=single, 3=SUB_FULL_BLOCK

#[inline(always)]
fn ascii_k3_idx(b0: u8, b1: u8, b2: u8) -> usize {
    ((b0 as usize) << 14) | ((b1 as usize) << 7) | (b2 as usize)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn record_q3_ascii_slow(
    b0: u8,
    b1: u8,
    b2: u8,
    aidx: usize,
    line_tag: u32,
    bg_bitset: &mut [u64; 1024],
    q3_ascii_state: &mut [u8],
    q3_ascii_dirty: &mut Vec<u32>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
) {
    // SAFETY: `b0, b1, b2 < 128` => `aidx < Q3_ASCII_LEN`.
    let st = unsafe { *q3_ascii_state.get_unchecked(aidx) };
    if st == 0 {
        unsafe { *q3_ascii_state.get_unchecked_mut(aidx) = 1 };
        q3_ascii_dirty.push(aidx as u32);
        let g3_u32 = k3(b0, b1, b2);
        let g3 = g3_u32 as usize;
        trigrams.push(line_tag | g3_u32);
        let bg_hi = g3 >> 8;
        bg_bitset[bg_hi >> 6] |= 1_u64 << (bg_hi & 63);
        let bg_lo = g3 & 0xFFFF;
        bg_bitset[bg_lo >> 6] |= 1_u64 << (bg_lo & 63);
        let (h1, h2) = bloom_pair(g3 as u64, bloom_mask);
        bloom_local[(h1 >> 6) as usize] |= 1_u64 << (h1 & 63);
        bloom_local[(h2 >> 6) as usize] |= 1_u64 << (h2 & 63);
    } else if st == 1 {
        unsafe { *q3_ascii_state.get_unchecked_mut(aidx) = 3 };
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn record_q3_ascii_batch6_slow(
    b: [u8; 8],
    idxs: [usize; 6],
    line_tag: u32,
    bg_bitset: &mut [u64; 1024],
    q3_ascii_state: &mut [u8],
    q3_ascii_dirty: &mut Vec<u32>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
) {
    for k in 0..6 {
        let aidx = idxs[k];
        // SAFETY: `aidx < Q3_ASCII_LEN`.
        if unsafe { *q3_ascii_state.get_unchecked(aidx) } != 3 {
            record_q3_ascii_slow(
                b[k],
                b[k + 1],
                b[k + 2],
                aidx,
                line_tag,
                bg_bitset,
                q3_ascii_state,
                q3_ascii_dirty,
                trigrams,
                bloom_local,
                bloom_mask,
            );
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn index_folded_ascii_line(
    folded: &[u8],
    line_sub: u8,
    unigram_mask: &mut [u64; 4],
    bg_bitset: &mut [u64; 1024],
    q3_ascii_state: &mut [u8],
    q3_ascii_dirty: &mut Vec<u32>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
) {
    let flen = folded.len();
    if flen < 3 {
        if flen == 1 {
            let b0 = folded[0];
            unigram_mask[(b0 >> 6) as usize] |= 1_u64 << (b0 & 63);
        } else if flen == 2 {
            let bg = k2(folded[0], folded[1]);
            bg_bitset[bg >> 6] |= 1_u64 << (bg & 63);
        }
        return;
    }
    let line_tag = (line_sub as u32) << 24;
    let ptr = folded.as_ptr();
    let ap = q3_ascii_state.as_ptr();
    let mut i = 0_usize;
    while i + 8 <= flen {
        // SAFETY: `i + 8 <= flen`, and every byte in `folded` is verified `< 128`.
        let b = unsafe { (ptr.add(i) as *const [u8; 8]).read_unaligned() };
        let b0 = b[0] as usize;
        let b1 = b[1] as usize;
        let b2 = b[2] as usize;
        let b3 = b[3] as usize;
        let b4 = b[4] as usize;
        let b5 = b[5] as usize;
        let b6 = b[6] as usize;
        let b7 = b[7] as usize;
        let p01 = (b0 << 7) | b1;
        let p12 = (b1 << 7) | b2;
        let p23 = (b2 << 7) | b3;
        let p34 = (b3 << 7) | b4;
        let p45 = (b4 << 7) | b5;
        let p56 = (b5 << 7) | b6;
        let i0 = (p01 << 7) | b2;
        let i1 = (p12 << 7) | b3;
        let i2 = (p23 << 7) | b4;
        let i3 = (p34 << 7) | b5;
        let i4 = (p45 << 7) | b6;
        let i5 = (p56 << 7) | b7;
        // SAFETY: all `i* < Q3_ASCII_LEN` because all bytes are `< 128`.
        let all_full = unsafe {
            *ap.add(i0) & *ap.add(i1) & *ap.add(i2) & *ap.add(i3) & *ap.add(i4) & *ap.add(i5)
        };
        if (all_full & 2) == 0 {
            record_q3_ascii_batch6_slow(
                b,
                [i0, i1, i2, i3, i4, i5],
                line_tag,
                bg_bitset,
                q3_ascii_state,
                q3_ascii_dirty,
                trigrams,
                bloom_local,
                bloom_mask,
            );
        }
        i += 6;
    }
    while i + 3 <= flen {
        let (b0, b1, b2) = (folded[i], folded[i + 1], folded[i + 2]);
        let aidx = ascii_k3_idx(b0, b1, b2);
        // SAFETY: `aidx < Q3_ASCII_LEN`.
        if unsafe { *ap.add(aidx) } != 3 {
            record_q3_ascii_slow(
                b0,
                b1,
                b2,
                aidx,
                line_tag,
                bg_bitset,
                q3_ascii_state,
                q3_ascii_dirty,
                trigrams,
                bloom_local,
                bloom_mask,
            );
        }
        i += 1;
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn record_q3_slow(
    g3_u32: u32,
    line_tag: u32,
    l1_idx: usize,
    bg_bitset: &mut [u64; 1024],
    q3_l1: &mut [u32; Q3_L1_SIZE],
    q3_state: &mut Vec<u64>,
    q3_dirty: &mut Vec<usize>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
) {
    if q3_state.is_empty() {
        q3_state.resize(1 << 19, 0);
    }
    let g3 = g3_u32 as usize;
    let w3 = g3 >> 5;
    let shift = (g3 & 31) << 1;
    let word = q3_state[w3];
    let st = (word >> shift) & 3;
    if st == 0 {
        if word == 0 {
            q3_dirty.push(w3);
        }
        q3_state[w3] = word | (1_u64 << shift);
        trigrams.push(line_tag | g3_u32);
        let bg_hi = g3 >> 8;
        bg_bitset[bg_hi >> 6] |= 1_u64 << (bg_hi & 63);
        let bg_lo = g3 & 0xFFFF;
        bg_bitset[bg_lo >> 6] |= 1_u64 << (bg_lo & 63);
        let (h1, h2) = bloom_pair(g3 as u64, bloom_mask);
        bloom_local[(h1 >> 6) as usize] |= 1_u64 << (h1 & 63);
        bloom_local[(h2 >> 6) as usize] |= 1_u64 << (h2 & 63);
    } else {
        if st == 1 {
            q3_state[w3] = word | (3_u64 << shift);
        }
        q3_l1[l1_idx] = g3_u32;
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn index_folded_line(
    folded: &[u8],
    line_sub: u8,
    unigram_mask: &mut [u64; 4],
    bg_bitset: &mut [u64; 1024],
    q3_ascii_state: &mut [u8],
    q3_ascii_dirty: &mut Vec<u32>,
    q3_state: &mut Vec<u64>,
    q3_dirty: &mut Vec<usize>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
    q3_l1: &mut [u32; Q3_L1_SIZE],
) {
    let flen = folded.len();
    if flen < 3 {
        if flen == 1 {
            let b0 = folded[0];
            unigram_mask[(b0 >> 6) as usize] |= 1_u64 << (b0 & 63);
        } else if flen == 2 {
            let bg = k2(folded[0], folded[1]);
            bg_bitset[bg >> 6] |= 1_u64 << (bg & 63);
        }
        return;
    }
    let line_tag = (line_sub as u32) << 24;
    let mut i = 0_usize;
    while i + 3 <= flen {
        let (b0, b1, b2) = (folded[i], folded[i + 1], folded[i + 2]);
        if (b0 | b1 | b2) < 0x80 {
            let aidx = ascii_k3_idx(b0, b1, b2);
            if unsafe { *q3_ascii_state.get_unchecked(aidx) } != 3 {
                record_q3_ascii_slow(
                    b0,
                    b1,
                    b2,
                    aidx,
                    line_tag,
                    bg_bitset,
                    q3_ascii_state,
                    q3_ascii_dirty,
                    trigrams,
                    bloom_local,
                    bloom_mask,
                );
            }
        } else {
            let g = k3(b0, b1, b2);
            let l1_idx = ((g.wrapping_mul(0x9e37_79b1)) >> Q3_L1_SHIFT) as usize;
            if unsafe { *q3_l1.get_unchecked(l1_idx) } != g {
                record_q3_slow(
                    g,
                    line_tag,
                    l1_idx,
                    bg_bitset,
                    q3_l1,
                    q3_state,
                    q3_dirty,
                    trigrams,
                    bloom_local,
                    bloom_mask,
                );
            }
        }
        i += 1;
    }
}

#[inline]
fn has_special_ascii_fold_bytes(raw: &[u8]) -> bool {
    let mut i = 0_usize;
    let len = raw.len();
    while i + 1 < len {
        let b = raw[i];
        if b >= 0xC3 {
            let n = raw[i + 1];
            match b {
                0xC3 if n == 0x9F => return true,
                0xC4 if n == 0xB0 => return true,
                0xC5 if n == 0x89 || n == 0xBF => return true,
                0xC7 if n == 0xB0 => return true,
                0xCD if n == 0xBE => return true,
                0xE1 if n == 0xBA || n == 0xBF => return true,
                0xE2 if n == 0x84 && i + 2 < len && raw[i + 2] == 0xAA => return true,
                0xEF if n == 0xAC => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn ingest_span_bytes(
    slice: &[u8],
    base_block_offset: usize,
    is_pure_ascii: &mut bool,
    has_special_fold: &mut bool,
    fold_buf: &mut Vec<u8>,
    unigram_mask: &mut [u64; 4],
    bg_bitset: &mut [u64; 1024],
    q3_ascii_state: &mut [u8],
    q3_ascii_dirty: &mut Vec<u32>,
    q3_state: &mut Vec<u64>,
    q3_dirty: &mut Vec<usize>,
    trigrams: &mut Vec<u32>,
    bloom_local: &mut [u64],
    bloom_mask: u64,
    q3_l1: &mut [u32; Q3_L1_SIZE],
) -> u32 {
    const CHUNK_TARGET: usize = 16 * 1024;
    let mut total_nl = 0_u32;
    let mut chunk_start = 0_usize;
    let len = slice.len();
    while chunk_start < len {
        let mut chunk_end = (chunk_start + CHUNK_TARGET).min(len);
        if chunk_end < len {
            if let Some(rel) = simd::memchr(&slice[chunk_end..], b'\n') {
                chunk_end += rel + 1;
            } else {
                chunk_end = len;
            }
        }
        let chunk = &slice[chunk_start..chunk_end];
        let chunk_block_base = base_block_offset + chunk_start;
        if simd::try_fold_ascii_lower_into(chunk, fold_buf) {
            let folded_all = fold_buf.as_slice();
            let base_ptr = folded_all.as_ptr() as usize;
            total_nl += simd::for_each_line(folded_all, |line| {
                let line_off = (line.as_ptr() as usize).saturating_sub(base_ptr);
                let line_sub =
                    ((chunk_block_base + line_off) >> SUB_SHIFT).min(SUB_FULL_BLOCK as usize) as u8;
                index_folded_ascii_line(
                    line,
                    line_sub,
                    unigram_mask,
                    bg_bitset,
                    q3_ascii_state,
                    q3_ascii_dirty,
                    trigrams,
                    bloom_local,
                    bloom_mask,
                );
            });
        } else {
            *is_pure_ascii = false;
            let mut pos = 0_usize;
            while pos < chunk.len() {
                let line_end = match simd::memchr(&chunk[pos..], b'\n') {
                    Some(rel) => {
                        total_nl += 1;
                        pos + rel
                    }
                    None => chunk.len(),
                };
                let mut content_end = line_end;
                if content_end > pos && chunk[content_end - 1] == b'\r' {
                    content_end -= 1;
                }
                let raw_line = &chunk[pos..content_end];
                if !raw_line.is_empty() {
                    let line_sub =
                        ((chunk_block_base + pos) >> SUB_SHIFT).min(SUB_FULL_BLOCK as usize) as u8;
                    if simd::try_fold_ascii_lower_into(raw_line, fold_buf) {
                        index_folded_ascii_line(
                            fold_buf.as_slice(),
                            line_sub,
                            unigram_mask,
                            bg_bitset,
                            q3_ascii_state,
                            q3_ascii_dirty,
                            trigrams,
                            bloom_local,
                            bloom_mask,
                        );
                    } else {
                        if !*has_special_fold && has_special_ascii_fold_bytes(raw_line) {
                            *has_special_fold = true;
                        }
                        let folded = fold_for_index(raw_line);
                        index_folded_line(
                            &folded,
                            line_sub,
                            unigram_mask,
                            bg_bitset,
                            q3_ascii_state,
                            q3_ascii_dirty,
                            q3_state,
                            q3_dirty,
                            trigrams,
                            bloom_local,
                            bloom_mask,
                            q3_l1,
                        );
                    }
                }
                pos = line_end + 1;
            }
        }
        chunk_start = chunk_end;
    }
    total_nl
}

/// Builds and atomically publishes a `PRV3HYP1` index. If the layout required
/// for searching exceeds 0.30% of source bytes, it is published without anchors.
pub fn build_and_publish_hyper(
    root: impl AsRef<Path>,
    store_dir: impl AsRef<Path>,
) -> Result<(PathBuf, HyperCapacityReport)> {
    let root = root.as_ref();
    let store_dir = store_dir.as_ref();
    fs::create_dir_all(store_dir)?;

    let files = collect_files(root)?;
    let selected_source_bytes: u64 = files.iter().map(|f| f.size).sum();

    let target_bloom_bytes = ((selected_source_bytes as u128 * 2) / 10_000) as usize;
    let bloom_bytes = target_bloom_bytes
        .next_power_of_two()
        .clamp(4096, 2 * 1024 * 1024);
    let bloom_bits = (bloom_bytes as u64) * 8;
    let bloom_bits_log2 = bloom_bits.trailing_zeros();
    let bloom_mask = bloom_bits - 1;

    let num_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(files.len().max(1));

    let mut shards: Vec<Vec<usize>> = vec![Vec::new(); num_threads];
    let mut shard_bytes = vec![0_u64; num_threads];
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_unstable_by(|&a, &b| files[b].size.cmp(&files[a].size));
    for fi in order {
        let mut best_s = 0_usize;
        for s in 1..num_threads {
            if shard_bytes[s] < shard_bytes[best_s] {
                best_s = s;
            }
        }
        shards[best_s].push(fi);
        shard_bytes[best_s] += files[fi].size;
    }

    let (built_blocks, bloom): (Vec<BuiltBlock>, Vec<u64>) = std::thread::scope(|s| {
        let files_ref = &files;
        let mut handles = Vec::with_capacity(num_threads);
        for shard in shards {
            if shard.is_empty() {
                continue;
            }
            handles.push(s.spawn(move || -> io::Result<(Vec<BuiltBlock>, Vec<u64>)> {
                let mut q3_ascii_state = vec![0_u8; Q3_ASCII_LEN];
                let mut q3_ascii_dirty = Vec::with_capacity(8192);
                let mut q3_state: Vec<u64> = Vec::new();
                let mut q3_dirty = Vec::with_capacity(4096);
                let mut bg_bitset = [0_u64; 1024];
                let mut bloom_local = vec![0_u64; bloom_bytes / 8];
                let mut q3_l1 = [Q3_L1_EMPTY; Q3_L1_SIZE];
                let mut fold_buf = Vec::<u8>::with_capacity(32 * 1024);
                let mut read_buf = Vec::<u8>::with_capacity(2 * 1024 * 1024);

                let mut blocks_out = Vec::new();
                let mut cur_spans: Vec<BlockSpan> = Vec::new();
                let mut cur_bytes = 0_u64;
                let mut cur_ascii = true;
                let mut cur_special_fold = false;
                let mut cur_uni = [0_u64; 4];
                let mut cur_bg: Vec<u16> = Vec::with_capacity(1024);
                let mut cur_q3: Vec<u32> = Vec::with_capacity(8192);

                let flush_block = |blocks_out: &mut Vec<BuiltBlock>,
                                   cur_spans: &mut Vec<BlockSpan>,
                                   cur_bytes: &mut u64,
                                   cur_ascii: &mut bool,
                                   cur_special_fold: &mut bool,
                                   cur_uni: &mut [u64; 4],
                                   cur_bg: &mut Vec<u16>,
                                   cur_q3: &mut Vec<u32>,
                                   bg_bitset: &mut [u64; 1024],
                                   q3_l1: &mut [u32; Q3_L1_SIZE],
                                   q3_ascii_state: &mut [u8],
                                   q3_ascii_dirty: &mut Vec<u32>,
                                   q3_state: &mut Vec<u64>,
                                   q3_dirty: &mut Vec<usize>| {
                    if cur_spans.is_empty() {
                        return;
                    }
                    for (w, word_ref) in bg_bitset.iter_mut().enumerate() {
                        let mut m = *word_ref;
                        if m != 0 {
                            *word_ref = 0;
                            let base = w << 6;
                            while m != 0 {
                                let bg = base + m.trailing_zeros() as usize;
                                cur_bg.push(bg as u16);
                                let b_hi = bg >> 8;
                                let b_lo = bg & 0xFF;
                                cur_uni[b_hi >> 6] |= 1_u64 << (b_hi & 63);
                                cur_uni[b_lo >> 6] |= 1_u64 << (b_lo & 63);
                                m &= m - 1;
                            }
                        }
                    }
                    for entry in cur_q3.iter_mut() {
                        let g3_u32 = *entry & 0x00FF_FFFF;
                        let is_full = if (g3_u32 & 0x0080_8080) == 0 {
                            let aidx = ascii_k3_idx(
                                (g3_u32 >> 16) as u8,
                                (g3_u32 >> 8) as u8,
                                g3_u32 as u8,
                            );
                            q3_ascii_state[aidx] == 3
                        } else if !q3_state.is_empty() {
                            let g3 = g3_u32 as usize;
                            ((q3_state[g3 >> 5] >> ((g3 & 31) << 1)) & 3) == 3
                        } else {
                            false
                        };
                        if is_full {
                            *entry = FULL_SUB_TAG | g3_u32;
                        }
                    }
                    blocks_out.push(BuiltBlock {
                        searchable_bytes: *cur_bytes,
                        is_pure_ascii: *cur_ascii,
                        has_special_fold: *cur_special_fold,
                        spans: std::mem::take(cur_spans),
                        unigram_mask: *cur_uni,
                        bigrams: std::mem::take(cur_bg),
                        trigrams: std::mem::take(cur_q3),
                    });
                    *cur_bytes = 0;
                    *cur_ascii = true;
                    *cur_special_fold = false;
                    *cur_uni = [0_u64; 4];
                    for &idx in q3_ascii_dirty.iter() {
                        q3_ascii_state[idx as usize] = 0;
                    }
                    q3_ascii_dirty.clear();
                    for &w in q3_dirty.iter() {
                        q3_state[w] = 0;
                    }
                    q3_dirty.clear();
                    q3_l1.fill(Q3_L1_EMPTY);
                };

                for file_id in shard {
                    let entry = &files_ref[file_id];
                    let full_path = root.join(&entry.rel_path);
                    let mapped_holder;
                    let doc_holder;
                    let bytes: &[u8] = if entry.kind.is_document() {
                        doc_holder =
                            hyper_doc::extract_logical_units_bytes(&full_path, entry.kind)?;
                        doc_holder.as_slice()
                    } else if entry.size < 32 * 1024 {
                        read_buf.clear();
                        let mut f = File::open(&full_path)?;
                        let cap = entry.size as usize;
                        read_buf.reserve(cap);
                        f.read_to_end(&mut read_buf)?;
                        read_buf.as_slice()
                    } else {
                        mapped_holder = MmapView::open(&full_path)?;
                        mapped_holder.as_slice()
                    };

                    let mut offset = 0_usize;
                    let mut line_no = 1_u32;
                    while offset < bytes.len() {
                        let rem = HYPER_BLOCK_TARGET_BYTES
                            .saturating_sub(cur_bytes as usize)
                            .max(64 * 1024);
                        let mut end = (offset + rem).min(bytes.len());
                        if end < bytes.len() {
                            if let Some(nl) = simd::memchr(&bytes[end..], b'\n') {
                                end += nl + 1;
                            } else {
                                end = bytes.len();
                            }
                        }
                        let span_slice = &bytes[offset..end];
                        let nl_count = ingest_span_bytes(
                            span_slice,
                            cur_bytes as usize,
                            &mut cur_ascii,
                            &mut cur_special_fold,
                            &mut fold_buf,
                            &mut cur_uni,
                            &mut bg_bitset,
                            &mut q3_ascii_state,
                            &mut q3_ascii_dirty,
                            &mut q3_state,
                            &mut q3_dirty,
                            &mut cur_q3,
                            &mut bloom_local,
                            bloom_mask,
                            &mut q3_l1,
                        );
                        let has_trailing =
                            !span_slice.is_empty() && *span_slice.last().unwrap() != b'\n';
                        let line_count = nl_count + u32::from(has_trailing);

                        cur_spans.push(BlockSpan {
                            file_id: file_id as u32,
                            start: offset as u64,
                            len: (end - offset) as u32,
                            start_line: line_no,
                            line_count,
                        });
                        cur_bytes += (end - offset) as u64;
                        line_no += nl_count;
                        offset = end;

                        if cur_bytes as usize >= HYPER_BLOCK_TARGET_BYTES {
                            flush_block(
                                &mut blocks_out,
                                &mut cur_spans,
                                &mut cur_bytes,
                                &mut cur_ascii,
                                &mut cur_special_fold,
                                &mut cur_uni,
                                &mut cur_bg,
                                &mut cur_q3,
                                &mut bg_bitset,
                                &mut q3_l1,
                                &mut q3_ascii_state,
                                &mut q3_ascii_dirty,
                                &mut q3_state,
                                &mut q3_dirty,
                            );
                        }
                    }
                }
                flush_block(
                    &mut blocks_out,
                    &mut cur_spans,
                    &mut cur_bytes,
                    &mut cur_ascii,
                    &mut cur_special_fold,
                    &mut cur_uni,
                    &mut cur_bg,
                    &mut cur_q3,
                    &mut bg_bitset,
                    &mut q3_l1,
                    &mut q3_ascii_state,
                    &mut q3_ascii_dirty,
                    &mut q3_state,
                    &mut q3_dirty,
                );
                Ok((blocks_out, bloom_local))
            }));
        }

        let mut all_blocks = Vec::new();
        let mut merged_bloom = vec![0_u64; bloom_bytes / 8];
        for h in handles {
            let (b_part, bl_part) = h.join().expect("worker panicked")?;
            all_blocks.extend(b_part);
            for (dst, &src) in merged_bloom.iter_mut().zip(bl_part.iter()) {
                *dst |= src;
            }
        }
        Ok::<_, io::Error>((all_blocks, merged_bloom))
    })?;

    let block_count = built_blocks.len();
    let words_per_bitmap = block_count.div_ceil(64).max(1);

    let mut unigram_rows = vec![0_u64; 256 * words_per_bitmap];
    let mut block_ascii_bitmap = vec![0_u64; words_per_bitmap];
    let mut block_special_fold_bitmap = vec![0_u64; words_per_bitmap];
    let mut bg_presence = [0_u64; 1024];
    let mut q3_df = vec![0_u8; 1 << 24];
    let mut observed_q3: Vec<u32> = Vec::with_capacity(65_536);

    for (bid, blk) in built_blocks.iter().enumerate() {
        let w = bid / 64;
        let bit = 1_u64 << (bid % 64);
        if blk.is_pure_ascii {
            block_ascii_bitmap[w] |= bit;
        }
        if blk.has_special_fold {
            block_special_fold_bitmap[w] |= bit;
        }
        for (chunk_idx, &mask) in blk.unigram_mask.iter().enumerate() {
            let mut m = mask;
            while m != 0 {
                let b = (chunk_idx * 64) + m.trailing_zeros() as usize;
                unigram_rows[b * words_per_bitmap + w] |= bit;
                m &= m - 1;
            }
        }
        for &bg in &blk.bigrams {
            let bg_u = bg as usize;
            bg_presence[bg_u >> 6] |= 1_u64 << (bg_u & 63);
        }
        for &entry in &blk.trigrams {
            let g3 = entry & 0x00FF_FFFF;
            let idx = g3 as usize;
            let prev = q3_df[idx];
            if prev == 0 {
                observed_q3.push(g3);
            }
            if prev <= MAX_RARE_DF {
                q3_df[idx] = prev + 1;
            }
        }
    }

    let mut bg_rank_prefix = [0_u16; 1024];
    let mut observed_bigrams = 0_usize;
    for i in 0..1024 {
        bg_rank_prefix[i] = observed_bigrams as u16;
        observed_bigrams += bg_presence[i].count_ones() as usize;
    }
    let mut bigram_rows = vec![0_u64; observed_bigrams * words_per_bitmap];
    for (bid, blk) in built_blocks.iter().enumerate() {
        let w = bid / 64;
        let bit = 1_u64 << (bid % 64);
        for &bg in &blk.bigrams {
            let bg_u = bg as usize;
            let pw = bg_u >> 6;
            let pb = bg_u & 63;
            let before = (bg_presence[pw] & ((1_u64 << pb) - 1)).count_ones() as usize;
            let row = bg_rank_prefix[pw] as usize + before;
            bigram_rows[row * words_per_bitmap + w] |= bit;
        }
    }

    let mut catalog_buf = Vec::new();
    let mut prev_path_bytes: Vec<u8> = Vec::new();
    for f in &files {
        let path_bytes = f.rel_path.to_string_lossy().into_owned().into_bytes();
        let common = prev_path_bytes
            .iter()
            .zip(path_bytes.iter())
            .take_while(|(a, b)| a == b)
            .count();
        write_varint(&mut catalog_buf, common as u64);
        write_varint(&mut catalog_buf, (path_bytes.len() - common) as u64);
        catalog_buf.extend_from_slice(&path_bytes[common..]);
        write_varint(&mut catalog_buf, f.size);
        write_varint(&mut catalog_buf, f.modified_ns as u64);
        catalog_buf.push(f.kind as u8);
        prev_path_bytes = path_bytes;
    }

    let mut block_map_buf = Vec::new();
    for &w in &block_ascii_bitmap {
        block_map_buf.extend_from_slice(&w.to_le_bytes());
    }
    for &w in &block_special_fold_bitmap {
        block_map_buf.extend_from_slice(&w.to_le_bytes());
    }
    for blk in &built_blocks {
        write_varint(&mut block_map_buf, blk.searchable_bytes);
        write_varint(&mut block_map_buf, blk.spans.len() as u64);
        for sp in &blk.spans {
            write_varint(&mut block_map_buf, sp.file_id as u64);
            write_varint(&mut block_map_buf, sp.start);
            write_varint(&mut block_map_buf, sp.len as u64);
            write_varint(&mut block_map_buf, sp.start_line as u64);
            write_varint(&mut block_map_buf, sp.line_count as u64);
        }
    }

    let align8 = |n: usize| (n + 7) & !7;
    let required_bytes = HEADER_BYTES
        + align8(catalog_buf.len())
        + align8(block_map_buf.len())
        + unigram_rows.len() * 8
        + 10_240
        + bigram_rows.len() * 8
        + bloom.len() * 8
        + CHECKSUM_BYTES;

    let anchor_target_bytes =
        ((selected_source_bytes as u128 * HYPER_ANCHOR_TARGET_NUM) / HYPER_RATIO_DEN) as usize;
    let anchor_budget = anchor_target_bytes.saturating_sub(required_bytes);

    let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); MAX_RARE_DF as usize + 1];
    for &g3 in &observed_q3 {
        let df = q3_df[g3 as usize];
        if (1..=MAX_RARE_DF).contains(&df) {
            buckets[df as usize].push(g3);
        }
    }

    let mut selected_q3: FxHashMap<u32, Vec<(u32, u8)>> = FxHashMap::default();
    let mut used_anchor_bytes = 0_usize;
    'select: for (df, bucket) in buckets.iter().enumerate().skip(1) {
        let est_cost = if df == 1 { 8 } else { 8 + 1 + df * 3 };
        for &g3 in bucket {
            if used_anchor_bytes + est_cost > anchor_budget {
                break 'select;
            }
            q3_df[g3 as usize] = 255;
            selected_q3.insert(g3, Vec::with_capacity(df));
            used_anchor_bytes += est_cost;
        }
    }

    for (bid, blk) in built_blocks.iter().enumerate() {
        let bid_u32 = bid as u32;
        for &entry in &blk.trigrams {
            let g3 = entry & 0x00FF_FFFF;
            if q3_df[g3 as usize] == 255 {
                if let Some(list) = selected_q3.get_mut(&g3) {
                    let sub = (entry >> 24) as u8;
                    list.push((bid_u32, sub));
                }
            }
        }
    }

    let mut anchor_entries: Vec<u64> = Vec::with_capacity(selected_q3.len());
    let mut postings_buf: Vec<u8> = Vec::new();
    for (g3, mut list) in selected_q3 {
        if list.is_empty() {
            continue;
        }
        list.sort_unstable_by_key(|&(b, _)| b);
        list.dedup_by_key(|&mut (b, _)| b);
        let key = pack_anchor_key(0, g3 as u64);
        if list.len() == 1 && (list[0].0 as u64) <= VALUE_MASK_23 {
            let (bid, sub) = list[0];
            anchor_entries.push(key | ((sub as u64) << 24) | INLINE_DF1_FLAG | (bid as u64));
        } else {
            let off = postings_buf.len() as u64;
            if off <= VALUE_MASK_23 && list.len() <= 255 {
                postings_buf.push(list.len() as u8);
                let mut prev = 0_u32;
                for &(b, sub) in &list {
                    write_varint(&mut postings_buf, (b - prev) as u64);
                    postings_buf.push(sub);
                    prev = b;
                }
                anchor_entries.push(key | off);
            }
        }
    }
    anchor_entries.sort_unstable();

    let mut out =
        Vec::with_capacity(required_bytes + anchor_entries.len() * 8 + postings_buf.len());
    out.resize(HEADER_BYTES, 0);

    let catalog_offset = out.len();
    out.extend_from_slice(&catalog_buf);
    out.resize(align8(out.len()), 0);

    let block_map_offset = out.len();
    out.extend_from_slice(&block_map_buf);
    out.resize(align8(out.len()), 0);

    let unigram_offset = out.len();
    for &w in &unigram_rows {
        out.extend_from_slice(&w.to_le_bytes());
    }

    let bigram_offset = out.len();
    for &w in &bg_presence {
        out.extend_from_slice(&w.to_le_bytes());
    }
    for &p in &bg_rank_prefix {
        out.extend_from_slice(&p.to_le_bytes());
    }
    for &w in &bigram_rows {
        out.extend_from_slice(&w.to_le_bytes());
    }

    let bloom_offset = out.len();
    for &w in &bloom {
        out.extend_from_slice(&w.to_le_bytes());
    }

    let anchor_offset = out.len();
    for &e in &anchor_entries {
        out.extend_from_slice(&e.to_le_bytes());
    }

    let postings_offset = out.len();
    out.extend_from_slice(&postings_buf);

    out[0..8].copy_from_slice(HYPER_INDEX_MAGIC);
    out[8..12].copy_from_slice(&HYPER_INDEX_VERSION.to_le_bytes());
    out[12..16].copy_from_slice(&HYPER_SEMANTIC_ID.to_le_bytes());
    out[16..24].copy_from_slice(&selected_source_bytes.to_le_bytes());
    out[24..28].copy_from_slice(&(block_count as u32).to_le_bytes());
    out[28..32].copy_from_slice(&(files.len() as u32).to_le_bytes());
    out[32..36].copy_from_slice(&(words_per_bitmap as u32).to_le_bytes());
    out[36..40].copy_from_slice(&(observed_bigrams as u32).to_le_bytes());
    out[40..44].copy_from_slice(&bloom_bits_log2.to_le_bytes());
    out[44..48].copy_from_slice(&(anchor_entries.len() as u32).to_le_bytes());
    out[48..52].copy_from_slice(&(catalog_offset as u32).to_le_bytes());
    out[52..56].copy_from_slice(&(block_map_offset as u32).to_le_bytes());
    out[56..60].copy_from_slice(&(unigram_offset as u32).to_le_bytes());
    out[60..64].copy_from_slice(&(bigram_offset as u32).to_le_bytes());
    out[64..68].copy_from_slice(&(bloom_offset as u32).to_le_bytes());
    out[68..72].copy_from_slice(&(anchor_offset as u32).to_le_bytes());
    out[72..76].copy_from_slice(&(postings_offset as u32).to_le_bytes());
    let crc = crc64_ecma(&out[HEADER_BYTES..]) ^ crc64_ecma(&out[..72]);
    out.extend_from_slice(&crc.to_le_bytes());

    let total_index_bytes = out.len() as u64;
    let hard_limit_bytes =
        (u128::from(selected_source_bytes) * HYPER_HARD_LIMIT_NUM / HYPER_RATIO_DEN) as u64;
    if total_index_bytes > hard_limit_bytes.max(required_bytes as u64) {
        return Err(HyperError::CapacityExceeded(ratio(
            total_index_bytes,
            selected_source_bytes,
        )));
    }

    let tmp_path = store_dir.join("hyper.prv3.tmp");
    let final_path = store_dir.join("hyper.prv3");
    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&out)?;
        f.sync_data()?;
    }
    fs::rename(&tmp_path, &final_path)?;

    let report = HyperCapacityReport {
        selected_source_bytes,
        total_index_bytes,
        block_count,
        file_count: files.len(),
        observed_bigrams,
        bloom_bytes,
        anchor_count: anchor_entries.len(),
        anchor_section_bytes: anchor_entries.len() * 8 + postings_buf.len(),
        catalog_and_map_bytes: catalog_buf.len() + block_map_buf.len(),
    };
    Ok((final_path, report))
}

// ---------------------------------------------------------------------------
// Zero-Copy Mmap Loader, Delta Overlay Mutations & Parallel SIMD Search
// ---------------------------------------------------------------------------

#[inline]
fn compute_span_sub_window(span_bytes: &[u8], blk_off: usize, sub: u8) -> Option<(usize, usize)> {
    if sub == SUB_FULL_BLOCK {
        return Some((0, span_bytes.len()));
    }
    let sub_lo = (sub as usize) << SUB_SHIFT;
    let sub_hi = ((sub as usize) + 1) << SUB_SHIFT;
    let span_end = blk_off + span_bytes.len();
    if span_end <= sub_lo || blk_off >= sub_hi {
        return None;
    }
    let rel_lo = sub_lo.saturating_sub(blk_off);
    let rel_hi = sub_hi.saturating_sub(blk_off).min(span_bytes.len());
    let win_start = if rel_lo == 0 {
        0
    } else {
        match simd::memrchr(&span_bytes[..rel_lo], b'\n') {
            Some(nl) => nl + 1,
            None => 0,
        }
    };
    let win_end = if rel_hi >= span_bytes.len() {
        span_bytes.len()
    } else {
        match simd::memchr(&span_bytes[rel_hi..], b'\n') {
            Some(nl) => rel_hi + nl + 1,
            None => span_bytes.len(),
        }
    };
    Some((win_start, win_end))
}

#[inline]
fn base_line_at_offset(
    span_bytes: &[u8],
    sp_start_line: u32,
    sp_line_count: u32,
    win_start: usize,
) -> u32 {
    if win_start == 0 {
        return sp_start_line;
    }
    if win_start <= span_bytes.len() / 2 {
        sp_start_line + simd::count_byte(&span_bytes[..win_start], b'\n') as u32
    } else {
        let has_trailing =
            u32::from(!span_bytes.is_empty() && *span_bytes.last().unwrap() != b'\n');
        let total_nl = sp_line_count.saturating_sub(has_trailing);
        let nl_after = simd::count_byte(&span_bytes[win_start..], b'\n') as u32;
        sp_start_line + total_nl.saturating_sub(nl_after)
    }
}

impl HyperIndex {
    pub fn open(root: impl AsRef<Path>, index_path: impl AsRef<Path>) -> Result<Self> {
        // A retained Windows file mapping prevents replacing an existing index on reload.
        #[cfg(windows)]
        let mmap = fs::read(index_path.as_ref())?;
        #[cfg(not(windows))]
        let mmap = MmapView::open(index_path.as_ref())?;
        let data = mmap.as_slice();
        if data.len() < HEADER_BYTES + 8 {
            return Err(HyperError::InvalidFormat("file too short"));
        }
        if &data[0..8] != HYPER_INDEX_MAGIC {
            return Err(HyperError::InvalidFormat("bad magic"));
        }
        if read_u32_le(data, 8) != HYPER_INDEX_VERSION || read_u32_le(data, 12) != HYPER_SEMANTIC_ID
        {
            return Err(HyperError::InvalidFormat("version/semantic mismatch"));
        }

        let body_end = data.len() - 8;
        let expected_crc = read_u64_le(data, body_end);
        let actual_crc = crc64_ecma(&data[HEADER_BYTES..body_end]) ^ crc64_ecma(&data[..72]);
        if actual_crc != expected_crc {
            return Err(HyperError::ChecksumMismatch);
        }

        let selected_source_bytes = read_u64_le(data, 16);
        let block_count = read_u32_le(data, 24) as usize;
        let file_count = read_u32_le(data, 28) as usize;
        let words_per_bitmap = read_u32_le(data, 32) as usize;
        let bloom_bits_log2 = read_u32_le(data, 40);
        let anchor_count = read_u32_le(data, 44) as usize;
        let catalog_offset = read_u32_le(data, 48) as usize;
        let block_map_offset = read_u32_le(data, 52) as usize;
        let unigram_offset = read_u32_le(data, 56) as usize;
        let bigram_offset = read_u32_le(data, 60) as usize;
        let bloom_offset = read_u32_le(data, 64) as usize;
        let anchor_offset = read_u32_le(data, 68) as usize;
        let postings_offset = read_u32_le(data, 72) as usize;

        let mut cursor = catalog_offset;
        let mut files = Vec::with_capacity(file_count);
        let mut path_to_id = HashMap::with_capacity(file_count);
        let mut prev_path = Vec::<u8>::new();
        for fid in 0..file_count {
            let common = read_varint(data, &mut cursor)? as usize;
            let suffix_len = read_varint(data, &mut cursor)? as usize;
            let mut path_bytes = Vec::with_capacity(common + suffix_len);
            path_bytes.extend_from_slice(&prev_path[..common]);
            path_bytes.extend_from_slice(&data[cursor..cursor + suffix_len]);
            cursor += suffix_len;
            let size = read_varint(data, &mut cursor)?;
            let modified_ns = read_varint(data, &mut cursor)? as u128;
            if cursor >= data.len() {
                return Err(HyperError::InvalidFormat("truncated file kind"));
            }
            let kind = DocKind::from_u8(data[cursor]);
            cursor += 1;
            let rel_path = PathBuf::from(String::from_utf8_lossy(&path_bytes).into_owned());
            path_to_id.insert(rel_path.clone(), fid as u32);
            files.push(FileEntry {
                rel_path,
                size,
                modified_ns,
                kind,
            });
            prev_path = path_bytes;
        }

        cursor = block_map_offset;
        let mut ascii_words = Vec::with_capacity(words_per_bitmap);
        for _ in 0..words_per_bitmap {
            ascii_words.push(read_u64_le(data, cursor));
            cursor += 8;
        }
        let mut special_fold_words = Vec::with_capacity(words_per_bitmap);
        for _ in 0..words_per_bitmap {
            special_fold_words.push(read_u64_le(data, cursor));
            cursor += 8;
        }
        let mut blocks = Vec::with_capacity(block_count);
        for bid in 0..block_count {
            let searchable_bytes = read_varint(data, &mut cursor)?;
            let span_count = read_varint(data, &mut cursor)? as usize;
            let mut spans = Vec::with_capacity(span_count);
            for _ in 0..span_count {
                let file_id = read_varint(data, &mut cursor)? as u32;
                let start = read_varint(data, &mut cursor)?;
                let len = read_varint(data, &mut cursor)? as u32;
                let start_line = read_varint(data, &mut cursor)? as u32;
                let line_count = read_varint(data, &mut cursor)? as u32;
                spans.push(BlockSpan {
                    file_id,
                    start,
                    len,
                    start_line,
                    line_count,
                });
            }
            let is_pure_ascii = ((ascii_words[bid / 64] >> (bid % 64)) & 1) != 0;
            let has_special_fold = ((special_fold_words[bid / 64] >> (bid % 64)) & 1) != 0;
            blocks.push(BlockMeta {
                searchable_bytes,
                is_pure_ascii,
                has_special_fold,
                spans,
            });
        }

        let overlay = HyperOverlay {
            generation: 0,
            next_delta_file_id: file_count as u32,
            tombstones: FxHashSet::default(),
            path_overrides: FxHashMap::default(),
            upserts: FxHashMap::default(),
            path_to_id,
        };

        Ok(Self {
            root: root.as_ref().to_path_buf(),
            mmap,
            selected_source_bytes,
            block_count,
            words_per_bitmap,
            bloom_bits_mask: (1_u64 << bloom_bits_log2) - 1,
            anchor_count,
            unigram_offset,
            bigram_offset,
            bloom_offset,
            anchor_offset,
            postings_offset,
            files,
            blocks,
            #[cfg(not(windows))]
            base_mmaps: (0..file_count).map(|_| OnceLock::new()).collect(),
            #[cfg(not(windows))]
            mmap_pool: Mutex::new(MmapPool::default()),
            doc_cache: Mutex::new(DocVerifyCache::default()),
            overlay: RwLock::new(overlay),
            pool: OnceLock::new(),
            avail_threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
        })
    }

    pub fn selected_source_bytes(&self) -> u64 {
        self.selected_source_bytes
    }

    pub fn total_index_bytes(&self) -> u64 {
        self.mmap.as_slice().len() as u64
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn overlay_generation(&self) -> u64 {
        self.overlay.read().unwrap().generation
    }

    pub fn active_file_count(&self) -> usize {
        let ov = self.overlay.read().unwrap();
        ov.path_to_id.len()
    }

    pub fn delta_change_count(&self) -> usize {
        let ov = self.overlay.read().unwrap();
        ov.tombstones.len() + ov.upserts.len() + ov.path_overrides.len()
    }

    /// Returns metadata for an active `file_id`, accounting for delta upserts, renames, and tombstones.
    pub fn file_info(&self, file_id: u32) -> Option<HyperFileInfo> {
        let ov = self.overlay.read().unwrap();
        if let Some(up) = ov.upserts.get(&file_id) {
            return Some(HyperFileInfo {
                file_id,
                rel_path: up.rel_path.clone(),
                size: up.size,
                modified_ns: up.modified_ns,
                kind: up.kind,
            });
        }
        if ov.tombstones.contains(&file_id) {
            return None;
        }
        let base = self.files.get(file_id as usize)?;
        let rel_path = ov
            .path_overrides
            .get(&file_id)
            .cloned()
            .unwrap_or_else(|| base.rel_path.clone());
        Some(HyperFileInfo {
            file_id,
            rel_path,
            size: base.size,
            modified_ns: base.modified_ns,
            kind: base.kind,
        })
    }

    /// Fast filename / full-path search across base + live delta overlay.
    pub fn search_filenames(
        &self,
        file_query: &str,
        full_path: bool,
        case_sensitive: bool,
        max_files: usize,
    ) -> Vec<HyperFileInfo> {
        let max_files = max_files.max(1);
        let q_norm_str = if full_path && file_query.contains('\\') {
            file_query.replace('\\', "/")
        } else {
            file_query.to_owned()
        };
        let normalized_q = normalize_str(&q_norm_str, case_sensitive);
        let qbytes = normalized_q.bytes();
        let q_ascii = simd::is_all_ascii(qbytes);

        let ov = self.overlay.read().unwrap();
        let mut results = Vec::with_capacity(max_files.min(64));

        let matches_path = |rel: &Path| -> bool {
            if qbytes.is_empty() {
                return true;
            }
            let target_opt = if full_path {
                rel.to_str()
            } else {
                rel.file_name().and_then(|n| n.to_str())
            };
            let Some(raw_text) = target_opt else {
                return false;
            };
            let normalized_text;
            let hay_bytes: &[u8] = if full_path && raw_text.contains('\\') {
                normalized_text = raw_text.replace('\\', "/");
                normalized_text.as_bytes()
            } else {
                raw_text.as_bytes()
            };
            if q_ascii && simd::is_all_ascii(hay_bytes) {
                if case_sensitive {
                    simd::memmem_cs(hay_bytes, qbytes).is_some()
                } else {
                    simd::memmem_ascii_ci(hay_bytes, qbytes).is_some()
                }
            } else {
                let norm = normalize_utf8(hay_bytes, case_sensitive);
                let hay = norm.as_ref().map(|n| n.bytes()).unwrap_or(hay_bytes);
                hay.len() >= qbytes.len() && hay.windows(qbytes.len()).any(|w| w == qbytes)
            }
        };

        for up in ov.upserts.values() {
            if matches_path(&up.rel_path) {
                results.push(HyperFileInfo {
                    file_id: up.file_id,
                    rel_path: up.rel_path.clone(),
                    size: up.size,
                    modified_ns: up.modified_ns,
                    kind: up.kind,
                });
                if results.len() >= max_files {
                    return results;
                }
            }
        }

        for (fid, base) in self.files.iter().enumerate() {
            let fid = fid as u32;
            if ov.tombstones.contains(&fid) {
                continue;
            }
            let rel = ov.path_overrides.get(&fid).unwrap_or(&base.rel_path);
            if matches_path(rel) {
                results.push(HyperFileInfo {
                    file_id: fid,
                    rel_path: rel.clone(),
                    size: base.size,
                    modified_ns: base.modified_ns,
                    kind: base.kind,
                });
                if results.len() >= max_files {
                    break;
                }
            }
        }
        results
    }

    /// Extracts a single 1-indexed line/logical unit for GUI preview using DocVerifyCache or MmapPool.
    pub fn preview_line(&self, file_id: u32, line_number: u32) -> Result<String> {
        let info = self.file_info(file_id).ok_or_else(|| {
            HyperError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "file deleted or missing",
            ))
        })?;
        if info.kind.is_document() {
            let doc = self.get_doc_bytes_at(file_id, &info.rel_path, info.kind)?;
            Ok(extract_line_at(doc.as_slice(), line_number, 1))
        } else {
            let mmap = self.get_plain_mmap_at(file_id, &info.rel_path)?;
            Ok(extract_line_at(mmap.as_slice(), line_number, 1))
        }
    }

    /// Resolves the current relative path for a `file_id` (accounting for renames and delta upserts).
    pub fn resolve_path(&self, file_id: u32) -> Option<PathBuf> {
        let ov = self.overlay.read().unwrap();
        if let Some(up) = ov.upserts.get(&file_id) {
            return Some(up.rel_path.clone());
        }
        if let Some(p) = ov.path_overrides.get(&file_id) {
            return Some(p.clone());
        }
        self.files.get(file_id as usize).map(|f| f.rel_path.clone())
    }

    // --- Live Delta Overlay Mutations (Zero Base Rebuild!) ---

    pub fn apply_create(&self, rel_path: impl AsRef<Path>) -> Result<u32> {
        let rel = rel_path.as_ref().to_path_buf();
        let kind = DocKind::from_path(&rel);
        let new_id = {
            let mut ov = self.overlay.write().unwrap();
            if let Some(old_id) = ov.path_to_id.remove(&rel) {
                if (old_id as usize) < self.files.len() {
                    ov.tombstones.insert(old_id);
                    ov.path_overrides.remove(&old_id);
                } else {
                    ov.upserts.remove(&old_id);
                }
                self.invalidate_caches(old_id);
            }
            let id = ov.next_delta_file_id;
            ov.next_delta_file_id += 1;
            id
        };
        let (entry, doc_arc) = build_delta_entry(&self.root, new_id, rel.clone(), kind)?;
        if let Some(arc) = doc_arc {
            self.doc_cache.lock().unwrap().insert(new_id, arc);
        }
        let mut ov = self.overlay.write().unwrap();
        ov.path_to_id.insert(rel, new_id);
        ov.upserts.insert(new_id, entry);
        ov.generation += 1;
        Ok(new_id)
    }

    pub fn apply_modify(&self, rel_path: impl AsRef<Path>) -> Result<u32> {
        self.apply_create(rel_path)
    }

    /// Path-only rename/move: reuses base content index with ZERO re-indexing!
    pub fn apply_rename(
        &self,
        old_rel_path: impl AsRef<Path>,
        new_rel_path: impl AsRef<Path>,
    ) -> Result<bool> {
        let old_rel = old_rel_path.as_ref().to_path_buf();
        let new_rel = new_rel_path.as_ref().to_path_buf();
        let mut ov = self.overlay.write().unwrap();
        let Some(fid) = ov.path_to_id.remove(&old_rel) else {
            return Ok(false);
        };
        if let Some(replaced) = ov.path_to_id.remove(&new_rel) {
            if (replaced as usize) < self.files.len() {
                ov.tombstones.insert(replaced);
                ov.path_overrides.remove(&replaced);
            } else {
                ov.upserts.remove(&replaced);
            }
            self.invalidate_caches(replaced);
        }
        if (fid as usize) < self.files.len() {
            ov.path_overrides.insert(fid, new_rel.clone());
        } else if let Some(up) = ov.upserts.get_mut(&fid) {
            up.rel_path = new_rel.clone();
        }
        ov.path_to_id.insert(new_rel, fid);
        ov.generation += 1;
        drop(ov);
        self.invalidate_caches(fid);
        Ok(true)
    }

    pub fn apply_delete(&self, rel_path: impl AsRef<Path>) -> bool {
        let rel = rel_path.as_ref().to_path_buf();
        let mut ov = self.overlay.write().unwrap();
        let Some(fid) = ov.path_to_id.remove(&rel) else {
            return false;
        };
        if (fid as usize) < self.files.len() {
            ov.tombstones.insert(fid);
            ov.path_overrides.remove(&fid);
        } else {
            ov.upserts.remove(&fid);
        }
        ov.generation += 1;
        drop(ov);
        self.invalidate_caches(fid);
        true
    }

    /// Reconciles the root directory against base+overlay and applies creates/modifies/deletes.
    pub fn reconcile_dir(&self) -> Result<ReconcileStats> {
        let live_files = collect_files(&self.root)?;
        let mut live_map: HashMap<PathBuf, (u64, u128)> = HashMap::with_capacity(live_files.len());
        for f in &live_files {
            live_map.insert(f.rel_path.clone(), (f.size, f.modified_ns));
        }

        let (to_delete, to_create_or_mod) = {
            let ov = self.overlay.read().unwrap();
            let mut dels = Vec::new();
            for path in ov.path_to_id.keys() {
                if !live_map.contains_key(path) {
                    dels.push(path.clone());
                }
            }
            let mut mods = Vec::new();
            for (path, &(sz, mt)) in &live_map {
                match ov.path_to_id.get(path) {
                    None => mods.push((path.clone(), true)), // created
                    Some(&fid) => {
                        let (cur_sz, cur_mt) = if let Some(up) = ov.upserts.get(&fid) {
                            (up.size, up.modified_ns)
                        } else {
                            let base = &self.files[fid as usize];
                            (base.size, base.modified_ns)
                        };
                        if cur_sz != sz || cur_mt != mt {
                            mods.push((path.clone(), false)); // modified
                        }
                    }
                }
            }
            (dels, mods)
        };

        let mut stats = ReconcileStats::default();
        for p in to_delete {
            if self.apply_delete(&p) {
                stats.deleted += 1;
            }
        }
        for (p, is_create) in to_create_or_mod {
            self.apply_create(&p)?;
            if is_create {
                stats.created += 1;
            } else {
                stats.modified += 1;
            }
        }
        Ok(stats)
    }

    /// Persists the current delta overlay atomically to `<store_dir>/hyper.prv3del` (`PRV3DEL1`).
    pub fn save_delta(&self, store_dir: impl AsRef<Path>) -> Result<(PathBuf, usize)> {
        let ov = self.overlay.read().unwrap();
        let mut out = Vec::with_capacity(1024);
        out.extend_from_slice(HYPER_DELTA_MAGIC);
        out.extend_from_slice(&1_u32.to_le_bytes());
        out.extend_from_slice(&ov.generation.to_le_bytes());
        out.extend_from_slice(&ov.next_delta_file_id.to_le_bytes());

        write_varint(&mut out, ov.tombstones.len() as u64);
        for &tid in &ov.tombstones {
            write_varint(&mut out, tid as u64);
        }

        write_varint(&mut out, ov.path_overrides.len() as u64);
        for (&fid, path) in &ov.path_overrides {
            write_varint(&mut out, fid as u64);
            let pb = path.to_string_lossy().into_owned().into_bytes();
            write_varint(&mut out, pb.len() as u64);
            out.extend_from_slice(&pb);
        }

        write_varint(&mut out, ov.upserts.len() as u64);
        for up in ov.upserts.values() {
            write_varint(&mut out, up.file_id as u64);
            let pb = up.rel_path.to_string_lossy().into_owned().into_bytes();
            write_varint(&mut out, pb.len() as u64);
            out.extend_from_slice(&pb);
            out.push(up.kind as u8);
            out.push(u8::from(up.is_pure_ascii));
            write_varint(&mut out, up.size);
            write_varint(&mut out, up.modified_ns as u64);
            for &w in &up.unigram_mask {
                out.extend_from_slice(&w.to_le_bytes());
            }
            for &w in &up.bigram_bloom {
                out.extend_from_slice(&w.to_le_bytes());
            }
        }

        let crc = crc64_ecma(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        let len = out.len();

        let store_dir = store_dir.as_ref();
        fs::create_dir_all(store_dir)?;
        let tmp = store_dir.join("hyper.prv3del.tmp");
        let final_path = store_dir.join("hyper.prv3del");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&out)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &final_path)?;
        Ok((final_path, len))
    }

    /// Loads a persisted `PRV3DEL1` delta overlay file into this `HyperIndex`.
    pub fn load_delta(&self, delta_path: impl AsRef<Path>) -> Result<()> {
        let data = fs::read(delta_path.as_ref())?;
        if data.len() < 32 || &data[0..8] != HYPER_DELTA_MAGIC {
            return Err(HyperError::InvalidFormat("bad PRV3DEL1 magic"));
        }
        let body_end = data.len() - 8;
        if crc64_ecma(&data[..body_end]) != read_u64_le(&data, body_end) {
            return Err(HyperError::ChecksumMismatch);
        }
        let generation = read_u64_le(&data, 12);
        let next_delta_file_id = read_u32_le(&data, 20);
        let mut cursor = 24;

        let mut tombstones = FxHashSet::default();
        let t_len = read_varint(&data, &mut cursor)? as usize;
        for _ in 0..t_len {
            tombstones.insert(read_varint(&data, &mut cursor)? as u32);
        }

        let mut path_overrides = FxHashMap::default();
        let o_len = read_varint(&data, &mut cursor)? as usize;
        for _ in 0..o_len {
            let fid = read_varint(&data, &mut cursor)? as u32;
            let plen = read_varint(&data, &mut cursor)? as usize;
            let p =
                PathBuf::from(String::from_utf8_lossy(&data[cursor..cursor + plen]).into_owned());
            cursor += plen;
            path_overrides.insert(fid, p);
        }

        let mut upserts = FxHashMap::default();
        let u_len = read_varint(&data, &mut cursor)? as usize;
        for _ in 0..u_len {
            let file_id = read_varint(&data, &mut cursor)? as u32;
            let plen = read_varint(&data, &mut cursor)? as usize;
            let rel_path =
                PathBuf::from(String::from_utf8_lossy(&data[cursor..cursor + plen]).into_owned());
            cursor += plen;
            let kind = DocKind::from_u8(data[cursor]);
            let is_pure_ascii = data[cursor + 1] != 0;
            cursor += 2;
            let size = read_varint(&data, &mut cursor)?;
            let modified_ns = read_varint(&data, &mut cursor)? as u128;
            let mut unigram_mask = [0_u64; 4];
            for slot in &mut unigram_mask {
                *slot = read_u64_le(&data, cursor);
                cursor += 8;
            }
            let mut bigram_bloom = [0_u64; 4];
            for slot in &mut bigram_bloom {
                *slot = read_u64_le(&data, cursor);
                cursor += 8;
            }
            upserts.insert(
                file_id,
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
            );
        }

        let mut path_to_id = HashMap::with_capacity(self.files.len() + upserts.len());
        for (fid, f) in self.files.iter().enumerate() {
            let fid_u32 = fid as u32;
            if tombstones.contains(&fid_u32) {
                continue;
            }
            let p = path_overrides
                .get(&fid_u32)
                .cloned()
                .unwrap_or_else(|| f.rel_path.clone());
            path_to_id.insert(p, fid_u32);
        }
        for up in upserts.values() {
            path_to_id.insert(up.rel_path.clone(), up.file_id);
        }

        let mut ov = self.overlay.write().unwrap();
        *ov = HyperOverlay {
            generation,
            next_delta_file_id,
            tombstones,
            path_overrides,
            upserts,
            path_to_id,
        };
        Ok(())
    }

    fn invalidate_caches(&self, file_id: u32) {
        #[cfg(not(windows))]
        if let Ok(mut pool) = self.mmap_pool.lock() {
            pool.invalidate(file_id);
        }
        if let Ok(mut cache) = self.doc_cache.lock() {
            cache.invalidate(file_id);
        }
    }

    #[inline]
    #[cfg(not(windows))]
    fn get_plain_mmap_base(&self, file_id: u32, rel_path: &Path) -> Result<Arc<MmapView>> {
        let slot = &self.base_mmaps[file_id as usize];
        if let Some(view) = slot.get() {
            return Ok(Arc::clone(view));
        }
        let full = self.root.join(rel_path);
        let view = MmapView::open(&full)?;
        let _ = slot.set(Arc::new(view));
        Ok(Arc::clone(slot.get().expect("OnceLock initialized")))
    }

    #[cfg(windows)]
    fn get_plain_mmap_base(&self, file_id: u32, rel_path: &Path) -> Result<Arc<MmapView>> {
        self.get_plain_mmap_at(file_id, rel_path)
    }

    #[cfg(windows)]
    fn get_plain_mmap_at(&self, _file_id: u32, rel_path: &Path) -> Result<Arc<MmapView>> {
        // Unmap after verification so editors can overwrite a source between searches.
        Ok(Arc::new(MmapView::open(&self.root.join(rel_path))?))
    }

    #[cfg(not(windows))]
    #[inline]
    fn get_plain_mmap_at(&self, file_id: u32, rel_path: &Path) -> Result<Arc<MmapView>> {
        if let Ok(pool) = self.mmap_pool.lock() {
            if let Some(hit) = pool.get(file_id) {
                return Ok(hit);
            }
        }
        let full = self.root.join(rel_path);
        let view = Arc::new(MmapView::open(&full)?);
        if let Ok(mut pool) = self.mmap_pool.lock() {
            pool.insert(file_id, Arc::clone(&view));
        }
        Ok(view)
    }

    #[inline]
    fn get_doc_bytes_at(
        &self,
        file_id: u32,
        rel_path: &Path,
        kind: DocKind,
    ) -> Result<Arc<Vec<u8>>> {
        if let Ok(cache) = self.doc_cache.lock() {
            if let Some(hit) = cache.get(file_id) {
                return Ok(hit);
            }
        }
        let full = self.root.join(rel_path);
        let extracted = Arc::new(hyper_doc::extract_logical_units_bytes(&full, kind)?);
        if let Ok(mut cache) = self.doc_cache.lock() {
            cache.insert(file_id, Arc::clone(&extracted));
        }
        Ok(extracted)
    }

    #[inline]
    fn bloom_contains(&self, tagged: u64) -> bool {
        let data = self.mmap.as_slice();
        let (h1, h2) = bloom_pair(tagged, self.bloom_bits_mask);
        let w1 = read_u64_le(data, self.bloom_offset + ((h1 >> 6) as usize) * 8);
        if ((w1 >> (h1 & 63)) & 1) == 0 {
            return false;
        }
        let w2 = read_u64_le(data, self.bloom_offset + ((h2 >> 6) as usize) * 8);
        ((w2 >> (h2 & 63)) & 1) != 0
    }

    #[inline]
    fn lookup_bigram_row(&self, bg: usize) -> Option<usize> {
        let data = self.mmap.as_slice();
        let pw = bg >> 6;
        let pb = bg & 63;
        let mask_word = read_u64_le(data, self.bigram_offset + pw * 8);
        if ((mask_word >> pb) & 1) == 0 {
            return None;
        }
        let prefix = read_u16_le(data, self.bigram_offset + 8192 + pw * 2) as usize;
        let before = (mask_word & ((1_u64 << pb) - 1)).count_ones() as usize;
        Some(prefix + before)
    }

    #[inline]
    fn lookup_anchor(&self, kind: u64, gram: u64) -> Option<u64> {
        if self.anchor_count == 0 {
            return None;
        }
        let data = self.mmap.as_slice();
        let target = pack_anchor_key(kind, gram);
        let mut lo = 0_usize;
        let mut hi = self.anchor_count;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let entry = read_u64_le(data, self.anchor_offset + mid * 8);
            let k = anchor_key_of(entry);
            if k < target {
                lo = mid + 1;
            } else if k > target {
                hi = mid;
            } else {
                return Some(entry);
            }
        }
        None
    }

    fn decode_anchor_blocks(&self, entry: u64, out: &mut Vec<(usize, u8)>) {
        out.clear();
        if (entry & INLINE_DF1_FLAG) != 0 {
            let bid = (entry & VALUE_MASK_23) as usize;
            let sub = ((entry >> 24) & 0xFF) as u8;
            out.push((bid, sub));
            return;
        }
        let data = self.mmap.as_slice();
        let mut cursor = self.postings_offset + (entry & VALUE_MASK_23) as usize;
        let count = data[cursor] as usize;
        cursor += 1;
        let mut prev = 0_usize;
        for _ in 0..count {
            if let Ok(delta) = read_varint(data, &mut cursor) {
                prev += delta as usize;
                let sub = data[cursor];
                cursor += 1;
                out.push((prev, sub));
            }
        }
    }

    fn filter_candidates(
        &self,
        folded: &[u8],
    ) -> (Vec<(usize, u8)>, bool, Option<usize>, Option<u8>) {
        if folded.is_empty() || self.block_count == 0 {
            return (Vec::new(), false, None, None);
        }
        let data = self.mmap.as_slice();

        if folded.len() >= 3 {
            for w in folded.windows(3) {
                let g3 = k3(w[0], w[1], w[2]) as u64;
                if !self.bloom_contains(g3) {
                    return (Vec::new(), true, None, None);
                }
            }
        }

        let mut best_entry: Option<(u64, usize, u8)> = None;
        if folded.len() >= 3 {
            for w in folded.windows(3) {
                if let Some(entry) = self.lookup_anchor(0, k3(w[0], w[1], w[2]) as u64) {
                    let (df, has_sub) = if (entry & INLINE_DF1_FLAG) != 0 {
                        (1, ((entry >> 24) & 0xFF) as u8 != SUB_FULL_BLOCK)
                    } else {
                        (
                            data[self.postings_offset + (entry & VALUE_MASK_23) as usize] as usize,
                            false,
                        )
                    };
                    let replace = match best_entry {
                        None => true,
                        Some((prev_e, prev_df, _)) => {
                            df < prev_df
                                || (df == 1
                                    && prev_df == 1
                                    && has_sub
                                    && ((prev_e >> 24) & 0xFF) as u8 == SUB_FULL_BLOCK)
                        }
                    };
                    if replace {
                        best_entry = Some((entry, df, 3));
                        if df == 1 && has_sub {
                            break;
                        }
                    }
                }
            }
        }

        if let Some((entry, df, width)) = best_entry {
            let mut candidates = Vec::with_capacity(df);
            self.decode_anchor_blocks(entry, &mut candidates);
            let rows_base = self.bigram_offset + 10_240;
            for w in folded.windows(2) {
                let Some(row) = self.lookup_bigram_row(k2(w[0], w[1])) else {
                    return (Vec::new(), true, Some(df), Some(width));
                };
                let row_off = rows_base + row * self.words_per_bitmap * 8;
                candidates.retain(|&(bid, _)| {
                    let word = read_u64_le(data, row_off + (bid / 64) * 8);
                    ((word >> (bid % 64)) & 1) != 0
                });
                if candidates.is_empty() {
                    return (candidates, false, Some(df), Some(width));
                }
            }
            return (candidates, false, Some(df), Some(width));
        }

        let mut stack_bm = [!0_u64; 64];
        let mut heap_bm = Vec::new();
        let bitmap: &mut [u64] = if self.words_per_bitmap <= 64 {
            &mut stack_bm[..self.words_per_bitmap]
        } else {
            heap_bm.resize(self.words_per_bitmap, !0_u64);
            heap_bm.as_mut_slice()
        };
        let tail_bits = self.block_count % 64;
        if tail_bits != 0 {
            let last = self.words_per_bitmap - 1;
            bitmap[last] = (1_u64 << tail_bits) - 1;
        }
        if folded.len() == 1 {
            let row_off = self.unigram_offset + (folded[0] as usize) * self.words_per_bitmap * 8;
            for (wi, slot) in bitmap.iter_mut().enumerate() {
                *slot &= read_u64_le(data, row_off + wi * 8);
            }
        } else {
            let rows_base = self.bigram_offset + 10_240;
            for w in folded.windows(2) {
                let Some(row) = self.lookup_bigram_row(k2(w[0], w[1])) else {
                    return (Vec::new(), true, None, None);
                };
                let row_off = rows_base + row * self.words_per_bitmap * 8;
                let mut any = 0_u64;
                for (wi, slot) in bitmap.iter_mut().enumerate() {
                    *slot &= read_u64_le(data, row_off + wi * 8);
                    any |= *slot;
                }
                if any == 0 {
                    return (Vec::new(), false, None, None);
                }
            }
        }

        let mut candidates = Vec::new();
        for (wi, &word) in bitmap.iter().enumerate() {
            let mut m = word;
            while m != 0 {
                let bid = wi * 64 + m.trailing_zeros() as usize;
                if bid < self.block_count {
                    candidates.push((bid, SUB_FULL_BLOCK));
                }
                m &= m - 1;
            }
        }
        (candidates, false, None, None)
    }

    #[inline]
    fn collect_ascii_fold_triggers(
        query_bytes: &[u8],
        case_sensitive: bool,
        out: &mut [&'static [u8]; 10],
    ) -> usize {
        let mut n = 0_usize;
        let mut has_s = false;
        let mut has_i = false;
        let mut has_n = false;
        let mut has_j = false;
        let mut has_semi = false;
        let mut has_e1ba = false;
        let mut has_tick = false;
        let mut has_k = false;
        let mut has_lig = false;

        if case_sensitive {
            for &b in query_bytes {
                match b {
                    b';' => has_semi = true,
                    b'`' => has_tick = true,
                    b'K' => has_k = true,
                    _ => {}
                }
            }
        } else {
            for &b in query_bytes {
                match b {
                    b's' => {
                        has_s = true;
                        has_e1ba = true;
                        has_lig = true;
                    }
                    b'i' => {
                        has_i = true;
                        has_lig = true;
                    }
                    b'n' => has_n = true,
                    b'j' => has_j = true,
                    b';' => has_semi = true,
                    b'h' | b't' | b'w' | b'y' | b'a' => {
                        has_e1ba = true;
                        if b == b't' {
                            has_lig = true;
                        }
                    }
                    b'`' => has_tick = true,
                    b'k' => has_k = true,
                    b'f' | b'l' => has_lig = true,
                    _ => {}
                }
            }
        }

        if has_s {
            out[n] = &[0xC3, 0x9F];
            n += 1;
            out[n] = &[0xC5, 0xBF];
            n += 1;
        }
        if has_i {
            out[n] = &[0xC4, 0xB0];
            n += 1;
        }
        if has_n {
            out[n] = &[0xC5, 0x89];
            n += 1;
        }
        if has_j {
            out[n] = &[0xC7, 0xB0];
            n += 1;
        }
        if has_semi {
            out[n] = &[0xCD, 0xBE];
            n += 1;
        }
        if has_e1ba {
            out[n] = &[0xE1, 0xBA];
            n += 1;
        }
        if has_tick {
            out[n] = &[0xE1, 0xBF, 0xAF];
            n += 1;
        }
        if has_k {
            out[n] = &[0xE2, 0x84, 0xAA];
            n += 1;
        }
        if has_lig {
            out[n] = &[0xEF, 0xAC];
            n += 1;
        }
        n
    }

    /// Verifies a single contiguous byte slice for literal hits (shared by base spans & delta upserts).
    #[allow(clippy::too_many_arguments)]
    fn verify_slice_literal(
        span_bytes: &[u8],
        file_id: u32,
        start_line: u32,
        is_pure_ascii: bool,
        has_special_fold: bool,
        query_bytes: &[u8],
        query_is_ascii: bool,
        case_sensitive: bool,
        exact_matcher: &ExactMatcher,
        max_per_file: usize,
        out_hits: &mut Vec<SearchHit>,
        stop_flag: Option<&AtomicBool>,
    ) {
        let mut emitted = 0_usize;
        // Fast path for non-ASCII CJK / Kana / exact-UTF-8 queries (zero NFC/case-fold ambiguity):
        // scan the entire mmap'd span with AVX-512/AVX2 memmem_cs without per-line normalize_utf8!
        if !query_is_ascii
            && !query_bytes.is_empty()
            && std::str::from_utf8(query_bytes).is_ok_and(|s| {
                s.chars().all(|c| {
                    matches!(
                        c as u32,
                        0x20..=0x40
                            | 0x5B..=0x60
                            | 0x7B..=0x7E
                            | 0x3000..=0x303F
                            | 0x3041..=0x3096
                            | 0x30A1..=0x30FA
                            | 0x4E00..=0x9FFF
                            | 0x3400..=0x4DBF
                    )
                })
            })
        {
            let mut search_pos = 0_usize;
            let mut counted_until = 0_usize;
            let mut current_line = start_line;
            while search_pos < span_bytes.len() && emitted < max_per_file {
                if stop_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return;
                }
                let Some(rel) = simd::memmem_cs(&span_bytes[search_pos..], query_bytes) else {
                    return;
                };
                let abs_pos = search_pos + rel;
                let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                    Some(nl) => nl + 1,
                    None => 0,
                };
                if line_start > counted_until {
                    current_line +=
                        simd::count_byte(&span_bytes[counted_until..line_start], b'\n') as u32;
                    counted_until = line_start;
                }
                out_hits.push(SearchHit {
                    file_id,
                    line_number: current_line,
                    byte_offset_in_line: (abs_pos - line_start) as u32,
                });
                emitted += 1;
                search_pos = abs_pos + 1;
            }
            return;
        }
        if is_pure_ascii && query_is_ascii {
            let mut search_pos = 0_usize;
            let mut counted_until = 0_usize;
            let mut current_line = start_line;

            // Phase 1: Ultra-fast sparse memmem (zero newline work until a hit actually occurs!)
            let sparse_cap = max_per_file.min(4);
            while search_pos < span_bytes.len() {
                let found = if case_sensitive {
                    simd::memmem_cs(&span_bytes[search_pos..], query_bytes)
                } else {
                    simd::memmem_ascii_ci(&span_bytes[search_pos..], query_bytes)
                };
                let Some(rel) = found else { return };
                let abs_pos = search_pos + rel;
                let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                    Some(nl) => nl + 1,
                    None => 0,
                };
                if line_start > counted_until {
                    current_line +=
                        simd::count_byte(&span_bytes[counted_until..line_start], b'\n') as u32;
                    counted_until = line_start;
                }
                out_hits.push(SearchHit {
                    file_id,
                    line_number: current_line,
                    byte_offset_in_line: (abs_pos - line_start) as u32,
                });
                emitted += 1;
                if emitted >= max_per_file {
                    return;
                }
                search_pos = abs_pos + 1;
                if emitted >= sparse_cap {
                    // Dense hit span detected -> switch to single-pass SIMD line+match scanner!
                    break;
                }
            }

            if search_pos < span_bytes.len() {
                if search_pos > counted_until {
                    current_line +=
                        simd::count_byte(&span_bytes[counted_until..search_pos], b'\n') as u32;
                }
                let line_start_base = match simd::memrchr(&span_bytes[..search_pos], b'\n') {
                    Some(nl) => nl + 1,
                    None => 0,
                };
                let tail = &span_bytes[search_pos..];
                let mut hit_count = emitted;
                let mut emit = |pos_in_tail: usize, line_no: u32, col_in_tail: u32| -> bool {
                    let col = if line_no == current_line && pos_in_tail == col_in_tail as usize {
                        ((search_pos + pos_in_tail) - line_start_base) as u32
                    } else {
                        col_in_tail
                    };
                    out_hits.push(SearchHit {
                        file_id,
                        line_number: line_no,
                        byte_offset_in_line: col,
                    });
                    hit_count += 1;
                    if hit_count >= max_per_file {
                        return false;
                    }
                    if (hit_count & 63) == 0 && stop_flag.is_some_and(|f| f.load(Ordering::Relaxed))
                    {
                        return false;
                    }
                    true
                };
                if case_sensitive {
                    simd::scan_matches_cs(tail, query_bytes, current_line, |p, l, c| emit(p, l, c));
                } else {
                    simd::scan_matches_ascii_ci(tail, query_bytes, current_line, |p, l, c| {
                        emit(p, l, c)
                    });
                }
            }
            return;
        }

        let norm_query_is_ascii = query_is_ascii || simd::is_all_ascii(query_bytes);
        let mut trig_buf: [&[u8]; 10] = [&[]; 10];
        let trig_count = if norm_query_is_ascii && has_special_fold {
            Self::collect_ascii_fold_triggers(query_bytes, case_sensitive, &mut trig_buf)
        } else {
            0
        };
        if norm_query_is_ascii && (!has_special_fold || trig_count <= 1) {
            // Zero-overhead single-pass SIMD scan (at most 1 trigger scan if `has_special_fold`).
            let mut special_lines: Vec<(usize, usize)> = Vec::new();
            for &trig in &trig_buf[..trig_count] {
                let mut tpos = 0_usize;
                while tpos < span_bytes.len() {
                    let Some(rel) = simd::memmem_cs(&span_bytes[tpos..], trig) else {
                        break;
                    };
                    let abs = tpos + rel;
                    let ls = match simd::memrchr(&span_bytes[..abs], b'\n') {
                        Some(nl) => nl + 1,
                        None => 0,
                    };
                    let le = match simd::memchr(&span_bytes[abs..], b'\n') {
                        Some(nl) => abs + nl,
                        None => span_bytes.len(),
                    };
                    special_lines.push((ls, le));
                    tpos = le + 1;
                }
            }
            if !special_lines.is_empty() {
                special_lines.sort_unstable();
                special_lines.dedup();
            }

            let out_start = out_hits.len();
            let mut search_pos = 0_usize;
            let mut counted_until = 0_usize;
            let mut current_line = start_line;
            let mut sp_idx = 0_usize;

            while search_pos < span_bytes.len() {
                if (emitted & 63) == 0 && stop_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    break;
                }
                let found = if case_sensitive {
                    simd::memmem_cs(&span_bytes[search_pos..], query_bytes)
                } else {
                    simd::memmem_ascii_ci(&span_bytes[search_pos..], query_bytes)
                };
                let Some(rel) = found else { break };
                let abs_pos = search_pos + rel;

                while sp_idx < special_lines.len() && special_lines[sp_idx].1 <= abs_pos {
                    sp_idx += 1;
                }
                let in_special = sp_idx < special_lines.len() && abs_pos >= special_lines[sp_idx].0;
                let followed_by_non_ascii = span_bytes
                    .get(abs_pos + query_bytes.len())
                    .is_some_and(|&b| b >= 0x80);

                if !in_special && !followed_by_non_ascii {
                    let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                        Some(nl) => nl + 1,
                        None => 0,
                    };
                    if line_start > counted_until {
                        current_line +=
                            simd::count_byte(&span_bytes[counted_until..line_start], b'\n') as u32;
                        counted_until = line_start;
                    }
                    out_hits.push(SearchHit {
                        file_id,
                        line_number: current_line,
                        byte_offset_in_line: (abs_pos - line_start) as u32,
                    });
                    emitted += 1;
                    if emitted >= max_per_file {
                        break;
                    }
                    search_pos = abs_pos + 1;
                } else if in_special {
                    search_pos = abs_pos + 1;
                } else {
                    // Combining mark may follow ASCII match: verify this single line via `normalize_utf8`.
                    let ls = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                        Some(nl) => nl + 1,
                        None => 0,
                    };
                    let le = match simd::memchr(&span_bytes[abs_pos..], b'\n') {
                        Some(nl) => abs_pos + nl,
                        None => span_bytes.len(),
                    };
                    let mut c_end = le;
                    if c_end > ls && span_bytes[c_end - 1] == b'\r' {
                        c_end -= 1;
                    }
                    let raw_line = &span_bytes[ls..c_end];
                    if !raw_line.is_empty() {
                        let norm = normalize_utf8(raw_line, case_sensitive);
                        let hay = norm.as_ref().map(|n| n.bytes()).unwrap_or(raw_line);
                        let mut positions = exact_matcher.find_all(hay);
                        if let Some(first_pos) = positions.next() {
                            if ls > counted_until {
                                current_line +=
                                    simd::count_byte(&span_bytes[counted_until..ls], b'\n') as u32;
                                counted_until = ls;
                            }
                            for m_pos in std::iter::once(first_pos).chain(positions) {
                                let col = norm
                                    .as_ref()
                                    .map(|n| n.origin_at(m_pos))
                                    .unwrap_or(m_pos as u32);
                                out_hits.push(SearchHit {
                                    file_id,
                                    line_number: current_line,
                                    byte_offset_in_line: col,
                                });
                                emitted += 1;
                                if emitted >= max_per_file {
                                    return;
                                }
                            }
                        }
                    }
                    search_pos = le + 1;
                }
            }

            if !special_lines.is_empty() && emitted < max_per_file {
                let mut sp_counted = 0_usize;
                let mut sp_line = start_line;
                for (ls, le) in special_lines {
                    let mut c_end = le;
                    if c_end > ls && span_bytes[c_end - 1] == b'\r' {
                        c_end -= 1;
                    }
                    let raw_line = &span_bytes[ls..c_end];
                    if raw_line.is_empty() {
                        continue;
                    }
                    let norm = normalize_utf8(raw_line, case_sensitive);
                    let hay = norm.as_ref().map(|n| n.bytes()).unwrap_or(raw_line);
                    let mut positions = exact_matcher.find_all(hay);
                    if let Some(first_pos) = positions.next() {
                        if ls > sp_counted {
                            sp_line += simd::count_byte(&span_bytes[sp_counted..ls], b'\n') as u32;
                            sp_counted = ls;
                        }
                        for m_pos in std::iter::once(first_pos).chain(positions) {
                            let col = norm
                                .as_ref()
                                .map(|n| n.origin_at(m_pos))
                                .unwrap_or(m_pos as u32);
                            out_hits.push(SearchHit {
                                file_id,
                                line_number: sp_line,
                                byte_offset_in_line: col,
                            });
                            emitted += 1;
                            if emitted >= max_per_file {
                                break;
                            }
                        }
                    }
                    if emitted >= max_per_file {
                        break;
                    }
                }
                if out_hits.len() > out_start + 1 {
                    out_hits[out_start..]
                        .sort_unstable_by_key(|h| (h.line_number, h.byte_offset_in_line));
                }
            }
            return;
        }

        let mut pos = 0_usize;
        let mut counted_until = 0_usize;
        let mut current_line = start_line;
        while pos < span_bytes.len() {
            if stop_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return;
            }
            let next_non_ascii = simd::find_non_ascii(&span_bytes[pos..]).map(|r| pos + r);
            let ascii_limit = match next_non_ascii {
                Some(na_pos) => match simd::memrchr(&span_bytes[pos..na_pos], b'\n') {
                    Some(nl) => pos + nl + 1,
                    None => pos,
                },
                None => span_bytes.len(),
            };
            if norm_query_is_ascii && ascii_limit > pos {
                if pos > counted_until {
                    current_line += simd::count_byte(&span_bytes[counted_until..pos], b'\n') as u32;
                    counted_until = pos;
                }
                let ascii_chunk = &span_bytes[pos..ascii_limit];
                let mut s_pos = 0_usize;
                while s_pos < ascii_chunk.len() {
                    let found = if case_sensitive {
                        simd::memmem_cs(&ascii_chunk[s_pos..], query_bytes)
                    } else {
                        simd::memmem_ascii_ci(&ascii_chunk[s_pos..], query_bytes)
                    };
                    let Some(rel) = found else { break };
                    let abs_pos = pos + s_pos + rel;
                    let ls = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                        Some(nl) => nl + 1,
                        None => 0,
                    };
                    if ls > counted_until {
                        current_line +=
                            simd::count_byte(&span_bytes[counted_until..ls], b'\n') as u32;
                        counted_until = ls;
                    }
                    out_hits.push(SearchHit {
                        file_id,
                        line_number: current_line,
                        byte_offset_in_line: (abs_pos - ls) as u32,
                    });
                    emitted += 1;
                    if emitted >= max_per_file {
                        return;
                    }
                    s_pos += rel + 1;
                }
            }
            let Some(na_pos) = next_non_ascii else { break };
            let line_start = ascii_limit;
            let line_end_with_nl = match simd::memchr(&span_bytes[na_pos..], b'\n') {
                Some(rel) => na_pos + rel + 1,
                None => span_bytes.len(),
            };
            let mut content_end = line_end_with_nl;
            if content_end > line_start && span_bytes[content_end - 1] == b'\n' {
                content_end -= 1;
            }
            if content_end > line_start && span_bytes[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            let raw_line = &span_bytes[line_start..content_end];
            if !raw_line.is_empty() {
                let norm = normalize_utf8(raw_line, case_sensitive);
                let hay = norm.as_ref().map(|n| n.bytes()).unwrap_or(raw_line);
                let mut positions = exact_matcher.find_all(hay);
                if let Some(first_pos) = positions.next() {
                    if line_start > counted_until {
                        current_line +=
                            simd::count_byte(&span_bytes[counted_until..line_start], b'\n') as u32;
                        counted_until = line_start;
                    }
                    for m_pos in std::iter::once(first_pos).chain(positions) {
                        let col = norm
                            .as_ref()
                            .map(|n| n.origin_at(m_pos))
                            .unwrap_or(m_pos as u32);
                        out_hits.push(SearchHit {
                            file_id,
                            line_number: current_line,
                            byte_offset_in_line: col,
                        });
                        emitted += 1;
                        if emitted >= max_per_file {
                            return;
                        }
                    }
                }
            }
            pos = line_end_with_nl;
        }
    }

    pub fn search_first_batch(&self, query: &str, case_sensitive: bool) -> Result<SearchOutcome> {
        self.search_literal(query, case_sensitive, Some(SearchLimits::default()))
    }

    pub fn search_all(&self, query: &str, case_sensitive: bool) -> Result<SearchOutcome> {
        self.search_literal(query, case_sensitive, None)
    }

    pub fn search_regex_first_batch(
        &self,
        pattern: &str,
        case_sensitive: bool,
    ) -> Result<SearchOutcome> {
        let compiled = RegexPattern::compile(pattern, case_sensitive)?;
        self.search_pattern(
            compiled.mandatory_literal(),
            case_sensitive,
            |raw| compiled.find_starts(raw),
            Some(SearchLimits::default()),
        )
    }

    pub fn search_wildcard_first_batch(
        &self,
        pattern: &str,
        case_sensitive: bool,
    ) -> Result<SearchOutcome> {
        let compiled = WildcardPattern::compile(pattern, case_sensitive)?;
        self.search_pattern(
            compiled.mandatory_literal(),
            case_sensitive,
            |raw| compiled.find_starts(raw),
            Some(SearchLimits::default()),
        )
    }

    #[inline]
    fn fold_for_index_fast<'a>(bytes: &[u8], stack: &'a mut [u8; 128]) -> Cow<'a, [u8]> {
        if bytes.len() <= 128 && simd::is_all_ascii(bytes) {
            let mut i = 0_usize;
            while i < bytes.len() {
                stack[i] = bytes[i].to_ascii_lowercase();
                i += 1;
            }
            Cow::Borrowed(&stack[..bytes.len()])
        } else {
            Cow::Owned(fold_for_index(bytes))
        }
    }

    fn search_literal(
        &self,
        query: &str,
        case_sensitive: bool,
        limits: Option<SearchLimits>,
    ) -> Result<SearchOutcome> {
        let filter_started = Instant::now();
        if query.is_empty() {
            return Ok(SearchOutcome {
                hits: Vec::new(),
                metrics: SearchMetrics {
                    candidate_blocks: 0,
                    candidate_bytes: 0,
                    verification_bytes: 0,
                    filter_time: filter_started.elapsed(),
                    verify_time: Duration::ZERO,
                    result_assembly_time: Duration::ZERO,
                    returned_files: 0,
                    returned_snippets: 0,
                    matched_locations_seen: 0,
                    global_absent_shortcut: false,
                    selected_anchor_df: None,
                    selected_anchor_width: None,
                },
            });
        }

        let mut stack_fold = [0_u8; 128];
        let folded_query = Self::fold_for_index_fast(query.as_bytes(), &mut stack_fold);
        let (candidate_blocks, global_absent_shortcut, selected_anchor_df, selected_anchor_width) =
            self.filter_candidates(&folded_query);

        let ov = self.overlay.read().unwrap();
        if candidate_blocks.is_empty() && ov.upserts.is_empty() {
            return Ok(SearchOutcome {
                hits: Vec::new(),
                metrics: SearchMetrics {
                    candidate_blocks: 0,
                    candidate_bytes: 0,
                    verification_bytes: 0,
                    filter_time: filter_started.elapsed(),
                    verify_time: Duration::ZERO,
                    result_assembly_time: Duration::ZERO,
                    returned_files: 0,
                    returned_snippets: 0,
                    matched_locations_seen: 0,
                    global_absent_shortcut,
                    selected_anchor_df,
                    selected_anchor_width,
                },
            });
        }

        let candidate_bytes: u64 = candidate_blocks
            .iter()
            .map(|&(bid, _)| self.blocks[bid].searchable_bytes)
            .sum();
        let filter_time = filter_started.elapsed();

        let verify_started = Instant::now();
        let mut norm_stack = [0_u8; 128];
        let query_is_ascii = simd::is_all_ascii(query.as_bytes());
        let owned_norm;
        let query_bytes: &[u8] = if query_is_ascii && query.len() <= 128 {
            if case_sensitive {
                query.as_bytes()
            } else {
                for (i, &b) in query.as_bytes().iter().enumerate() {
                    norm_stack[i] = b.to_ascii_lowercase();
                }
                &norm_stack[..query.len()]
            }
        } else {
            owned_norm = normalize_str(query, case_sensitive);
            owned_norm.bytes()
        };
        let max_per_file = limits.map_or(usize::MAX, |l| l.max_snippets_per_file);

        let mut raw_hits: Vec<SearchHit> = Vec::new();
        let mut verification_bytes = 0_u64;

        // 1) Verify delta overlay upserts first
        if !ov.upserts.is_empty() {
            let exact_matcher = ExactMatcher::new(query_bytes);
            for up in ov.upserts.values() {
                if !up.may_match(&folded_query) {
                    continue;
                }
                let doc_holder;
                let mmap_holder;
                let slice: &[u8] = if up.kind.is_document() {
                    doc_holder = self.get_doc_bytes_at(up.file_id, &up.rel_path, up.kind)?;
                    doc_holder.as_slice()
                } else {
                    mmap_holder = self.get_plain_mmap_at(up.file_id, &up.rel_path)?;
                    mmap_holder.as_slice()
                };
                verification_bytes += slice.len() as u64;
                Self::verify_slice_literal(
                    slice,
                    up.file_id,
                    1,
                    up.is_pure_ascii,
                    !up.is_pure_ascii,
                    query_bytes,
                    query_is_ascii,
                    case_sensitive,
                    &exact_matcher,
                    max_per_file,
                    &mut raw_hits,
                    None,
                );
            }
        }

        // 2) Verify base candidate blocks — PARALLEL via persistent `HyperPool` when >= 2 blocks & >= 512 KiB
        let avail_threads = self.avail_threads;
        let num_threads = avail_threads.min(candidate_blocks.len());

        let effective_verify_bytes: u64 = candidate_blocks
            .iter()
            .map(|&(bid, sub)| {
                if sub == SUB_FULL_BLOCK {
                    self.blocks[bid].searchable_bytes
                } else {
                    1_u64 << SUB_SHIFT
                }
            })
            .sum();
        if num_threads >= 2 && candidate_blocks.len() >= 2 && effective_verify_bytes >= 512 * 1024 {
            let pool = self
                .pool
                .get_or_init(|| HyperPool::new(avail_threads.saturating_sub(1).max(1)));
            let stop_flag = AtomicBool::new(false);
            let global_matches = AtomicUsize::new(raw_hits.len());
            let max_matches_cap = limits.map_or(usize::MAX, |l| l.max_matches_seen);
            let chunk_size = candidate_blocks.len().div_ceil(num_threads);
            let chunks: Vec<&[(usize, u8)]> = candidate_blocks.chunks(chunk_size).collect();
            let results: Vec<Mutex<Option<Result<(Vec<SearchHit>, u64)>>>> =
                (0..chunks.len()).map(|_| Mutex::new(None)).collect();

            let ov_ref = &*ov;
            let stop_ref = &stop_flag;
            let global_m_ref = &global_matches;

            let tasks = chunks
                .into_iter()
                .zip(results.iter())
                .map(|(chunk, slot)| {
                    move || {
                        let exact_matcher = ExactMatcher::new(query_bytes);
                        let mut local_hits = Vec::new();
                        let mut local_vbytes = 0_u64;
                        let mut res: Result<()> = Ok(());
                        'outer: for &(bid, sub) in chunk {
                            if stop_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let block = &self.blocks[bid];
                            let mut blk_off = 0_usize;
                            for sp in &block.spans {
                                let cur_blk_off = blk_off;
                                blk_off += sp.len as usize;
                                if sub != SUB_FULL_BLOCK {
                                    let sub_lo = (sub as usize) << SUB_SHIFT;
                                    let sub_hi = ((sub as usize) + 1) << SUB_SHIFT;
                                    if blk_off <= sub_lo || cur_blk_off >= sub_hi {
                                        continue;
                                    }
                                }
                                if ov_ref.tombstones.contains(&sp.file_id) {
                                    continue;
                                }
                                let entry = &self.files[sp.file_id as usize];
                                let override_path = ov_ref.path_overrides.get(&sp.file_id);
                                let rel_path = override_path
                                    .map(PathBuf::as_path)
                                    .unwrap_or(&entry.rel_path);
                                let doc_holder;
                                let mmap_holder;
                                let full_slice: &[u8] = if entry.kind.is_document() {
                                    match self.get_doc_bytes_at(sp.file_id, rel_path, entry.kind) {
                                        Ok(v) => {
                                            doc_holder = v;
                                            doc_holder.as_slice()
                                        }
                                        Err(e) => {
                                            res = Err(e);
                                            break 'outer;
                                        }
                                    }
                                } else if override_path.is_some() {
                                    match self.get_plain_mmap_at(sp.file_id, rel_path) {
                                        Ok(v) => {
                                            mmap_holder = v;
                                            mmap_holder.as_slice()
                                        }
                                        Err(e) => {
                                            res = Err(e);
                                            break 'outer;
                                        }
                                    }
                                } else {
                                    match self.get_plain_mmap_base(sp.file_id, rel_path) {
                                        Ok(v) => {
                                            mmap_holder = v;
                                            mmap_holder.as_slice()
                                        }
                                        Err(e) => {
                                            res = Err(e);
                                            break 'outer;
                                        }
                                    }
                                };
                                if (sp.start as usize + sp.len as usize) > full_slice.len() {
                                    res = Err(HyperError::SourceDrift(rel_path.to_path_buf()));
                                    break 'outer;
                                }
                                let span_bytes = &full_slice
                                    [sp.start as usize..(sp.start as usize + sp.len as usize)];
                                let Some((win_start, win_end)) =
                                    compute_span_sub_window(span_bytes, cur_blk_off, sub)
                                else {
                                    continue;
                                };
                                let scan_slice = &span_bytes[win_start..win_end];
                                local_vbytes += scan_slice.len() as u64;
                                let before = local_hits.len();
                                Self::verify_slice_literal(
                                    scan_slice,
                                    sp.file_id,
                                    if win_start == 0 { sp.start_line } else { 0 },
                                    block.is_pure_ascii,
                                    block.has_special_fold,
                                    query_bytes,
                                    query_is_ascii,
                                    case_sensitive,
                                    &exact_matcher,
                                    max_per_file,
                                    &mut local_hits,
                                    Some(stop_ref),
                                );
                                if win_start > 0 && local_hits.len() > before {
                                    let base_line = base_line_at_offset(
                                        span_bytes,
                                        sp.start_line,
                                        sp.line_count,
                                        win_start,
                                    );
                                    for h in &mut local_hits[before..] {
                                        h.line_number += base_line;
                                    }
                                }
                                let added = local_hits.len() - before;
                                if added > 0
                                    && global_m_ref.fetch_add(added, Ordering::Relaxed) + added
                                        >= max_matches_cap
                                {
                                    stop_ref.store(true, Ordering::Relaxed);
                                    break 'outer;
                                }
                            }
                        }
                        *slot.lock().unwrap() = Some(res.map(|()| (local_hits, local_vbytes)));
                    }
                })
                .collect();

            pool.scope(tasks);
            for slot in results {
                let (lh, lv) = slot.into_inner().unwrap().expect("worker task missing")?;
                raw_hits.extend(lh);
                verification_bytes += lv;
            }
        } else {
            // Single-block fast path: ZERO thread-spawn overhead + lazy ExactMatcher + lock-free base mmap!
            let mut exact_matcher_opt: Option<ExactMatcher> = None;
            for &(bid, sub) in &candidate_blocks {
                let block = &self.blocks[bid];
                let mut blk_off = 0_usize;
                for sp in &block.spans {
                    let cur_blk_off = blk_off;
                    blk_off += sp.len as usize;
                    if sub != SUB_FULL_BLOCK {
                        let sub_lo = (sub as usize) << SUB_SHIFT;
                        let sub_hi = ((sub as usize) + 1) << SUB_SHIFT;
                        if blk_off <= sub_lo || cur_blk_off >= sub_hi {
                            continue;
                        }
                    }
                    if ov.tombstones.contains(&sp.file_id) {
                        continue;
                    }
                    let entry = &self.files[sp.file_id as usize];
                    let override_path = ov.path_overrides.get(&sp.file_id);
                    let rel_path = override_path
                        .map(PathBuf::as_path)
                        .unwrap_or(&entry.rel_path);
                    let doc_holder;
                    let mmap_holder;
                    let full_slice: &[u8] = if entry.kind.is_document() {
                        doc_holder = self.get_doc_bytes_at(sp.file_id, rel_path, entry.kind)?;
                        doc_holder.as_slice()
                    } else if override_path.is_some() {
                        mmap_holder = self.get_plain_mmap_at(sp.file_id, rel_path)?;
                        mmap_holder.as_slice()
                    } else {
                        mmap_holder = self.get_plain_mmap_base(sp.file_id, rel_path)?;
                        mmap_holder.as_slice()
                    };
                    if (sp.start as usize + sp.len as usize) > full_slice.len() {
                        return Err(HyperError::SourceDrift(rel_path.to_path_buf()));
                    }
                    let span_bytes =
                        &full_slice[sp.start as usize..(sp.start as usize + sp.len as usize)];
                    let Some((win_start, win_end)) =
                        compute_span_sub_window(span_bytes, cur_blk_off, sub)
                    else {
                        continue;
                    };
                    let scan_slice = &span_bytes[win_start..win_end];
                    verification_bytes += scan_slice.len() as u64;
                    let before = raw_hits.len();
                    let em_ref: &ExactMatcher = if block.is_pure_ascii && query_is_ascii {
                        static EMPTY_EM: OnceLock<ExactMatcher> = OnceLock::new();
                        EMPTY_EM.get_or_init(|| ExactMatcher::new(&[]))
                    } else {
                        exact_matcher_opt.get_or_insert_with(|| ExactMatcher::new(query_bytes))
                    };
                    Self::verify_slice_literal(
                        scan_slice,
                        sp.file_id,
                        if win_start == 0 { sp.start_line } else { 0 },
                        block.is_pure_ascii,
                        block.has_special_fold,
                        query_bytes,
                        query_is_ascii,
                        case_sensitive,
                        em_ref,
                        max_per_file,
                        &mut raw_hits,
                        None,
                    );
                    if win_start > 0 && raw_hits.len() > before {
                        let base_line = base_line_at_offset(
                            span_bytes,
                            sp.start_line,
                            sp.line_count,
                            win_start,
                        );
                        for h in &mut raw_hits[before..] {
                            h.line_number += base_line;
                        }
                    }
                }
            }
        }

        let (hits, returned_files, matched_locations_seen) = if raw_hits.is_empty() {
            (raw_hits, 0, 0)
        } else if raw_hits.len() == 1 {
            (raw_hits, 1, 1)
        } else if limits.is_none() {
            let total = raw_hits.len();
            let max_fid = raw_hits
                .iter()
                .map(|h| h.file_id as usize)
                .max()
                .unwrap_or(0);
            let mut seen_bits = vec![0_u64; (max_fid + 1).div_ceil(64)];
            let mut unique_files = 0_usize;
            for h in &raw_hits {
                let fid = h.file_id as usize;
                let w = fid >> 6;
                let b = 1_u64 << (fid & 63);
                if (seen_bits[w] & b) == 0 {
                    seen_bits[w] |= b;
                    unique_files += 1;
                }
            }
            (raw_hits, unique_files, total)
        } else {
            let mut hits = Vec::with_capacity(raw_hits.len());
            let mut seen_files = HashSet::new();
            let mut snippets_per_file: HashMap<u32, usize> = HashMap::new();
            let mut matched_locations_seen = 0_usize;
            let mut stop = false;
            for h in raw_hits {
                record_hit(
                    h.file_id,
                    h.line_number,
                    h.byte_offset_in_line,
                    limits,
                    &mut seen_files,
                    &mut snippets_per_file,
                    &mut matched_locations_seen,
                    &mut hits,
                    &mut stop,
                );
                if stop {
                    break;
                }
            }
            (hits, seen_files.len(), matched_locations_seen)
        };

        let verify_time = verify_started.elapsed();
        let returned_snippets = hits.len();
        Ok(SearchOutcome {
            hits,
            metrics: SearchMetrics {
                candidate_blocks: candidate_blocks.len(),
                candidate_bytes,
                verification_bytes,
                filter_time,
                verify_time,
                result_assembly_time: Duration::ZERO,
                returned_files,
                returned_snippets,
                matched_locations_seen,
                global_absent_shortcut,
                selected_anchor_df,
                selected_anchor_width,
            },
        })
    }

    fn search_pattern<F>(
        &self,
        mandatory_literal: Option<&[u8]>,
        case_sensitive: bool,
        find_starts: F,
        limits: Option<SearchLimits>,
    ) -> Result<SearchOutcome>
    where
        F: Fn(&[u8]) -> Vec<u32> + Sync,
    {
        let filter_started = Instant::now();
        let folded_anchor = mandatory_literal.map(fold_for_index);
        let (candidate_blocks, global_absent_shortcut, selected_anchor_df, selected_anchor_width) =
            if let Some(folded) = folded_anchor.as_deref() {
                self.filter_candidates(folded)
            } else {
                (
                    (0..self.block_count).map(|b| (b, SUB_FULL_BLOCK)).collect(),
                    false,
                    None,
                    None,
                )
            };
        let candidate_bytes: u64 = candidate_blocks
            .iter()
            .map(|&(bid, _)| self.blocks[bid].searchable_bytes)
            .sum();
        let filter_time = filter_started.elapsed();

        let verify_started = Instant::now();
        let mut hits = Vec::new();
        let mut verification_bytes = 0_u64;
        let mut seen_files = HashSet::new();
        let mut snippets_per_file: HashMap<u32, usize> = HashMap::new();
        let mut matched_locations_seen = 0_usize;
        let mut stop = false;

        let anchor_ascii_lower = mandatory_literal
            .filter(|a| !a.is_empty() && simd::is_all_ascii(a))
            .map(|a| {
                if case_sensitive {
                    a.to_vec()
                } else {
                    a.iter().map(|b| b.to_ascii_lowercase()).collect()
                }
            });

        let ov = self.overlay.read().unwrap();

        // 1) Delta upserts
        for up in ov.upserts.values() {
            if let Some(folded) = folded_anchor.as_deref() {
                if !up.may_match(folded) {
                    continue;
                }
            }
            let doc_holder;
            let mmap_holder;
            let slice: &[u8] = if up.kind.is_document() {
                doc_holder = self.get_doc_bytes_at(up.file_id, &up.rel_path, up.kind)?;
                doc_holder.as_slice()
            } else {
                mmap_holder = self.get_plain_mmap_at(up.file_id, &up.rel_path)?;
                mmap_holder.as_slice()
            };
            verification_bytes += slice.len() as u64;
            let mut pos = 0_usize;
            let mut line_no = 1_u32;
            while pos < slice.len() {
                let le = match simd::memchr(&slice[pos..], b'\n') {
                    Some(rel) => pos + rel,
                    None => slice.len(),
                };
                let mut ce = le;
                if ce > pos && slice[ce - 1] == b'\r' {
                    ce -= 1;
                }
                for orig in find_starts(&slice[pos..ce]) {
                    record_hit(
                        up.file_id,
                        line_no,
                        orig,
                        limits,
                        &mut seen_files,
                        &mut snippets_per_file,
                        &mut matched_locations_seen,
                        &mut hits,
                        &mut stop,
                    );
                    if stop {
                        break;
                    }
                }
                if stop {
                    break;
                }
                line_no += 1;
                pos = le + 1;
            }
            if stop {
                break;
            }
        }

        // 2) Base candidate blocks
        'blocks: for &(bid, _sub) in &candidate_blocks {
            if stop {
                break;
            }
            let block = &self.blocks[bid];
            for sp in &block.spans {
                if ov.tombstones.contains(&sp.file_id) {
                    continue;
                }
                let entry = &self.files[sp.file_id as usize];
                let rel_path = ov
                    .path_overrides
                    .get(&sp.file_id)
                    .map(PathBuf::as_path)
                    .unwrap_or(&entry.rel_path);
                let doc_holder;
                let mmap_holder;
                let full_slice: &[u8] = if entry.kind.is_document() {
                    doc_holder = self.get_doc_bytes_at(sp.file_id, rel_path, entry.kind)?;
                    doc_holder.as_slice()
                } else {
                    mmap_holder = self.get_plain_mmap_at(sp.file_id, rel_path)?;
                    mmap_holder.as_slice()
                };
                if (sp.start as usize + sp.len as usize) > full_slice.len() {
                    return Err(HyperError::SourceDrift(rel_path.to_path_buf()));
                }
                let span_bytes =
                    &full_slice[sp.start as usize..(sp.start as usize + sp.len as usize)];
                verification_bytes += span_bytes.len() as u64;

                if let Some(anchor) = anchor_ascii_lower.as_deref() {
                    if block.is_pure_ascii || case_sensitive || simd::is_all_ascii(span_bytes) {
                        let mut search_pos = 0_usize;
                        let mut counted_until = 0_usize;
                        let mut current_line = sp.start_line;
                        while search_pos < span_bytes.len() {
                            let found = if case_sensitive {
                                simd::memmem_cs(&span_bytes[search_pos..], anchor)
                            } else {
                                simd::memmem_ascii_ci(&span_bytes[search_pos..], anchor)
                            };
                            let Some(rel) = found else { break };
                            let abs_pos = search_pos + rel;
                            let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                                Some(nl) => nl + 1,
                                None => 0,
                            };
                            let line_end_with_nl = match simd::memchr(&span_bytes[abs_pos..], b'\n')
                            {
                                Some(nl) => abs_pos + nl + 1,
                                None => span_bytes.len(),
                            };
                            let mut content_end = line_end_with_nl;
                            if content_end > line_start && span_bytes[content_end - 1] == b'\n' {
                                content_end -= 1;
                            }
                            if content_end > line_start && span_bytes[content_end - 1] == b'\r' {
                                content_end -= 1;
                            }
                            let starts = find_starts(&span_bytes[line_start..content_end]);
                            if !starts.is_empty() {
                                if line_start > counted_until {
                                    current_line += simd::count_byte(
                                        &span_bytes[counted_until..line_start],
                                        b'\n',
                                    ) as u32;
                                    counted_until = line_start;
                                }
                                for orig in starts {
                                    record_hit(
                                        sp.file_id,
                                        current_line,
                                        orig,
                                        limits,
                                        &mut seen_files,
                                        &mut snippets_per_file,
                                        &mut matched_locations_seen,
                                        &mut hits,
                                        &mut stop,
                                    );
                                    if stop {
                                        break 'blocks;
                                    }
                                }
                            }
                            search_pos = line_end_with_nl;
                        }
                        continue;
                    } else {
                        let mut pos = 0_usize;
                        let mut counted_until = 0_usize;
                        let mut current_line = sp.start_line;
                        while pos < span_bytes.len() {
                            let next_na = simd::find_non_ascii(&span_bytes[pos..]).map(|r| pos + r);
                            let ascii_limit = match next_na {
                                Some(na) => match simd::memrchr(&span_bytes[pos..na], b'\n') {
                                    Some(nl) => pos + nl + 1,
                                    None => pos,
                                },
                                None => span_bytes.len(),
                            };
                            if ascii_limit > pos {
                                let mut sp_off = pos;
                                while sp_off < ascii_limit {
                                    let found = simd::memmem_ascii_ci(
                                        &span_bytes[sp_off..ascii_limit],
                                        anchor,
                                    );
                                    let Some(rel) = found else { break };
                                    let abs_pos = sp_off + rel;
                                    let ls = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                                        Some(nl) => nl + 1,
                                        None => 0,
                                    };
                                    let le = match simd::memchr(
                                        &span_bytes[abs_pos..ascii_limit],
                                        b'\n',
                                    ) {
                                        Some(nl) => abs_pos + nl + 1,
                                        None => ascii_limit,
                                    };
                                    let mut ce = le;
                                    if ce > ls && span_bytes[ce - 1] == b'\n' {
                                        ce -= 1;
                                    }
                                    if ce > ls && span_bytes[ce - 1] == b'\r' {
                                        ce -= 1;
                                    }
                                    let starts = find_starts(&span_bytes[ls..ce]);
                                    if !starts.is_empty() {
                                        if ls > counted_until {
                                            current_line += simd::count_byte(
                                                &span_bytes[counted_until..ls],
                                                b'\n',
                                            )
                                                as u32;
                                            counted_until = ls;
                                        }
                                        for orig in starts {
                                            record_hit(
                                                sp.file_id,
                                                current_line,
                                                orig,
                                                limits,
                                                &mut seen_files,
                                                &mut snippets_per_file,
                                                &mut matched_locations_seen,
                                                &mut hits,
                                                &mut stop,
                                            );
                                            if stop {
                                                break 'blocks;
                                            }
                                        }
                                    }
                                    sp_off = le;
                                }
                            }
                            let Some(na) = next_na else { break };
                            let ls = ascii_limit;
                            let le = match simd::memchr(&span_bytes[na..], b'\n') {
                                Some(nl) => na + nl + 1,
                                None => span_bytes.len(),
                            };
                            let mut ce = le;
                            if ce > ls && span_bytes[ce - 1] == b'\n' {
                                ce -= 1;
                            }
                            if ce > ls && span_bytes[ce - 1] == b'\r' {
                                ce -= 1;
                            }
                            let starts = find_starts(&span_bytes[ls..ce]);
                            if !starts.is_empty() {
                                if ls > counted_until {
                                    current_line +=
                                        simd::count_byte(&span_bytes[counted_until..ls], b'\n')
                                            as u32;
                                    counted_until = ls;
                                }
                                for orig in starts {
                                    record_hit(
                                        sp.file_id,
                                        current_line,
                                        orig,
                                        limits,
                                        &mut seen_files,
                                        &mut snippets_per_file,
                                        &mut matched_locations_seen,
                                        &mut hits,
                                        &mut stop,
                                    );
                                    if stop {
                                        break 'blocks;
                                    }
                                }
                            }
                            pos = le;
                        }
                        continue;
                    }
                }

                let mut pos = 0_usize;
                let mut line_no = sp.start_line;
                while pos < span_bytes.len() {
                    let line_end = match simd::memchr(&span_bytes[pos..], b'\n') {
                        Some(rel) => pos + rel,
                        None => span_bytes.len(),
                    };
                    let mut content_end = line_end;
                    if content_end > pos && span_bytes[content_end - 1] == b'\r' {
                        content_end -= 1;
                    }
                    for orig in find_starts(&span_bytes[pos..content_end]) {
                        record_hit(
                            sp.file_id,
                            line_no,
                            orig,
                            limits,
                            &mut seen_files,
                            &mut snippets_per_file,
                            &mut matched_locations_seen,
                            &mut hits,
                            &mut stop,
                        );
                        if stop {
                            break 'blocks;
                        }
                    }
                    line_no += 1;
                    pos = line_end + 1;
                }
            }
        }

        let verify_time = verify_started.elapsed();
        Ok(SearchOutcome {
            hits,
            metrics: SearchMetrics {
                candidate_blocks: candidate_blocks.len(),
                candidate_bytes,
                verification_bytes,
                filter_time,
                verify_time,
                result_assembly_time: Duration::ZERO,
                returned_files: seen_files.len(),
                returned_snippets: snippets_per_file.values().sum(),
                matched_locations_seen,
                global_absent_shortcut,
                selected_anchor_df,
                selected_anchor_width,
            },
        })
    }
}

// ---------------------------------------------------------------------------
// Instant Keystroke-by-Keystroke Incremental Search Session (Overlay-Aware!)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct IncrementalHit {
    pub file_id: u32,
    pub rel_path: PathBuf,
    pub kind: DocKind,
    pub line_number: u32,
    pub byte_offset_in_line: u32,
    pub raw_line: String,
}

#[derive(Clone, Debug)]
pub struct IncrementalUpdate {
    pub query: String,
    pub hits: Vec<IncrementalHit>,
    pub is_complete: bool,
    pub used_prefix_narrowing: bool,
    pub used_history_cache: bool,
    pub candidate_blocks: usize,
    pub elapsed: Duration,
}

#[derive(Clone)]
struct IncrementalFrame {
    query: String,
    hits: Vec<IncrementalHit>,
    is_complete: bool,
    candidate_blocks: usize,
}

/// Lifetime-free incremental search state (`Send + Sync`) for GUI/background worker threads.
pub struct OwnedIncrementalState {
    case_sensitive: bool,
    max_hits: usize,
    max_snippets_per_file: usize,
    seen_overlay_gen: u64,
    stack: Vec<IncrementalFrame>,
}

impl OwnedIncrementalState {
    pub fn new(case_sensitive: bool, max_hits: usize) -> Self {
        Self {
            case_sensitive,
            max_hits: max_hits.max(1),
            max_snippets_per_file: 3,
            seen_overlay_gen: 0,
            stack: Vec::with_capacity(32),
        }
    }

    pub fn clear(&mut self) {
        self.stack.clear();
    }

    pub fn configure(&mut self, case_sensitive: bool, max_hits: usize) {
        let max_hits = max_hits.max(1);
        if self.case_sensitive != case_sensitive || self.max_hits != max_hits {
            self.case_sensitive = case_sensitive;
            self.max_hits = max_hits;
            self.stack.clear();
        }
    }

    pub fn update_query(&mut self, index: &HyperIndex, query: &str) -> Result<IncrementalUpdate> {
        let t0 = Instant::now();
        let cur_gen = index.overlay_generation();
        if cur_gen != self.seen_overlay_gen {
            self.stack.clear();
            self.seen_overlay_gen = cur_gen;
        }
        if query.is_empty() {
            self.stack.clear();
            return Ok(IncrementalUpdate {
                query: String::new(),
                hits: Vec::new(),
                is_complete: true,
                used_prefix_narrowing: false,
                used_history_cache: false,
                candidate_blocks: 0,
                elapsed: t0.elapsed(),
            });
        }

        if let Some(pos) = self.stack.iter().rposition(|f| f.query == query) {
            self.stack.truncate(pos + 1);
            let frame = &self.stack[pos];
            return Ok(IncrementalUpdate {
                query: frame.query.clone(),
                hits: frame.hits.clone(),
                is_complete: frame.is_complete,
                used_prefix_narrowing: false,
                used_history_cache: true,
                candidate_blocks: frame.candidate_blocks,
                elapsed: t0.elapsed(),
            });
        }

        if let Some(prev) = self.stack.last() {
            if prev.is_complete && query.starts_with(&prev.query) {
                let normalized_query = normalize_str(query, self.case_sensitive);
                let qbytes = normalized_query.bytes();
                let q_ascii = simd::is_all_ascii(qbytes);
                let exact = ExactMatcher::new(qbytes);
                let mut narrowed = Vec::with_capacity(prev.hits.len());

                for h in &prev.hits {
                    let raw = h.raw_line.as_bytes();
                    if q_ascii && simd::is_all_ascii(raw) {
                        let found = if self.case_sensitive {
                            simd::memmem_cs(raw, qbytes)
                        } else {
                            simd::memmem_ascii_ci(raw, qbytes)
                        };
                        if let Some(off) = found {
                            let mut nh = h.clone();
                            nh.byte_offset_in_line = off as u32;
                            narrowed.push(nh);
                        }
                    } else {
                        let norm = normalize_utf8(raw, self.case_sensitive);
                        let hay = norm.as_ref().map(|n| n.bytes()).unwrap_or(raw);
                        if let Some(pos) = exact.find_all(hay).into_iter().next() {
                            let mut nh = h.clone();
                            nh.byte_offset_in_line = norm
                                .as_ref()
                                .map(|n| n.origin_at(pos))
                                .unwrap_or(pos as u32);
                            narrowed.push(nh);
                        }
                    }
                }

                self.stack.push(IncrementalFrame {
                    query: query.to_string(),
                    hits: narrowed.clone(),
                    is_complete: true,
                    candidate_blocks: 0,
                });
                return Ok(IncrementalUpdate {
                    query: query.to_string(),
                    hits: narrowed,
                    is_complete: true,
                    used_prefix_narrowing: true,
                    used_history_cache: false,
                    candidate_blocks: 0,
                    elapsed: t0.elapsed(),
                });
            }
        }

        while let Some(top) = self.stack.last() {
            if query.starts_with(&top.query) {
                break;
            }
            self.stack.pop();
        }

        // Overlay-aware SIMD scan (delta upserts + base candidate blocks)
        let folded_query = fold_for_index(query.as_bytes());
        let (candidate_blocks, _, _, _) = index.filter_candidates(&folded_query);
        let normalized_query = normalize_str(query, self.case_sensitive);
        let qbytes = normalized_query.bytes();
        let q_ascii = simd::is_all_ascii(qbytes);
        let exact_matcher = ExactMatcher::new(qbytes);

        let ov = index.overlay.read().unwrap();
        let mut hits = Vec::with_capacity(self.max_hits.min(64));
        let mut snippets_per_file: FxHashMap<u32, usize> = FxHashMap::default();
        let mut hit_cap_reached = false;

        // 1) Scan delta upserts first
        for up in ov.upserts.values() {
            if !up.may_match(&folded_query) {
                continue;
            }
            let doc_holder;
            let mmap_holder;
            let slice: &[u8] = if up.kind.is_document() {
                doc_holder = index.get_doc_bytes_at(up.file_id, &up.rel_path, up.kind)?;
                doc_holder.as_slice()
            } else {
                mmap_holder = index.get_plain_mmap_at(up.file_id, &up.rel_path)?;
                mmap_holder.as_slice()
            };
            let mut tmp = Vec::new();
            HyperIndex::verify_slice_literal(
                slice,
                up.file_id,
                1,
                up.is_pure_ascii,
                !up.is_pure_ascii,
                qbytes,
                q_ascii,
                self.case_sensitive,
                &exact_matcher,
                self.max_snippets_per_file,
                &mut tmp,
                None,
            );
            for h in tmp {
                let raw_line = extract_line_at(slice, h.line_number, 1);
                hits.push(IncrementalHit {
                    file_id: up.file_id,
                    rel_path: up.rel_path.clone(),
                    kind: up.kind,
                    line_number: h.line_number,
                    byte_offset_in_line: h.byte_offset_in_line,
                    raw_line,
                });
                if hits.len() >= self.max_hits {
                    hit_cap_reached = true;
                    break;
                }
            }
            if hit_cap_reached {
                break;
            }
        }

        // 2) Scan base candidate blocks
        if !hit_cap_reached {
            'blocks: for &(bid, sub) in &candidate_blocks {
                let block = &index.blocks[bid];
                let mut blk_off = 0_usize;
                for sp in &block.spans {
                    let cur_blk_off = blk_off;
                    blk_off += sp.len as usize;
                    if sub != SUB_FULL_BLOCK {
                        let sub_lo = (sub as usize) << SUB_SHIFT;
                        let sub_hi = ((sub as usize) + 1) << SUB_SHIFT;
                        if blk_off <= sub_lo || cur_blk_off >= sub_hi {
                            continue;
                        }
                    }
                    if ov.tombstones.contains(&sp.file_id) {
                        continue;
                    }
                    let entry = &index.files[sp.file_id as usize];
                    let rel_path = ov
                        .path_overrides
                        .get(&sp.file_id)
                        .map(PathBuf::as_path)
                        .unwrap_or(&entry.rel_path);
                    let doc_holder;
                    let mmap_holder;
                    let override_path = ov.path_overrides.get(&sp.file_id);
                    let full_slice: &[u8] = if entry.kind.is_document() {
                        doc_holder = index.get_doc_bytes_at(sp.file_id, rel_path, entry.kind)?;
                        doc_holder.as_slice()
                    } else if override_path.is_some() {
                        mmap_holder = index.get_plain_mmap_at(sp.file_id, rel_path)?;
                        mmap_holder.as_slice()
                    } else {
                        mmap_holder = index.get_plain_mmap_base(sp.file_id, rel_path)?;
                        mmap_holder.as_slice()
                    };
                    let span_bytes =
                        &full_slice[sp.start as usize..(sp.start as usize + sp.len as usize)];
                    let Some((win_start, win_end)) =
                        compute_span_sub_window(span_bytes, cur_blk_off, sub)
                    else {
                        continue;
                    };
                    let count_entry = snippets_per_file.entry(sp.file_id).or_default();
                    let rem_for_file = self.max_snippets_per_file.saturating_sub(*count_entry);
                    if rem_for_file == 0 {
                        continue;
                    }
                    let scan_slice = &span_bytes[win_start..win_end];
                    let mut tmp = Vec::with_capacity(4);
                    HyperIndex::verify_slice_literal(
                        scan_slice,
                        sp.file_id,
                        if win_start == 0 { sp.start_line } else { 0 },
                        block.is_pure_ascii,
                        block.has_special_fold,
                        qbytes,
                        q_ascii,
                        self.case_sensitive,
                        &exact_matcher,
                        rem_for_file,
                        &mut tmp,
                        None,
                    );
                    let base_line = if win_start > 0 && !tmp.is_empty() {
                        base_line_at_offset(span_bytes, sp.start_line, sp.line_count, win_start)
                    } else {
                        0
                    };
                    for mut h in tmp {
                        if win_start > 0 {
                            h.line_number += base_line;
                        }
                        let raw_line = extract_line_at(
                            scan_slice,
                            h.line_number,
                            if win_start == 0 {
                                sp.start_line
                            } else {
                                base_line
                            },
                        );
                        hits.push(IncrementalHit {
                            file_id: sp.file_id,
                            rel_path: rel_path.to_path_buf(),
                            kind: entry.kind,
                            line_number: h.line_number,
                            byte_offset_in_line: h.byte_offset_in_line,
                            raw_line,
                        });
                        *count_entry += 1;
                        if hits.len() >= self.max_hits {
                            hit_cap_reached = true;
                            break 'blocks;
                        }
                    }
                }
            }
        }

        let is_complete = !hit_cap_reached;
        let cand_len = candidate_blocks.len();
        self.stack.push(IncrementalFrame {
            query: query.to_string(),
            hits: hits.clone(),
            is_complete,
            candidate_blocks: cand_len,
        });

        Ok(IncrementalUpdate {
            query: query.to_string(),
            hits,
            is_complete,
            used_prefix_narrowing: false,
            used_history_cache: false,
            candidate_blocks: cand_len,
            elapsed: t0.elapsed(),
        })
    }
}

pub struct IncrementalSearchSession<'a> {
    index: &'a HyperIndex,
    state: OwnedIncrementalState,
}

impl<'a> IncrementalSearchSession<'a> {
    pub fn new(index: &'a HyperIndex, case_sensitive: bool, max_hits: usize) -> Self {
        let mut state = OwnedIncrementalState::new(case_sensitive, max_hits);
        state.seen_overlay_gen = index.overlay_generation();
        Self { index, state }
    }

    pub fn clear(&mut self) {
        self.state.clear();
    }

    pub fn update_query(&mut self, query: &str) -> Result<IncrementalUpdate> {
        self.state.update_query(self.index, query)
    }
}

fn extract_line_at(span_bytes: &[u8], target_line: u32, start_line: u32) -> String {
    let mut cur = start_line;
    let mut pos = 0_usize;
    while pos < span_bytes.len() && cur < target_line {
        match simd::memchr(&span_bytes[pos..], b'\n') {
            Some(rel) => {
                pos += rel + 1;
                cur += 1;
            }
            None => return String::new(),
        }
    }
    let end = match simd::memchr(&span_bytes[pos..], b'\n') {
        Some(rel) => pos + rel,
        None => span_bytes.len(),
    };
    let mut ce = end;
    if ce > pos && span_bytes[ce - 1] == b'\r' {
        ce -= 1;
    }
    String::from_utf8_lossy(&span_bytes[pos..ce]).into_owned()
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn record_hit(
    file_id: u32,
    line_number: u32,
    byte_offset_in_line: u32,
    limits: Option<SearchLimits>,
    seen_files: &mut HashSet<u32>,
    snippets_per_file: &mut HashMap<u32, usize>,
    matched_locations_seen: &mut usize,
    hits: &mut Vec<SearchHit>,
    stop: &mut bool,
) {
    *matched_locations_seen += 1;
    seen_files.insert(file_id);
    let count = snippets_per_file.entry(file_id).or_default();
    if limits.is_none_or(|l| *count < l.max_snippets_per_file) {
        hits.push(SearchHit {
            file_id,
            line_number,
            byte_offset_in_line,
        });
        *count += 1;
    }
    if let Some(l) = limits {
        *stop = seen_files.len() >= l.max_files || *matched_locations_seen >= l.max_matches_seen;
    }
}
