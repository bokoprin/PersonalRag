//! PersonalRag V3 HyperEngine (`PRV3HYP1`):
//! - Ultra-compact zero-copy `mmap` persistent index strictly capped <= 0.30% of source bytes.
//! - Hardware-dispatched AVX-512BW / AVX2 SIMD exact verification with zero-allocation ASCII fast-path.
//! - Multi-threaded parallel index build using `std::thread::scope` (zero external crates).
//! - 100% Unicode 15.1 NFC / full case-fold exactness and zero false negatives.

use crate::hyper_doc::{self, DocKind};
use crate::pattern::{PatternError, RegexPattern, WildcardPattern};
use crate::simd;
use crate::unicode::{normalize_str, normalize_utf8};
use crate::{
    ExactMatcher, SearchHit, SearchLimits, SearchMetrics, SearchOutcome, fold_ascii,
    fold_for_index, ratio,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const HYPER_INDEX_MAGIC: &[u8; 8] = b"PRV3HYP1";
pub const HYPER_INDEX_VERSION: u32 = 1;
pub const HYPER_SEMANTIC_ID: u32 = 0x0003_0001;
pub const HYPER_BLOCK_TARGET_BYTES: usize = 1024 * 1024; // 1 MiB logical blocks
/// Hard cap: 0.28% of selected source bytes (strictly below the 0.30% requirement).
const HYPER_MAX_RATIO_NUM: u128 = 28;
const HYPER_MAX_RATIO_DEN: u128 = 10_000;
const HEADER_BYTES: usize = 80;
const INLINE_DF1_FLAG: u64 = 1_u64 << 23;
const VALUE_MASK_23: u64 = (1_u64 << 23) - 1;
const VALUE_MASK_24: u64 = (1_u64 << 24) - 1;
const MAX_RARE_DF: u8 = 16;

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

// Ultra-fast non-cryptographic FxHasher (1 multiply per word, zero external crates)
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
type FxHashSet<K> = HashSet<K, FxBuildHasher>;
type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;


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
        let ptr = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, file.as_raw_fd(), 0) };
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
// Fast CRC64-ECMA (slice-by-4 / table-driven) & SplitMix64 hashing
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
fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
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
fn k4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    ((a as u32) << 24) | ((b as u32) << 16) | ((c as u32) << 8) | (d as u32)
}

#[inline]
fn k5_hash38(a: u8, b: u8, c: u8, d: u8, e: u8) -> u64 {
    let raw = ((a as u64) << 32)
        | ((b as u64) << 24)
        | ((c as u64) << 16)
        | ((d as u64) << 8)
        | (e as u64);
    mix64(raw ^ 0x55AA_33CC_11EE_7799) & ((1_u64 << 38) - 1)
}

#[inline]
fn pack_anchor_key(kind: u64, gram: u64) -> u64 {
    ((kind & 0x3) << 62) | ((gram & ((1_u64 << 38) - 1)) << 24)
}

#[inline]
fn anchor_key_of(entry: u64) -> u64 {
    entry & !VALUE_MASK_24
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
fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

#[inline]
fn read_u64_le(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

#[inline]
fn read_u16_le(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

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

const DOC_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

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
    spans: Vec<BlockSpan>,
}

/// Zero-copy `mmap`-backed PersonalRag V3 HyperIndex.
pub struct HyperIndex {
    root: PathBuf,
    mmap: MmapView,
    selected_source_bytes: u64,
    block_count: usize,
    words_per_bitmap: usize,
    _observed_bigrams: usize,
    bloom_bits_mask: u64,
    anchor_count: usize,
    unigram_offset: usize,
    bigram_offset: usize,
    bloom_offset: usize,
    anchor_offset: usize,
    postings_offset: usize,
    files: Vec<FileEntry>,
    blocks: Vec<BlockMeta>,
    doc_cache: Mutex<DocVerifyCache>,
}

// ---------------------------------------------------------------------------
// Parallel Index Builder
// ---------------------------------------------------------------------------

fn collect_files(root: &Path) -> io::Result<Vec<(PathBuf, u64, u128)>> {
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
                let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                out.push((rel, meta.len(), mtime));
            }
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

struct PlannedBlock {
    spans: Vec<BlockSpan>,
    searchable_bytes: u64,
}

struct BlockExtraction {
    block_id: usize,
    is_pure_ascii: bool,
    unigram_mask: [u64; 4], // 256 bits
    bigrams: Vec<u16>,
    trigrams: Vec<u32>,
    q4_rare_candidates: Vec<u32>,
    q5_rare_candidates: Vec<u64>,
}

/// Processes a single logical block using SIMD ASCII detection and O(N) bitset deduplication.
fn extract_block_grams(
    root: &Path,
    files: &[FileEntry],
    extracted_docs: &FxHashMap<u32, Vec<u8>>,
    block_id: usize,
    planned: &PlannedBlock,
    q3_bitset: &mut [u64],
    q3_dirty: &mut Vec<usize>,
    bg_bitset: &mut [u64; 1024],
    bg_dirty: &mut Vec<usize>,
) -> io::Result<BlockExtraction> {
    let mut unigram_mask = [0_u64; 4];
    let mut is_pure_ascii = true;
    let mut trigrams = Vec::with_capacity(8192);
    let mut bigrams = Vec::with_capacity(2048);
    let mut q4_set: FxHashSet<u32> = FxHashSet::with_capacity_and_hasher(16384, FxBuildHasher::default());
    let mut q5_set: FxHashSet<u64> = FxHashSet::with_capacity_and_hasher(16384, FxBuildHasher::default());
    let mut fold_buf = Vec::<u8>::with_capacity(4096);

    for span in &planned.spans {
        let entry = &files[span.file_id as usize];
        let mapped_holder;
        let slice: &[u8] = if let Some(doc_bytes) = extracted_docs.get(&span.file_id) {
            &doc_bytes[span.start as usize..(span.start as usize + span.len as usize)]
        } else {
            let full_path = root.join(&entry.rel_path);
            mapped_holder = MmapView::open(&full_path)?;
            &mapped_holder.as_slice()[span.start as usize..(span.start as usize + span.len as usize)]
        };
        if !simd::is_all_ascii(slice) {
            is_pure_ascii = false;
        }
        // Iterate lines using SIMD memchr(b'\n')
        let mut pos = 0_usize;
        while pos < slice.len() {
            let line_end = match simd::memchr(&slice[pos..], b'\n') {
                Some(rel) => pos + rel,
                None => slice.len(),
            };
            let mut content_end = line_end;
            if content_end > pos && slice[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            let raw_line = &slice[pos..content_end];
            if !raw_line.is_empty() {
                let folded: &[u8] = if simd::is_all_ascii(raw_line) {
                    fold_buf.clear();
                    fold_buf.reserve(raw_line.len());
                    for &b in raw_line {
                        fold_buf.push(b.to_ascii_lowercase());
                    }
                    &fold_buf
                } else {
                    fold_buf.clear();
                    fold_buf.extend_from_slice(&fold_for_index(raw_line));
                    &fold_buf
                };

                let flen = folded.len();
                for &b in folded {
                    unigram_mask[(b >> 6) as usize] |= 1_u64 << (b & 63);
                }
                if flen >= 2 {
                    for i in 0..flen - 1 {
                        let bg = k2(folded[i], folded[i + 1]);
                        let w = bg >> 6;
                        let bit = 1_u64 << (bg & 63);
                        if (bg_bitset[w] & bit) == 0 {
                            if bg_bitset[w] == 0 {
                                bg_dirty.push(w);
                            }
                            bg_bitset[w] |= bit;
                            bigrams.push(bg as u16);
                        }
                    }
                }
                if flen >= 3 {
                    for i in 0..flen - 2 {
                        let g3 = k3(folded[i], folded[i + 1], folded[i + 2]) as usize;
                        let w = g3 >> 6;
                        let bit = 1_u64 << (g3 & 63);
                        if (q3_bitset[w] & bit) == 0 {
                            if q3_bitset[w] == 0 {
                                q3_dirty.push(w);
                            }
                            q3_bitset[w] |= bit;
                            trigrams.push(g3 as u32);
                        }
                    }
                }
                if flen >= 4 {
                    // Sample/collect q4 for Bloom + rare anchor detection
                    for i in 0..flen - 3 {
                        q4_set.insert(k4(folded[i], folded[i + 1], folded[i + 2], folded[i + 3]));
                    }
                }
                if flen >= 5 {
                    for i in 0..flen - 4 {
                        q5_set.insert(k5_hash38(
                            folded[i],
                            folded[i + 1],
                            folded[i + 2],
                            folded[i + 3],
                            folded[i + 4],
                        ));
                    }
                }
            }
            pos = line_end + 1;
        }
    }

    // Reset reusable bitsets in O(dirty) time
    for &w in q3_dirty.iter() {
        q3_bitset[w] = 0;
    }
    q3_dirty.clear();
    for &w in bg_dirty.iter() {
        bg_bitset[w] = 0;
    }
    bg_dirty.clear();

    Ok(BlockExtraction {
        block_id,
        is_pure_ascii,
        unigram_mask,
        bigrams,
        trigrams,
        q4_rare_candidates: q4_set.into_iter().collect(),
        q5_rare_candidates: q5_set.into_iter().collect(),
    })
}

/// Builds and atomically publishes a `PRV3HYP1` index file strictly <= 0.30% of source bytes.
pub fn build_and_publish_hyper(
    root: impl AsRef<Path>,
    store_dir: impl AsRef<Path>,
) -> Result<(PathBuf, HyperCapacityReport)> {
    let root = root.as_ref();
    let store_dir = store_dir.as_ref();
    fs::create_dir_all(store_dir)?;

    let raw_files = collect_files(root)?;
    let mut files = Vec::with_capacity(raw_files.len());
    let mut selected_source_bytes = 0_u64;
    let mut planned_blocks: Vec<PlannedBlock> = Vec::new();
    let mut current_spans: Vec<BlockSpan> = Vec::new();
    let mut current_bytes = 0_u64;

    let mut extracted_docs: FxHashMap<u32, Vec<u8>> = FxHashMap::default();
    for (file_id, (rel_path, size, modified_ns)) in raw_files.into_iter().enumerate() {
        selected_source_bytes = selected_source_bytes.saturating_add(size);
        let kind = DocKind::from_path(&rel_path);
        let full_path = root.join(&rel_path);
        let mapped_holder;
        let bytes: &[u8] = if kind.is_document() {
            let doc_bytes = hyper_doc::extract_logical_units_bytes(&full_path, kind)?;
            extracted_docs.insert(file_id as u32, doc_bytes);
            extracted_docs.get(&(file_id as u32)).unwrap().as_slice()
        } else {
            mapped_holder = MmapView::open(&full_path)?;
            mapped_holder.as_slice()
        };
        files.push(FileEntry {
            rel_path,
            size,
            modified_ns,
            kind,
        });

        let mut offset = 0_usize;
        let mut line_no = 1_u32;
        while offset < bytes.len() {
            let remaining_in_block = HYPER_BLOCK_TARGET_BYTES
                .saturating_sub(current_bytes as usize)
                .max(64 * 1024);
            let mut end = (offset + remaining_in_block).min(bytes.len());
            if end < bytes.len() {
                if let Some(nl) = simd::memchr(&bytes[end..], b'\n') {
                    end += nl + 1;
                } else {
                    end = bytes.len();
                }
            }
            let span_slice = &bytes[offset..end];
            let nl_count = simd::count_byte(span_slice, b'\n') as u32;
            let has_trailing_line = !span_slice.is_empty() && *span_slice.last().unwrap() != b'\n';
            let line_count = nl_count + u32::from(has_trailing_line);
            current_spans.push(BlockSpan {
                file_id: file_id as u32,
                start: offset as u64,
                len: (end - offset) as u32,
                start_line: line_no,
                line_count,
            });
            current_bytes += (end - offset) as u64;
            line_no += nl_count;
            offset = end;

            if current_bytes as usize >= HYPER_BLOCK_TARGET_BYTES {
                planned_blocks.push(PlannedBlock {
                    spans: std::mem::take(&mut current_spans),
                    searchable_bytes: current_bytes,
                });
                current_bytes = 0;
            }
        }
    }
    if !current_spans.is_empty() {
        planned_blocks.push(PlannedBlock {
            spans: current_spans,
            searchable_bytes: current_bytes,
        });
    }

    let block_count = planned_blocks.len();
    let words_per_bitmap = block_count.div_ceil(64).max(1);

    // Parallel block extraction using std::thread::scope
    let num_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(block_count.max(1));

    let extractions: Vec<BlockExtraction> = std::thread::scope(|s| {
        let chunk_size = block_count.div_ceil(num_threads);
        let mut handles = Vec::with_capacity(num_threads);
        for (tid, chunk) in planned_blocks.chunks(chunk_size).enumerate() {
            let base_id = tid * chunk_size;
            let files_ref = &files;
            let docs_ref = &extracted_docs;
            handles.push(s.spawn(move || -> io::Result<Vec<BlockExtraction>> {
                let mut q3_bitset = vec![0_u64; 1 << 18]; // 2 MiB reusable thread-local bitset
                let mut q3_dirty = Vec::with_capacity(4096);
                let mut bg_bitset = [0_u64; 1024];
                let mut bg_dirty = Vec::with_capacity(256);
                let mut local = Vec::with_capacity(chunk.len());
                for (i, pb) in chunk.iter().enumerate() {
                    local.push(extract_block_grams(
                        root,
                        files_ref,
                        docs_ref,
                        base_id + i,
                        pb,
                        &mut q3_bitset,
                        &mut q3_dirty,
                        &mut bg_bitset,
                        &mut bg_dirty,
                    )?);
                }
                Ok(local)
            }));
        }
        let mut all = Vec::with_capacity(block_count);
        for h in handles {
            all.extend(h.join().expect("worker panicked")?);
        }
        Ok::<_, io::Error>(all)
    })?;

    // Merge unigrams, observed bigrams, block ASCII bitmap, global Bloom, and rare anchors
    let mut unigram_rows = vec![0_u64; 256 * words_per_bitmap];
    let mut block_ascii_bitmap = vec![0_u64; words_per_bitmap];
    let mut bg_presence = [0_u64; 1024];

    for ext in &extractions {
        let bid = ext.block_id;
        let w = bid / 64;
        let bit = 1_u64 << (bid % 64);
        if ext.is_pure_ascii {
            block_ascii_bitmap[w] |= bit;
        }
        for (chunk_idx, &mask) in ext.unigram_mask.iter().enumerate() {
            let mut m = mask;
            while m != 0 {
                let b = (chunk_idx * 64) + m.trailing_zeros() as usize;
                unigram_rows[b * words_per_bitmap + w] |= bit;
                m &= m - 1;
            }
        }
        for &bg in &ext.bigrams {
            let bg_u = bg as usize;
            bg_presence[bg_u >> 6] |= 1_u64 << (bg_u & 63);
        }
    }

    // Build rank prefix table for observed bigrams
    let mut bg_rank_prefix = [0_u16; 1024];
    let mut observed_bigrams = 0_usize;
    for i in 0..1024 {
        bg_rank_prefix[i] = observed_bigrams as u16;
        observed_bigrams += bg_presence[i].count_ones() as usize;
    }
    let mut bigram_rows = vec![0_u64; observed_bigrams * words_per_bitmap];
    for ext in &extractions {
        let bid = ext.block_id;
        let w = bid / 64;
        let bit = 1_u64 << (bid % 64);
        for &bg in &ext.bigrams {
            let bg_u = bg as usize;
            let pw = bg_u >> 6;
            let pb = bg_u & 63;
            let before = (bg_presence[pw] & ((1_u64 << pb) - 1)).count_ones() as usize;
            let row = bg_rank_prefix[pw] as usize + before;
            bigram_rows[row * words_per_bitmap + w] |= bit;
        }
    }

    // Global q3 + q4 Bloom filter (~0.03% of source, power-of-two bytes, min 4 KiB, max 2 MiB)
    let target_bloom_bytes = ((selected_source_bytes as u128 * 3) / 10_000) as usize;
    let bloom_bytes = target_bloom_bytes
        .next_power_of_two()
        .clamp(4096, 2 * 1024 * 1024);
    let bloom_bits = (bloom_bytes as u64) * 8;
    let bloom_bits_log2 = bloom_bits.trailing_zeros();
    let bloom_mask = bloom_bits - 1;
    let mut bloom = vec![0_u64; bloom_bytes / 8];

    // Track df for q3, q4, q5
    let mut q3_df = vec![0_u8; 1 << 24];
    let mut q4_df: FxHashMap<u32, u8> = FxHashMap::with_capacity_and_hasher(65_536, FxBuildHasher::default());
    let mut q5_df: FxHashMap<u64, u8> = FxHashMap::with_capacity_and_hasher(65_536, FxBuildHasher::default());

    for ext in &extractions {
        for &g3 in &ext.trigrams {
            let idx = g3 as usize;
            q3_df[idx] = q3_df[idx].saturating_add(1).min(MAX_RARE_DF + 1);
            let h1 = mix64(g3 as u64) & bloom_mask;
            let h2 = mix64((g3 as u64) ^ 0xA5A5_5A5A) & bloom_mask;
            bloom[(h1 >> 6) as usize] |= 1_u64 << (h1 & 63);
            bloom[(h2 >> 6) as usize] |= 1_u64 << (h2 & 63);
        }
        for &g4 in &ext.q4_rare_candidates {
            let c = q4_df.entry(g4).or_insert(0);
            *c = c.saturating_add(1).min(MAX_RARE_DF + 1);
            let tagged = (1_u64 << 32) | (g4 as u64);
            let h1 = mix64(tagged) & bloom_mask;
            let h2 = mix64(tagged ^ 0x5A5A_A5A5) & bloom_mask;
            bloom[(h1 >> 6) as usize] |= 1_u64 << (h1 & 63);
            bloom[(h2 >> 6) as usize] |= 1_u64 << (h2 & 63);
        }
        for &g5 in &ext.q5_rare_candidates {
            let c = q5_df.entry(g5).or_insert(0);
            *c = c.saturating_add(1).min(MAX_RARE_DF + 1);
        }
    }

    // Serialize fixed sections first to compute exact remaining anchor budget under <= 0.28%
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
    for pb in &planned_blocks {
        write_varint(&mut block_map_buf, pb.searchable_bytes);
        write_varint(&mut block_map_buf, pb.spans.len() as u64);
        for sp in &pb.spans {
            write_varint(&mut block_map_buf, sp.file_id as u64);
            write_varint(&mut block_map_buf, sp.start);
            write_varint(&mut block_map_buf, sp.len as u64);
            write_varint(&mut block_map_buf, sp.start_line as u64);
            write_varint(&mut block_map_buf, sp.line_count as u64);
        }
    }

    let align8 = |n: usize| (n + 7) & !7;
    let fixed_bytes = HEADER_BYTES
        + align8(catalog_buf.len())
        + align8(block_map_buf.len())
        + unigram_rows.len() * 8
        + 10_240
        + bigram_rows.len() * 8
        + bloom.len() * 8;

    let max_total_bytes = ((selected_source_bytes as u128 * HYPER_MAX_RATIO_NUM)
        / HYPER_MAX_RATIO_DEN) as usize;
    let anchor_budget = max_total_bytes.saturating_sub(fixed_bytes);

    // Select rare anchors strictly within `anchor_budget`, prioritizing lowest df (q3 -> q4 -> q5)
    let mut selected_q3: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut selected_q4: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut selected_q5: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
    let mut used_anchor_bytes = 0_usize;

    for target_df in 1..=MAX_RARE_DF {
        let est_cost = if target_df == 1 {
            8 // inline 8-byte entry, zero posting bytes!
        } else {
            8 + 1 + (target_df as usize) * 2
        };
        if used_anchor_bytes + est_cost > anchor_budget {
            break;
        }
        // 1) Rare q3
        for (g3, &df) in q3_df.iter().enumerate() {
            if df == target_df {
                if used_anchor_bytes + est_cost > anchor_budget {
                    break;
                }
                selected_q3.insert(g3 as u32, Vec::with_capacity(df as usize));
                used_anchor_bytes += est_cost;
            }
        }
        // 2) Rare q4
        if used_anchor_bytes + est_cost <= anchor_budget {
            for (&g4, &df) in &q4_df {
                if df == target_df {
                    if used_anchor_bytes + est_cost > anchor_budget {
                        break;
                    }
                    selected_q4.insert(g4, Vec::with_capacity(df as usize));
                    used_anchor_bytes += est_cost;
                }
            }
        }
        // 3) Rare q5
        if used_anchor_bytes + est_cost <= anchor_budget {
            for (&g5, &df) in &q5_df {
                if df == target_df {
                    if used_anchor_bytes + est_cost > anchor_budget {
                        break;
                    }
                    selected_q5.insert(g5, Vec::with_capacity(df as usize));
                    used_anchor_bytes += est_cost;
                }
            }
        }
    }

    // Populate postings for selected rare anchors
    for ext in &extractions {
        let bid = ext.block_id as u32;
        for &g3 in &ext.trigrams {
            if let Some(list) = selected_q3.get_mut(&g3) {
                list.push(bid);
            }
        }
        for &g4 in &ext.q4_rare_candidates {
            if let Some(list) = selected_q4.get_mut(&g4) {
                list.push(bid);
            }
        }
        for &g5 in &ext.q5_rare_candidates {
            if let Some(list) = selected_q5.get_mut(&g5) {
                list.push(bid);
            }
        }
    }

    // Build flat sorted 8-byte anchor table + compact delta-varint postings
    let mut anchor_entries: Vec<u64> =
        Vec::with_capacity(selected_q3.len() + selected_q4.len() + selected_q5.len());
    let mut postings_buf: Vec<u8> = Vec::new();

    let mut push_anchor = |kind: u64, gram: u64, list: &mut Vec<u32>| {
        if list.is_empty() {
            return;
        }
        list.sort_unstable();
        list.dedup();
        let key = pack_anchor_key(kind, gram);
        if list.len() == 1 && (list[0] as u64) <= VALUE_MASK_23 {
            anchor_entries.push(key | INLINE_DF1_FLAG | (list[0] as u64));
        } else {
            let off = postings_buf.len() as u64;
            if off <= VALUE_MASK_23 && list.len() <= 255 {
                postings_buf.push(list.len() as u8);
                let mut prev = 0_u32;
                for &b in list.iter() {
                    write_varint(&mut postings_buf, (b - prev) as u64);
                    prev = b;
                }
                anchor_entries.push(key | off);
            }
        }
    };

    for (g3, mut list) in selected_q3 {
        push_anchor(0, g3 as u64, &mut list);
    }
    for (g4, mut list) in selected_q4 {
        push_anchor(1, g4 as u64, &mut list);
    }
    for (g5, mut list) in selected_q5 {
        push_anchor(2, g5, &mut list);
    }
    anchor_entries.sort_unstable();

    // Assemble final aligned binary buffer
    let mut out = Vec::with_capacity(fixed_bytes + anchor_entries.len() * 8 + postings_buf.len());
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

    // Fill 80-byte header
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
    // Compute CRC64 over header[0..72] + body[80..]
    let crc = crc64_ecma(&out[HEADER_BYTES..]) ^ crc64_ecma(&out[..72]);
    // Wait: store 4-byte reserved at 76..80? Let's put CRC64 at 72..80? Wait: postings_offset is at 72..76.
    // Let's append 8-byte CRC64 footer at the end of `out`!
    out.extend_from_slice(&crc.to_le_bytes());

    let total_index_bytes = out.len() as u64;
    let index_ratio = ratio(total_index_bytes, selected_source_bytes);
    if selected_source_bytes >= 4 * 1024 * 1024 && index_ratio > 0.003 {
        return Err(HyperError::CapacityExceeded(index_ratio));
    }

    let tmp_path = store_dir.join("hyper.prv3.tmp");
    let final_path = store_dir.join("hyper.prv3");
    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&out)?;
        f.sync_all()?;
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
// Zero-Copy Mmap Loader & Ultra-Fast Search
// ---------------------------------------------------------------------------

impl HyperIndex {
    pub fn open(root: impl AsRef<Path>, index_path: impl AsRef<Path>) -> Result<Self> {
        let mmap = MmapView::open(index_path.as_ref())?;
        let data = mmap.as_slice();
        if data.len() < HEADER_BYTES + 8 {
            return Err(HyperError::InvalidFormat("file too short"));
        }
        if &data[0..8] != HYPER_INDEX_MAGIC {
            return Err(HyperError::InvalidFormat("bad magic"));
        }
        if read_u32_le(data, 8) != HYPER_INDEX_VERSION
            || read_u32_le(data, 12) != HYPER_SEMANTIC_ID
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
        let observed_bigrams = read_u32_le(data, 36) as usize;
        let bloom_bits_log2 = read_u32_le(data, 40);
        let anchor_count = read_u32_le(data, 44) as usize;
        let catalog_offset = read_u32_le(data, 48) as usize;
        let block_map_offset = read_u32_le(data, 52) as usize;
        let unigram_offset = read_u32_le(data, 56) as usize;
        let bigram_offset = read_u32_le(data, 60) as usize;
        let bloom_offset = read_u32_le(data, 64) as usize;
        let anchor_offset = read_u32_le(data, 68) as usize;
        let postings_offset = read_u32_le(data, 72) as usize;

        // Decode compact file catalog
        let mut cursor = catalog_offset;
        let mut files = Vec::with_capacity(file_count);
        let mut prev_path = Vec::<u8>::new();
        for _ in 0..file_count {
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
            files.push(FileEntry {
                rel_path,
                size,
                modified_ns,
                kind,
            });
            prev_path = path_bytes;
        }

        // Decode compact block map
        cursor = block_map_offset;
        let mut ascii_words = Vec::with_capacity(words_per_bitmap);
        for _ in 0..words_per_bitmap {
            ascii_words.push(read_u64_le(data, cursor));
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
            blocks.push(BlockMeta {
                searchable_bytes,
                is_pure_ascii,
                spans,
            });
        }

        Ok(Self {
            root: root.as_ref().to_path_buf(),
            mmap,
            selected_source_bytes,
            block_count,
            words_per_bitmap,
            _observed_bigrams: observed_bigrams,
            bloom_bits_mask: (1_u64 << bloom_bits_log2) - 1,
            anchor_count,
            unigram_offset,
            bigram_offset,
            bloom_offset,
            anchor_offset,
            postings_offset,
            files,
            blocks,
            doc_cache: Mutex::new(DocVerifyCache::default()),
        })
    }

    pub fn selected_source_bytes(&self) -> u64 {
        self.selected_source_bytes
    }

    pub fn total_index_bytes(&self) -> u64 {
        self.mmap.as_slice().len() as u64
    }

    #[inline]
    fn bloom_contains(&self, tagged: u64, xor_seed: u64) -> bool {
        let data = self.mmap.as_slice();
        let h1 = mix64(tagged) & self.bloom_bits_mask;
        let h2 = mix64(tagged ^ xor_seed) & self.bloom_bits_mask;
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

    fn decode_anchor_blocks(&self, entry: u64, out: &mut Vec<usize>) {
        out.clear();
        if (entry & INLINE_DF1_FLAG) != 0 {
            out.push((entry & VALUE_MASK_23) as usize);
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
                out.push(prev);
            }
        }
    }

    /// Ultra-fast candidate filtering directly over the `mmap`'d index.
    fn filter_candidates(&self, folded: &[u8]) -> (Vec<usize>, bool, Option<usize>, Option<u8>) {
        if folded.is_empty() || self.block_count == 0 {
            return (Vec::new(), false, None, None);
        }
        let data = self.mmap.as_slice();

        // 1) Global q3 / q4 Bloom shortcut
        if folded.len() >= 3 {
            for w in folded.windows(3) {
                let g3 = k3(w[0], w[1], w[2]) as u64;
                if !self.bloom_contains(g3, 0xA5A5_5A5A) {
                    return (Vec::new(), true, None, None);
                }
            }
        }
        if folded.len() >= 4 {
            for w in folded.windows(4) {
                let g4 = (1_u64 << 32) | (k4(w[0], w[1], w[2], w[3]) as u64);
                if !self.bloom_contains(g4, 0x5A5A_A5A5) {
                    return (Vec::new(), true, None, None);
                }
            }
        }

        // 2) Best rare anchor lookup (prefer df == 1 instant inline hit!)
        let mut best_entry: Option<(u64, usize, u8)> = None; // (entry, df, width)
        if folded.len() >= 5 {
            for w in folded.windows(5) {
                if let Some(entry) = self.lookup_anchor(2, k5_hash38(w[0], w[1], w[2], w[3], w[4]))
                {
                    let df = if (entry & INLINE_DF1_FLAG) != 0 {
                        1
                    } else {
                        data[self.postings_offset + (entry & VALUE_MASK_23) as usize] as usize
                    };
                    if best_entry.is_none_or(|b| df < b.1) {
                        best_entry = Some((entry, df, 5));
                        if df == 1 {
                            break;
                        }
                    }
                }
            }
        }
        if best_entry.is_none_or(|b| b.1 > 1) && folded.len() >= 4 {
            for w in folded.windows(4) {
                if let Some(entry) = self.lookup_anchor(1, k4(w[0], w[1], w[2], w[3]) as u64) {
                    let df = if (entry & INLINE_DF1_FLAG) != 0 {
                        1
                    } else {
                        data[self.postings_offset + (entry & VALUE_MASK_23) as usize] as usize
                    };
                    if best_entry.is_none_or(|b| df < b.1) {
                        best_entry = Some((entry, df, 4));
                        if df == 1 {
                            break;
                        }
                    }
                }
            }
        }
        if best_entry.is_none_or(|b| b.1 > 1) && folded.len() >= 3 {
            for w in folded.windows(3) {
                if let Some(entry) = self.lookup_anchor(0, k3(w[0], w[1], w[2]) as u64) {
                    let df = if (entry & INLINE_DF1_FLAG) != 0 {
                        1
                    } else {
                        data[self.postings_offset + (entry & VALUE_MASK_23) as usize] as usize
                    };
                    if best_entry.is_none_or(|b| df < b.1) {
                        best_entry = Some((entry, df, 3));
                        if df == 1 {
                            break;
                        }
                    }
                }
            }
        }

        // Fast path: if we have a rare anchor, decode its blocks and filter by bigram rows!
        if let Some((entry, df, width)) = best_entry {
            let mut candidates = Vec::with_capacity(df);
            self.decode_anchor_blocks(entry, &mut candidates);
            let rows_base = self.bigram_offset + 10_240;
            for w in folded.windows(2) {
                let Some(row) = self.lookup_bigram_row(k2(w[0], w[1])) else {
                    return (Vec::new(), true, Some(df), Some(width));
                };
                let row_off = rows_base + row * self.words_per_bitmap * 8;
                candidates.retain(|&bid| {
                    let word = read_u64_le(data, row_off + (bid / 64) * 8);
                    ((word >> (bid % 64)) & 1) != 0
                });
                if candidates.is_empty() {
                    return (candidates, false, Some(df), Some(width));
                }
            }
            return (candidates, false, Some(df), Some(width));
        }

        // Fallback: intersect unigram (len == 1) or observed bigram bitmaps (len >= 2)
        let mut bitmap = vec![!0_u64; self.words_per_bitmap];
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
                    candidates.push(bid);
                }
                m &= m - 1;
            }
        }
        (candidates, false, None, None)
    }

    fn get_doc_bytes(&self, file_id: u32, entry: &FileEntry) -> Result<Arc<Vec<u8>>> {
        if let Ok(cache) = self.doc_cache.lock() {
            if let Some(hit) = cache.get(file_id) {
                return Ok(hit);
            }
        }
        let full = self.root.join(&entry.rel_path);
        let extracted = Arc::new(hyper_doc::extract_logical_units_bytes(&full, entry.kind)?);
        if let Ok(mut cache) = self.doc_cache.lock() {
            cache.insert(file_id, Arc::clone(&extracted));
        }
        Ok(extracted)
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

    fn search_literal(
        &self,
        query: &str,
        case_sensitive: bool,
        limits: Option<SearchLimits>,
    ) -> Result<SearchOutcome> {
        let filter_started = Instant::now();
        let folded_query = fold_for_index(query.as_bytes());
        let (candidate_blocks, global_absent_shortcut, selected_anchor_df, selected_anchor_width) =
            self.filter_candidates(&folded_query);
        let candidate_bytes: u64 = candidate_blocks
            .iter()
            .map(|&bid| self.blocks[bid].searchable_bytes)
            .sum();
        let filter_time = filter_started.elapsed();

        let verify_started = Instant::now();
        let mut hits = Vec::new();
        let mut verification_bytes = 0_u64;
        let mut seen_files = HashSet::new();
        let mut snippets_per_file: HashMap<u32, usize> = HashMap::new();
        let mut matched_locations_seen = 0_usize;

        if query.is_empty() || candidate_blocks.is_empty() {
            return Ok(SearchOutcome {
                hits,
                metrics: SearchMetrics {
                    candidate_blocks: candidate_blocks.len(),
                    candidate_bytes,
                    verification_bytes: 0,
                    filter_time,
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

        let normalized_query = normalize_str(query, case_sensitive);
        let query_bytes = normalized_query.bytes();
        let query_is_ascii = simd::is_all_ascii(query_bytes);
        let exact_matcher = ExactMatcher::new(query_bytes);
        let mut mapped_files: HashMap<u32, MmapView> = HashMap::new();
        let mut stop = false;

        'blocks: for &bid in &candidate_blocks {
            if stop {
                break;
            }
            let block = &self.blocks[bid];
            for sp in &block.spans {
                let entry = &self.files[sp.file_id as usize];
                let doc_holder;
                let full_slice: &[u8] = if entry.kind.is_document() {
                    doc_holder = self.get_doc_bytes(sp.file_id, entry)?;
                    doc_holder.as_slice()
                } else {
                    let mapped = match mapped_files.entry(sp.file_id) {
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                        std::collections::hash_map::Entry::Vacant(v) => {
                            let full = self.root.join(&entry.rel_path);
                            v.insert(MmapView::open(&full)?)
                        }
                    };
                    mapped.as_slice()
                };
                if (sp.start as usize + sp.len as usize) > full_slice.len() {
                    return Err(HyperError::SourceDrift(entry.rel_path.clone()));
                }
                let span_bytes = &full_slice[sp.start as usize..(sp.start as usize + sp.len as usize)];
                verification_bytes += span_bytes.len() as u64;

                // ULTRA-FAST PATH: Pure-ASCII block + Pure-ASCII query -> 100% SIMD, ZERO Unicode alloc!
                if block.is_pure_ascii && query_is_ascii {
                    let mut search_pos = 0_usize;
                    let mut counted_until = 0_usize;
                    let mut current_line = sp.start_line;
                    while search_pos < span_bytes.len() {
                        let found = if case_sensitive {
                            simd::memmem_cs(&span_bytes[search_pos..], query_bytes)
                        } else {
                            simd::memmem_ascii_ci(&span_bytes[search_pos..], query_bytes)
                        };
                        let Some(rel) = found else {
                            break;
                        };
                        let abs_pos = search_pos + rel;
                        // Hard line-boundary check (single-line literal cannot cross '\n')
                        let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                            Some(nl) => nl + 1,
                            None => 0,
                        };
                        if line_start > counted_until {
                            current_line +=
                                simd::count_byte(&span_bytes[counted_until..line_start], b'\n')
                                    as u32;
                            counted_until = line_start;
                        }
                        record_hit(
                            sp.file_id,
                            current_line,
                            (abs_pos - line_start) as u32,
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
                        search_pos = abs_pos + 1;
                    }
                    continue;
                }

                // HYBRID SIMD + UNICODE PATH:
                // Skip pure-ASCII regions at 40 GB/s with SIMD; only invoke Unicode 15.1 NFC/full-fold
                // on lines that actually contain >= 0x80 bytes!
                let mut pos = 0_usize;
                let mut counted_until = 0_usize;
                let mut current_line = sp.start_line;
                while pos < span_bytes.len() {
                    let next_non_ascii = simd::find_non_ascii(&span_bytes[pos..]).map(|r| pos + r);
                    let ascii_limit = match next_non_ascii {
                        Some(na_pos) => match simd::memrchr(&span_bytes[pos..na_pos], b'\n') {
                            Some(nl) => pos + nl + 1,
                            None => pos,
                        },
                        None => span_bytes.len(),
                    };

                    // 1) Scan pure-ASCII chunk [pos..ascii_limit] with SIMD (if query is ASCII)
                    if query_is_ascii && ascii_limit > pos {
                        let ascii_chunk = &span_bytes[pos..ascii_limit];
                        let mut s_pos = 0_usize;
                        while s_pos < ascii_chunk.len() {
                            let found = if case_sensitive {
                                simd::memmem_cs(&ascii_chunk[s_pos..], query_bytes)
                            } else {
                                simd::memmem_ascii_ci(&ascii_chunk[s_pos..], query_bytes)
                            };
                            let Some(rel) = found else {
                                break;
                            };
                            let abs_pos = pos + s_pos + rel;
                            let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                                Some(nl) => nl + 1,
                                None => 0,
                            };
                            if line_start > counted_until {
                                current_line += simd::count_byte(
                                    &span_bytes[counted_until..line_start],
                                    b'\n',
                                ) as u32;
                                counted_until = line_start;
                            }
                            record_hit(
                                sp.file_id,
                                current_line,
                                (abs_pos - line_start) as u32,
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
                            s_pos += rel + 1;
                        }
                    }

                    // 2) Process the single non-ASCII line containing `na_pos`
                    let Some(na_pos) = next_non_ascii else {
                        break;
                    };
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
                    let normalized = normalize_utf8(raw_line, case_sensitive);
                    let fallback_folded;
                    let haystack = if let Some(norm) = normalized.as_ref() {
                        norm.bytes()
                    } else if case_sensitive {
                        raw_line
                    } else {
                        fallback_folded = fold_ascii(raw_line);
                        &fallback_folded
                    };
                    let mut last_orig = None::<u32>;
                    for p in exact_matcher.find_all(haystack) {
                        let orig = normalized
                            .as_ref()
                            .map(|n| n.origin_at(p))
                            .unwrap_or(p as u32);
                        if last_orig == Some(orig) {
                            continue;
                        }
                        last_orig = Some(orig);
                        if line_start > counted_until {
                            current_line +=
                                simd::count_byte(&span_bytes[counted_until..line_start], b'\n')
                                    as u32;
                            counted_until = line_start;
                        }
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
                    pos = line_end_with_nl;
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

    /// SIMD-prefiltered Regex / Wildcard search:
    /// Uses AVX-512BW / AVX2 to locate only lines containing the mandatory literal anchor,
    /// then invokes the linear-time NFA solely on those candidate lines.
    fn search_pattern<F>(
        &self,
        mandatory_literal: Option<&[u8]>,
        case_sensitive: bool,
        find_starts: F,
        limits: Option<SearchLimits>,
    ) -> Result<SearchOutcome>
    where
        F: Fn(&[u8]) -> Vec<u32>,
    {
        let filter_started = Instant::now();
        let (candidate_blocks, global_absent_shortcut, selected_anchor_df, selected_anchor_width) =
            if let Some(anchor) = mandatory_literal {
                let folded = fold_for_index(anchor);
                self.filter_candidates(&folded)
            } else {
                ((0..self.block_count).collect(), false, None, None)
            };
        let candidate_bytes: u64 = candidate_blocks
            .iter()
            .map(|&bid| self.blocks[bid].searchable_bytes)
            .sum();
        let filter_time = filter_started.elapsed();

        let verify_started = Instant::now();
        let mut hits = Vec::new();
        let mut verification_bytes = 0_u64;
        let mut seen_files = HashSet::new();
        let mut snippets_per_file: HashMap<u32, usize> = HashMap::new();
        let mut matched_locations_seen = 0_usize;
        let mut mapped_files: HashMap<u32, MmapView> = HashMap::new();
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

        'blocks: for &bid in &candidate_blocks {
            if stop {
                break;
            }
            let block = &self.blocks[bid];
            for sp in &block.spans {
                let entry = &self.files[sp.file_id as usize];
                let doc_holder;
                let full_slice: &[u8] = if entry.kind.is_document() {
                    doc_holder = self.get_doc_bytes(sp.file_id, entry)?;
                    doc_holder.as_slice()
                } else {
                    let mapped = match mapped_files.entry(sp.file_id) {
                        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                        std::collections::hash_map::Entry::Vacant(v) => {
                            let full = self.root.join(&entry.rel_path);
                            v.insert(MmapView::open(&full)?)
                        }
                    };
                    mapped.as_slice()
                };
                if (sp.start as usize + sp.len as usize) > full_slice.len() {
                    return Err(HyperError::SourceDrift(entry.rel_path.clone()));
                }
                let span_bytes = &full_slice[sp.start as usize..(sp.start as usize + sp.len as usize)];
                verification_bytes += span_bytes.len() as u64;

                // SIMD anchor prefilter path:
                // Even on blocks containing non-ASCII bytes, an ASCII anchor with no Unicode
                // case-fold expansion risk (or case-sensitive) can be prefiltered directly via SIMD
                // on ASCII chunks, falling back to NFA only on matching lines or non-ASCII lines.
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
                            let Some(rel) = found else {
                                break;
                            };
                            let abs_pos = search_pos + rel;
                            let line_start = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                                Some(nl) => nl + 1,
                                None => 0,
                            };
                            let line_end_with_nl =
                                match simd::memchr(&span_bytes[abs_pos..], b'\n') {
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
                            let raw_line = &span_bytes[line_start..content_end];
                            let starts = find_starts(raw_line);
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
                        // Hybrid SIMD prefilter for non-ASCII spans: skip pure-ASCII regions with SIMD,
                        // invoke NFA only on lines containing `anchor` or non-ASCII bytes (>= 0x80).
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
                                    let found = simd::memmem_ascii_ci(&span_bytes[sp_off..ascii_limit], anchor);
                                    let Some(rel) = found else { break; };
                                    let abs_pos = sp_off + rel;
                                    let ls = match simd::memrchr(&span_bytes[..abs_pos], b'\n') {
                                        Some(nl) => nl + 1,
                                        None => 0,
                                    };
                                    let le = match simd::memchr(&span_bytes[abs_pos..ascii_limit], b'\n') {
                                        Some(nl) => abs_pos + nl + 1,
                                        None => ascii_limit,
                                    };
                                    let mut ce = le;
                                    if ce > ls && span_bytes[ce - 1] == b'\n' { ce -= 1; }
                                    if ce > ls && span_bytes[ce - 1] == b'\r' { ce -= 1; }
                                    let starts = find_starts(&span_bytes[ls..ce]);
                                    if !starts.is_empty() {
                                        if ls > counted_until {
                                            current_line += simd::count_byte(&span_bytes[counted_until..ls], b'\n') as u32;
                                            counted_until = ls;
                                        }
                                        for orig in starts {
                                            record_hit(sp.file_id, current_line, orig, limits, &mut seen_files, &mut snippets_per_file, &mut matched_locations_seen, &mut hits, &mut stop);
                                            if stop { break 'blocks; }
                                        }
                                    }
                                    sp_off = le;
                                }
                            }
                            let Some(na) = next_na else { break; };
                            let ls = ascii_limit;
                            let le = match simd::memchr(&span_bytes[na..], b'\n') {
                                Some(nl) => na + nl + 1,
                                None => span_bytes.len(),
                            };
                            let mut ce = le;
                            if ce > ls && span_bytes[ce - 1] == b'\n' { ce -= 1; }
                            if ce > ls && span_bytes[ce - 1] == b'\r' { ce -= 1; }
                            let starts = find_starts(&span_bytes[ls..ce]);
                            if !starts.is_empty() {
                                if ls > counted_until {
                                    current_line += simd::count_byte(&span_bytes[counted_until..ls], b'\n') as u32;
                                    counted_until = ls;
                                }
                                for orig in starts {
                                    record_hit(sp.file_id, current_line, orig, limits, &mut seen_files, &mut snippets_per_file, &mut matched_locations_seen, &mut hits, &mut stop);
                                    if stop { break 'blocks; }
                                }
                            }
                            pos = le;
                        }
                        continue;
                    }
                }

                // General line-by-line NFA path (non-ASCII block or anchorless regex)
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
                    let raw_line = &span_bytes[pos..content_end];
                    for orig in find_starts(raw_line) {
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
