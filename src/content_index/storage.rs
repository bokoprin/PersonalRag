//! Compact binary persistent storage (`PRV4CNT1`) for `ContentIndex`.
//!
//! Replaces SQLite FTS5 with:
//! - Structure-of-Arrays (SoA) file metadata & path catalog
//! - Pure-Rust LZ4-compressed body arena (zero source-file opens on search/preview)
//! - Delta-varint compressed inverted posting lists for both filename grams (`name_grams`)
//!   and content grams (`body_grams`)
//! - Atomic snapshot publish (`tmp` + `rename`) for lock-free concurrent readers

use super::codec::*;
use crate::content_index::compress::{compress_into, decompress_into, decompress_into_limit};
use crate::content_index::query::{extract_document_grams, has_foldable_non_ascii};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const SNAPSHOT_MAGIC: &[u8; 8] = b"PRV4CNT1";
pub(crate) const SNAPSHOT_VERSION: u32 = 5;
const SNAPSHOT_FILE: &str = "content-index-v4.prv4cnt1";
const GEN_FILE: &str = "catalog.gen";

use crate::hash::{FxBuildHasher, FxHashMap};

fn lock_generation(store: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(store.join("catalog.lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(crate) fn next_generation(store: &Path) -> io::Result<i64> {
    let _guard = lock_generation(store)?;
    let path = store.join(GEN_FILE);
    let current = read_generation_unlocked(&path)?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| io::Error::other("catalog generation overflow"))?;
    let tmp = store.join(format!("{GEN_FILE}.{}.tmp", std::process::id()));
    fs::write(&tmp, next.to_le_bytes())?;
    fs::rename(&tmp, &path)?;
    Ok(next)
}

pub(crate) fn current_generation(store: &Path) -> io::Result<i64> {
    read_generation_unlocked(&store.join(GEN_FILE))
}

fn read_generation_unlocked(path: &Path) -> io::Result<i64> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() == 8 => Ok(i64::from_le_bytes(bytes.try_into().unwrap())),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid catalog generation",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

#[inline]
fn lower_ext(path: &str) -> Option<String> {
    let name = match path.rfind(['/', '\\']) {
        Some(pos) => &path[pos + 1..],
        None => path,
    };
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some(name[dot + 1..].to_ascii_lowercase())
}

#[derive(Clone, Debug)]
pub(crate) struct DocMeta {
    pub(crate) id: u64,
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) modified_ns: u128,
    pub(crate) seen: i64,
    pub(crate) directory: bool,
    pub(crate) has_body: bool,
    pub(crate) foldable_non_ascii: bool,
    pub(crate) body_offset: u64,
    pub(crate) body_comp_len: u32,
    pub(crate) body_raw_len: u32,
}

#[derive(Default)]
pub(crate) struct IndexState {
    pub(crate) next_file_id: u64,
    pub(crate) docs: Vec<DocMeta>,
    pub(crate) path_to_slot: FxHashMap<String, usize>,
    pub(crate) body_arena: Vec<u8>,
    pub(crate) name_postings: FxHashMap<u64, Vec<u32>>,
    pub(crate) ext_postings: FxHashMap<String, Vec<u32>>,
    pub(crate) body_postings: FxHashMap<u64, Vec<u32>>,
    pub(crate) dirty_postings: bool,
    pub(crate) dirty_snapshot: bool,
    /// Lazily-built sorted `(path, slot)` index used by
    /// `preserve_unreadable_folder` to avoid O(N) full-doc scans.
    pub(crate) sorted_path_index: Vec<(String, usize)>,
    pub(crate) sorted_index_dirty: bool,
    /// Slots upserted since the last persisted snapshot (for delta segments).
    pub(crate) dirty_docs: Vec<u32>,
    pub(crate) dirty_docs_set: HashSet<u32>,
}

impl IndexState {
    /// Records `slot` as changed since the last persisted snapshot.
    pub(crate) fn mark_dirty(&mut self, slot: usize) {
        if self.dirty_docs_set.insert(slot as u32) {
            self.dirty_docs.push(slot as u32);
        }
    }

    /// Stamp of the delta-segment manifest (changes whenever a checkpoint
    /// segment is published), used by `refresh()` to detect new segments.
    pub(crate) fn segments_stamp(store: &Path) -> io::Result<Option<(SystemTime, u64)>> {
        match fs::metadata(store.join("segments").join("manifest")) {
            Ok(metadata) => Ok(Some((metadata.modified()?, metadata.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn snapshot_stamp(store: &Path) -> io::Result<Option<(SystemTime, u64)>> {
        match fs::metadata(store.join(SNAPSHOT_FILE)) {
            Ok(metadata) => Ok(Some((metadata.modified()?, metadata.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub(crate) fn load(store: &Path) -> io::Result<Self> {
        let path = store.join(SNAPSHOT_FILE);
        let mut state = match fs::read(&path) {
            Ok(b) => Self::deserialize(b)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e),
        };
        // Apply delta segments (checkpoint writes) in scan order.
        let seg_dir = store.join("segments");
        if let Ok(entries) = fs::read_dir(&seg_dir) {
            let mut names: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|ext| ext == "prv4cnt1"))
                .collect();
            names.sort();
            for seg_path in names {
                let seg_bytes = fs::read(&seg_path)?;
                state.apply_delta_segment(&seg_bytes)?;
            }
        }
        state.dirty_docs.clear();
        state.dirty_docs_set.clear();
        Ok(state)
    }

    /// Writes only the documents changed since the last persisted snapshot
    /// as a delta segment (`segments/seg-<scan>.prv4cnt1`), instead of
    /// rewriting the whole snapshot on every checkpoint.
    pub(crate) fn save_delta(&mut self, store: &Path, scan: i64) -> io::Result<bool> {
        if self.dirty_docs.is_empty() {
            return Ok(false);
        }
        let _guard = lock_generation(store)?;
        if current_generation(store)? != scan {
            return Err(io::Error::other("a newer content scan has started"));
        }
        let seg_dir = store.join("segments");
        fs::create_dir_all(&seg_dir)?;
        let mut slots: Vec<u32> = self.dirty_docs.clone();
        slots.sort_unstable();
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(b"PRV4DLT1");
        put_u32(&mut out, SNAPSHOT_VERSION);
        put_u32(&mut out, slots.len() as u32);
        let mut gram_buf: Vec<u64> = Vec::new();
        let mut scratch: Vec<u8> = Vec::new();
        for &slot_u32 in &slots {
            let doc = &self.docs[slot_u32 as usize];
            let path_bytes = doc.path.as_bytes();
            put_varint_u64(&mut out, path_bytes.len() as u64);
            out.extend_from_slice(path_bytes);
            put_varint_u64(&mut out, doc.size);
            put_varint_u128(&mut out, doc.modified_ns);
            put_zigzag_i64(&mut out, doc.seen);
            let flags = (u8::from(doc.directory))
                | (u8::from(doc.has_body) << 1)
                | (u8::from(doc.foldable_non_ascii) << 2);
            out.push(flags);
            if doc.has_body {
                put_varint_u64(&mut out, u64::from(doc.body_comp_len));
                put_varint_u64(&mut out, u64::from(doc.body_raw_len));
                let start = doc.body_offset as usize;
                let end = start + doc.body_comp_len as usize;
                out.extend_from_slice(&self.body_arena[start..end]);
            }
            let norm_path = doc.path.replace('\\', "/");
            extract_document_grams(&norm_path, &mut gram_buf);
            put_varint_u64(&mut out, gram_buf.len() as u64);
            for &g in &gram_buf {
                put_varint_u64(&mut out, g);
            }
            if doc.has_body {
                self.decompress_body(slot_u32 as usize, &mut scratch)?;
                let text = std::str::from_utf8(&scratch)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "delta body utf8"))?;
                extract_document_grams(text, &mut gram_buf);
            } else {
                gram_buf.clear();
            }
            put_varint_u64(&mut out, gram_buf.len() as u64);
            for &g in &gram_buf {
                put_varint_u64(&mut out, g);
            }
        }
        let dest = seg_dir.join(format!("seg-{:020}.prv4cnt1", scan));
        let tmp = seg_dir.join(format!(".seg-{scan}-{}.tmp", std::process::id()));
        let result = (|| {
            let mut file = File::create(&tmp)?;
            file.write_all(&out)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &dest)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        // Manifest lets `refresh()` notice new delta segments.
        let mut manifest = Vec::new();
        if let Ok(entries) = fs::read_dir(&seg_dir) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                .filter(|n| n.ends_with(".prv4cnt1"))
                .collect();
            names.sort();
            for name in names {
                manifest.extend_from_slice(name.as_bytes());
                manifest.push(b'\n');
            }
        }
        let _ = fs::write(seg_dir.join("manifest"), &manifest);
        self.dirty_docs.clear();
        self.dirty_docs_set.clear();
        Ok(true)
    }

    /// Applies one delta segment to this state (used by `load`).
    fn apply_delta_segment(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut cur = 0_usize;
        if bytes.len() < 12 || &bytes[0..8] != b"PRV4DLT1" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid delta segment magic",
            ));
        }
        cur += 8;
        let version = read_u32(bytes, &mut cur)?;
        if version != SNAPSHOT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported delta segment version",
            ));
        }
        let count = read_u32(bytes, &mut cur)? as usize;
        for _ in 0..count {
            let path_len = read_varint_u64(bytes, &mut cur)? as usize;
            if cur + path_len > bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof delta path",
                ));
            }
            let path = std::str::from_utf8(&bytes[cur..cur + path_len])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "delta path utf8"))?
                .to_owned();
            cur += path_len;
            let size = read_varint_u64(bytes, &mut cur)?;
            let modified_ns = read_varint_u128(bytes, &mut cur)?;
            let seen = read_zigzag_i64(bytes, &mut cur)?;
            if cur >= bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof delta flags",
                ));
            }
            let flags = bytes[cur];
            cur += 1;
            let directory = (flags & 1) != 0;
            let has_body = (flags & 2) != 0;
            let foldable = (flags & 4) != 0;
            let (comp_body, raw_len) = if has_body {
                let comp_len = read_varint_u64(bytes, &mut cur)? as usize;
                let raw_len = read_varint_u64(bytes, &mut cur)? as u32;
                if cur + comp_len > bytes.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "eof delta body",
                    ));
                }
                let body = bytes[cur..cur + comp_len].to_vec();
                cur += comp_len;
                (body, raw_len)
            } else {
                (Vec::new(), 0)
            };
            let mut name_grams = Vec::new();
            let n_count = read_varint_u64(bytes, &mut cur)? as usize;
            for _ in 0..n_count {
                name_grams.push(read_varint_u64(bytes, &mut cur)?);
            }
            let mut body_grams = Vec::new();
            let b_count = read_varint_u64(bytes, &mut cur)? as usize;
            for _ in 0..b_count {
                body_grams.push(read_varint_u64(bytes, &mut cur)?);
            }
            self.upsert_precomputed(
                path,
                size,
                modified_ns,
                seen,
                directory,
                has_body,
                foldable,
                &comp_body,
                raw_len,
                &name_grams,
                &body_grams,
            );
        }
        Ok(())
    }

    pub(crate) fn save(&mut self, store: &Path, scan: i64) -> io::Result<()> {
        let _guard = lock_generation(store)?;
        if current_generation(store)? != scan {
            return Err(io::Error::other("a newer content scan has started"));
        }
        let mut arena_comp = Vec::with_capacity(self.body_arena.len() / 2);
        compress_into(&self.body_arena, &mut arena_comp);
        let (arena_payload, arena_is_comp): (&[u8], bool) =
            if arena_comp.len() < self.body_arena.len() {
                (&arena_comp, true)
            } else {
                (&self.body_arena, false)
            };
        let (header, metadata) = self.serialize_metadata(arena_payload.len() as u64, arena_is_comp);
        let tmp = store.join(format!(
            "{SNAPSHOT_FILE}.{}.{:p}.tmp",
            std::process::id(),
            self
        ));
        let result = (|| {
            let mut file = File::create(&tmp)?;
            file.write_all(&header)?;
            file.write_all(arena_payload)?;
            file.write_all(&metadata)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, store.join(SNAPSHOT_FILE))
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result?;
        // A full snapshot supersedes all delta segments.
        let _ = fs::remove_dir_all(store.join("segments"));
        self.dirty_docs.clear();
        self.dirty_docs_set.clear();
        Ok(())
    }

    /// Decodes at most `limit` bytes of the doc's body into `scratch`.
    /// Returns the number of bytes produced; `limit == usize::MAX` decodes
    /// the full body. Used for early-exit literal matching.
    pub(crate) fn decompress_body_prefix(
        &self,
        slot: usize,
        scratch: &mut Vec<u8>,
        limit: usize,
    ) -> io::Result<usize> {
        let doc = &self.docs[slot];
        if !doc.has_body {
            scratch.clear();
            return Ok(0);
        }
        let start = doc.body_offset as usize;
        let end = start + doc.body_comp_len as usize;
        if end > self.body_arena.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "body slice out of bounds",
            ));
        }
        decompress_into_limit(
            &self.body_arena[start..end],
            doc.body_raw_len as usize,
            scratch,
            limit,
        )
    }

    #[inline]
    pub(crate) fn decompress_body(&self, slot: usize, scratch: &mut Vec<u8>) -> io::Result<()> {
        let doc = &self.docs[slot];
        if !doc.has_body {
            scratch.clear();
            return Ok(());
        }
        let start = doc.body_offset as usize;
        let end = start + doc.body_comp_len as usize;
        if end > self.body_arena.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "body slice out of bounds",
            ));
        }
        decompress_into(
            &self.body_arena[start..end],
            doc.body_raw_len as usize,
            scratch,
        )
    }

    /// Upserts a document whose body has already been LZ4-compressed and gram-extracted
    /// on a background worker thread.
    #[allow(clippy::too_many_arguments)]
    /// Rebuilds the sorted path index from `docs` (called lazily).
    pub(crate) fn rebuild_sorted_path_index(&mut self) {
        self.sorted_path_index = self
            .docs
            .iter()
            .enumerate()
            .map(|(slot, doc)| (doc.path.clone(), slot))
            .collect();
        self.sorted_path_index
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.sorted_index_dirty = false;
    }

    /// Marks every unseen doc under `prefix` as seen for `scan` via binary
    /// search over the sorted path index (O(log N + matches) instead of O(N)).
    pub(crate) fn mark_seen_prefix(&mut self, scan: i64, prefix: &str) {
        if self.sorted_index_dirty {
            self.rebuild_sorted_path_index();
        }
        let start = self
            .sorted_path_index
            .partition_point(|(path, _)| path.as_str() < prefix);
        for (path, slot) in &self.sorted_path_index[start..] {
            if !path.starts_with(prefix) {
                break;
            }
            if self.docs[*slot].seen < scan {
                self.docs[*slot].seen = scan;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upsert_precomputed(
        &mut self,
        path: String,
        size: u64,
        modified_ns: u128,
        scan: i64,
        directory: bool,
        has_body: bool,
        foldable_non_ascii: bool,
        comp_body: &[u8],
        raw_len: u32,
        name_grams: &[u64],
        body_grams: &[u64],
    ) -> usize {
        self.dirty_snapshot = true;
        self.sorted_index_dirty = true;
        let (body_offset, body_comp_len, body_raw_len) = if has_body {
            let offset = self.body_arena.len() as u64;
            self.body_arena.extend_from_slice(comp_body);
            (offset, comp_body.len() as u32, raw_len)
        } else {
            (0, 0, 0)
        };

        if let Some(&slot) = self.path_to_slot.get(&path) {
            let slot_u32 = slot as u32;
            self.update_extension_at(slot_u32, &path, directory);
            let mut old_grams = Vec::new();
            let mut old_valid = true;
            if self.docs[slot].has_body {
                let mut old_raw = Vec::new();
                if self.decompress_body(slot, &mut old_raw).is_ok()
                    && let Ok(old_text) = std::str::from_utf8(&old_raw)
                {
                    extract_document_grams(old_text, &mut old_grams);
                } else {
                    self.dirty_postings = true;
                    old_valid = false;
                }
            }
            let doc = &mut self.docs[slot];
            doc.size = size;
            doc.modified_ns = modified_ns;
            doc.seen = scan;
            doc.directory = directory;
            doc.has_body = has_body;
            doc.foldable_non_ascii = foldable_non_ascii;
            doc.body_offset = body_offset;
            doc.body_comp_len = body_comp_len;
            doc.body_raw_len = body_raw_len;
            let new_grams_sorted: Vec<u64> = if has_body {
                let mut v = body_grams.to_vec();
                v.sort_unstable();
                v
            } else {
                Vec::new()
            };
            if old_valid {
                old_grams.sort_unstable();
                let new_grams = new_grams_sorted.as_slice();
                // Two-pointer diff of sorted old_grams vs sorted new_grams:
                // skips all unchanged grams (typically 95%+ on incremental edits).
                let (mut i, mut j) = (0_usize, 0_usize);
                while i < old_grams.len() && j < new_grams.len() {
                    let og = old_grams[i];
                    let ng = new_grams[j];
                    if og == ng {
                        i += 1;
                        j += 1;
                    } else if og < ng {
                        if let Some(list) = self.body_postings.get_mut(&og)
                            && let Ok(pos) = list.binary_search(&slot_u32)
                        {
                            list.remove(pos);
                        }
                        i += 1;
                    } else {
                        let list = self.body_postings.entry(ng).or_default();
                        if let Err(pos) = list.binary_search(&slot_u32) {
                            list.insert(pos, slot_u32);
                        }
                        j += 1;
                    }
                }
                while i < old_grams.len() {
                    if let Some(list) = self.body_postings.get_mut(&old_grams[i])
                        && let Ok(pos) = list.binary_search(&slot_u32)
                    {
                        list.remove(pos);
                    }
                    i += 1;
                }
                while j < new_grams.len() {
                    let list = self.body_postings.entry(new_grams[j]).or_default();
                    if let Err(pos) = list.binary_search(&slot_u32) {
                        list.insert(pos, slot_u32);
                    }
                    j += 1;
                }
            } else if has_body {
                for &g in &new_grams_sorted {
                    let list = self.body_postings.entry(g).or_default();
                    if let Err(pos) = list.binary_search(&slot_u32) {
                        list.insert(pos, slot_u32);
                    }
                }
            }
            self.mark_dirty(slot);
            slot
        } else {
            self.next_file_id += 1;
            let id = self.next_file_id;
            let slot = self.docs.len();
            let slot_u32 = slot as u32;
            for &g in name_grams {
                self.name_postings.entry(g).or_default().push(slot_u32);
            }
            if !directory && let Some(ext) = lower_ext(&path) {
                self.ext_postings.entry(ext).or_default().push(slot_u32);
            }
            if has_body {
                for &g in body_grams {
                    self.body_postings.entry(g).or_default().push(slot_u32);
                }
            }
            self.path_to_slot.insert(path.clone(), slot);
            self.docs.push(DocMeta {
                id,
                path,
                size,
                modified_ns,
                seen: scan,
                directory,
                has_body,
                foldable_non_ascii,
                body_offset,
                body_comp_len,
                body_raw_len,
            });
            self.mark_dirty(slot);
            slot
        }
    }

    /// Upserts a document and appends compressed body into the arena.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upsert_doc(
        &mut self,
        path: String,
        size: u64,
        modified_ns: u128,
        scan: i64,
        directory: bool,
        body: Option<&str>,
        gram_buf: &mut Vec<u64>,
    ) -> usize {
        self.dirty_snapshot = true;
        self.sorted_index_dirty = true;
        let (has_body, foldable_non_ascii, body_offset, body_comp_len, body_raw_len) =
            if let Some(text) = body {
                let raw = text.as_bytes();
                let foldable = has_foldable_non_ascii(raw);
                let offset = self.body_arena.len() as u64;
                compress_into(raw, &mut self.body_arena);
                let comp_len = (self.body_arena.len() as u64 - offset) as u32;
                (true, foldable, offset, comp_len, raw.len() as u32)
            } else {
                (false, false, 0, 0, 0)
            };

        if let Some(&slot) = self.path_to_slot.get(&path) {
            let slot_u32 = slot as u32;
            self.update_extension_at(slot_u32, &path, directory);
            // Surgically remove old body postings for this slot only (no full-index rebuild!)
            if self.docs[slot].has_body {
                let mut old_raw = Vec::new();
                if self.decompress_body(slot, &mut old_raw).is_ok()
                    && let Ok(old_text) = std::str::from_utf8(&old_raw)
                {
                    extract_document_grams(old_text, gram_buf);
                    for &g in gram_buf.iter() {
                        if let Some(list) = self.body_postings.get_mut(&g)
                            && let Ok(pos) = list.binary_search(&slot_u32)
                        {
                            list.remove(pos);
                        }
                    }
                } else {
                    self.dirty_postings = true;
                }
            }
            let doc = &mut self.docs[slot];
            doc.size = size;
            doc.modified_ns = modified_ns;
            doc.seen = scan;
            doc.directory = directory;
            doc.has_body = has_body;
            doc.foldable_non_ascii = foldable_non_ascii;
            doc.body_offset = body_offset;
            doc.body_comp_len = body_comp_len;
            doc.body_raw_len = body_raw_len;
            if let Some(text) = body {
                extract_document_grams(text, gram_buf);
                for &g in gram_buf.iter() {
                    let list = self.body_postings.entry(g).or_default();
                    match list.binary_search(&slot_u32) {
                        Ok(_) => {}
                        Err(pos) => list.insert(pos, slot_u32),
                    }
                }
            }
            self.mark_dirty(slot);
            slot
        } else {
            self.next_file_id += 1;
            let id = self.next_file_id;
            let slot = self.docs.len();
            let slot_u32 = slot as u32;
            let normalized_path_for_grams = path.replace('\\', "/");
            extract_document_grams(&normalized_path_for_grams, gram_buf);
            for &g in gram_buf.iter() {
                self.name_postings.entry(g).or_default().push(slot_u32);
            }
            if !directory && let Some(ext) = lower_ext(&path) {
                self.ext_postings.entry(ext).or_default().push(slot_u32);
            }
            if let Some(text) = body {
                extract_document_grams(text, gram_buf);
                for &g in gram_buf.iter() {
                    self.body_postings.entry(g).or_default().push(slot_u32);
                }
            }
            self.path_to_slot.insert(path.clone(), slot);
            self.docs.push(DocMeta {
                id,
                path,
                size,
                modified_ns,
                seen: scan,
                directory,
                has_body,
                foldable_non_ascii,
                body_offset,
                body_comp_len,
                body_raw_len,
            });
            self.mark_dirty(slot);
            slot
        }
    }

    fn update_extension_at(&mut self, slot: u32, path: &str, directory: bool) {
        if self.docs[slot as usize].directory == directory {
            return;
        }
        if let Some(extension) = lower_ext(path) {
            let list = self.ext_postings.entry(extension).or_default();
            match (directory, list.binary_search(&slot)) {
                (true, Ok(position)) => {
                    list.remove(position);
                }
                (false, Err(position)) => list.insert(position, slot),
                _ => {}
            }
        }
    }

    /// Removes unseen documents (< `scan`), compacts `body_arena`, and rebuilds
    /// postings cleanly if any documents were removed or overwritten.
    pub(crate) fn prune_unseen_and_compact(&mut self, scan: i64) -> usize {
        let removed_any = self.docs.iter().any(|d| d.seen < scan);
        if !removed_any && !self.dirty_postings {
            let mut live: Vec<_> = self.docs.iter_mut().filter(|doc| doc.has_body).collect();
            let live_len: usize = live.iter().map(|doc| doc.body_comp_len as usize).sum();
            if live_len != self.body_arena.len() {
                self.dirty_snapshot = true;
                live.sort_unstable_by_key(|doc| doc.body_offset);
                let mut offset = 0;
                for doc in &mut live {
                    let start = doc.body_offset as usize;
                    let len = doc.body_comp_len as usize;
                    self.body_arena.copy_within(start..start + len, offset);
                    doc.body_offset = offset as u64;
                    offset += len;
                }
                self.body_arena.truncate(offset);
            }
            return live.len();
        }
        self.dirty_snapshot = true;
        self.sorted_index_dirty = true;
        self.dirty_docs.clear();
        self.dirty_docs_set.clear();

        let mut new_docs = Vec::with_capacity(self.docs.len());
        let mut new_arena = Vec::with_capacity(self.body_arena.len());
        let mut new_path_map =
            FxHashMap::with_capacity_and_hasher(self.docs.len(), FxBuildHasher::default());
        let mut new_name_postings: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let mut new_ext_postings: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut new_body_postings: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let mut scratch = Vec::new();
        let mut gram_buf = Vec::new();
        let mut with_body = 0_usize;

        for old_doc in &self.docs {
            if old_doc.seen < scan {
                continue;
            }
            let new_slot = new_docs.len();
            let slot_u32 = new_slot as u32;
            let mut doc = old_doc.clone();
            if doc.has_body {
                with_body += 1;
                let start = doc.body_offset as usize;
                let end = start + doc.body_comp_len as usize;
                let comp_slice = &self.body_arena[start..end];
                doc.body_offset = new_arena.len() as u64;
                new_arena.extend_from_slice(comp_slice);

                if decompress_into(comp_slice, doc.body_raw_len as usize, &mut scratch).is_ok()
                    && let Ok(text) = std::str::from_utf8(&scratch)
                {
                    extract_document_grams(text, &mut gram_buf);
                    for &g in &gram_buf {
                        new_body_postings.entry(g).or_default().push(slot_u32);
                    }
                }
            }
            let norm_path = doc.path.replace('\\', "/");
            extract_document_grams(&norm_path, &mut gram_buf);
            for &g in &gram_buf {
                new_name_postings.entry(g).or_default().push(slot_u32);
            }
            if !doc.directory
                && let Some(ext) = lower_ext(&doc.path)
            {
                new_ext_postings.entry(ext).or_default().push(slot_u32);
            }
            new_path_map.insert(doc.path.clone(), new_slot);
            new_docs.push(doc);
        }

        self.docs = new_docs;
        self.body_arena = new_arena;
        self.path_to_slot = new_path_map;
        self.name_postings = new_name_postings;
        self.ext_postings = new_ext_postings;
        self.body_postings = new_body_postings;
        self.dirty_postings = false;
        with_body
    }

    /// Intersects posting lists for `grams` (sorted shortest-first) into `out`.
    /// Returns `None` if `grams` is empty (caller should scan all docs).
    pub(crate) fn intersect_postings(
        postings_map: &FxHashMap<u64, Vec<u32>>,
        grams: &[u64],
    ) -> Option<Vec<u32>> {
        match grams.len() {
            0 => return None,
            1 => {
                return Some(postings_map.get(&grams[0]).cloned().unwrap_or_default());
            }
            2 => {
                let Some(a) = postings_map.get(&grams[0]).filter(|l| !l.is_empty()) else {
                    return Some(Vec::new());
                };
                let Some(b) = postings_map.get(&grams[1]).filter(|l| !l.is_empty()) else {
                    return Some(Vec::new());
                };
                let (small, large) = if a.len() <= b.len() {
                    (a.as_slice(), b.as_slice())
                } else {
                    (b.as_slice(), a.as_slice())
                };
                // Dense-small case: membership-test the large list against a
                // bitset of the small list (cache-friendly, no binary search).
                if small.len() > 1024 && large.len() > small.len() * 4 {
                    let words = large
                        .last()
                        .map(|&v| (v as usize).div_ceil(64))
                        .unwrap_or(1)
                        .max(1);
                    let mut bits = vec![0_u64; words];
                    for &x in small {
                        bits[x as usize >> 6] |= 1_u64 << (x & 63);
                    }
                    let mut acc = Vec::with_capacity(small.len());
                    for &x in large {
                        if bits[x as usize >> 6] >> (x & 63) & 1 == 1 {
                            acc.push(x);
                        }
                    }
                    return Some(acc);
                }
                let mut acc = Vec::with_capacity(small.len().min(256));
                if small.len() * 8 < large.len() {
                    let mut lo = 0_usize;
                    for &x in small {
                        if lo >= large.len() {
                            break;
                        }
                        if large[lo] == x {
                            acc.push(x);
                            lo += 1;
                        } else if large[lo] < x {
                            match large[lo..].binary_search(&x) {
                                Ok(idx) => {
                                    acc.push(x);
                                    lo += idx + 1;
                                }
                                Err(idx) => {
                                    lo += idx;
                                }
                            }
                        }
                    }
                } else {
                    let (mut i, mut j) = (0_usize, 0_usize);
                    while i < small.len() && j < large.len() {
                        match small[i].cmp(&large[j]) {
                            std::cmp::Ordering::Equal => {
                                acc.push(small[i]);
                                i += 1;
                                j += 1;
                            }
                            std::cmp::Ordering::Less => i += 1,
                            std::cmp::Ordering::Greater => j += 1,
                        }
                    }
                }
                return Some(acc);
            }
            _ => {}
        }
        let mut stack_lists: [&[u32]; 16] = [&[]; 16];
        let mut heap_lists: Vec<&[u32]> = Vec::new();
        let lists: &mut [&[u32]] = if grams.len() <= 16 {
            for (idx, &g) in grams.iter().enumerate() {
                match postings_map.get(&g) {
                    Some(list) if !list.is_empty() => stack_lists[idx] = list.as_slice(),
                    _ => return Some(Vec::new()),
                }
            }
            &mut stack_lists[..grams.len()]
        } else {
            heap_lists.reserve(grams.len());
            for &g in grams {
                match postings_map.get(&g) {
                    Some(list) if !list.is_empty() => heap_lists.push(list.as_slice()),
                    _ => return Some(Vec::new()),
                }
            }
            heap_lists.as_mut_slice()
        };
        lists.sort_unstable_by_key(|l| l.len());
        let mut acc = lists[0].to_vec();
        for &next in &lists[1..] {
            intersect_sorted_in_place(&mut acc, next);
            if acc.is_empty() {
                break;
            }
        }
        Some(acc)
    }

    fn serialize_metadata(&self, arena_disk_len: u64, arena_is_comp: bool) -> (Vec<u8>, Vec<u8>) {
        let mut header = Vec::with_capacity(45);
        let out = &mut header;
        out.extend_from_slice(SNAPSHOT_MAGIC);
        put_u32(out, SNAPSHOT_VERSION);
        put_u64(out, self.next_file_id);
        put_u32(out, self.docs.len() as u32);
        put_u64(out, self.body_arena.len() as u64);
        put_u64(out, arena_disk_len);
        out.push(u8::from(arena_is_comp));
        put_u32(out, self.name_postings.len() as u32);
        put_u32(out, self.body_postings.len() as u32);

        // Build uncompressed metadata+postings payload, then LZ4-compress it in one pass!
        let mut meta_raw = Vec::with_capacity(
            self.docs.len() * 64 + self.name_postings.len() * 12 + self.body_postings.len() * 12,
        );
        let mut prev_id = 0_u64;
        let mut prev_mod = 0_u128;
        let mut prev_path: &[u8] = &[];
        let mut expected_body_offset = 0_u64;
        for doc in &self.docs {
            let id_diff = doc.id.wrapping_sub(prev_id) as i64;
            prev_id = doc.id;
            put_zigzag_i64(&mut meta_raw, id_diff);
            let pbytes = doc.path.as_bytes();
            let common = prev_path
                .iter()
                .zip(pbytes.iter())
                .take_while(|(a, b)| a == b)
                .count();
            put_varint_u64(&mut meta_raw, common as u64);
            put_varint_u64(&mut meta_raw, (pbytes.len() - common) as u64);
            meta_raw.extend_from_slice(&pbytes[common..]);
            prev_path = pbytes;
            put_varint_u64(&mut meta_raw, doc.size);
            let mod_diff = doc.modified_ns.wrapping_sub(prev_mod) as i128;
            prev_mod = doc.modified_ns;
            let mod_zz = ((mod_diff << 1) ^ (mod_diff >> 127)) as u128;
            put_varint_u128(&mut meta_raw, mod_zz);
            put_zigzag_i64(&mut meta_raw, doc.seen);
            let contiguous = doc.has_body && doc.body_offset == expected_body_offset;
            let flags = (u8::from(doc.directory))
                | (u8::from(doc.has_body) << 1)
                | (u8::from(doc.foldable_non_ascii) << 2)
                | (u8::from(contiguous) << 3);
            meta_raw.push(flags);
            if doc.has_body {
                if !contiguous {
                    put_varint_u64(&mut meta_raw, doc.body_offset);
                }
                put_varint_u64(&mut meta_raw, u64::from(doc.body_comp_len));
                put_varint_u64(&mut meta_raw, u64::from(doc.body_raw_len));
                expected_body_offset = doc.body_offset.saturating_add(u64::from(doc.body_comp_len));
            }
        }
        serialize_postings(&self.name_postings, &mut meta_raw);
        serialize_postings(&self.body_postings, &mut meta_raw);

        // The caller writes the existing compressed body arena between these buffers.
        let mut metadata = Vec::new();
        let out = &mut metadata;
        put_u64(out, meta_raw.len() as u64);
        let comp_len_pos = out.len();
        put_u64(out, 0);
        let comp_start = out.len();
        compress_into(&meta_raw, out);
        let comp_len = (out.len() - comp_start) as u64;
        out[comp_len_pos..comp_len_pos + 8].copy_from_slice(&comp_len.to_le_bytes());
        (header, metadata)
    }

    fn deserialize(mut snapshot: Vec<u8>) -> io::Result<Self> {
        let bytes = snapshot.as_slice();
        let mut cur = 0_usize;
        if bytes.len() < 45 || &bytes[0..8] != SNAPSHOT_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PRV4CNT1 magic",
            ));
        }
        cur += 8;
        let version = read_u32(bytes, &mut cur)?;
        if version != SNAPSHOT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported PRV4CNT1 version",
            ));
        }
        let next_file_id = read_u64(bytes, &mut cur)?;
        let doc_count = read_u32(bytes, &mut cur)? as usize;
        let arena_len = read_u64(bytes, &mut cur)? as usize;
        let arena_disk_len = read_u64(bytes, &mut cur)? as usize;
        let arena_is_comp = bytes[cur] != 0;
        cur += 1;
        let name_gram_count = read_u32(bytes, &mut cur)? as usize;
        let body_gram_count = read_u32(bytes, &mut cur)? as usize;

        if arena_disk_len > bytes.len() - cur {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof arena"));
        }
        let arena_start = cur;
        cur += arena_disk_len;

        let meta_raw_len = read_u64(bytes, &mut cur)? as usize;
        let meta_comp_len = read_u64(bytes, &mut cur)? as usize;
        if meta_comp_len != bytes.len() - cur {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof meta"));
        }
        let mut meta_raw = Vec::new();
        decompress_into(
            &bytes[cur..cur + meta_comp_len],
            meta_raw_len,
            &mut meta_raw,
        )?;
        if doc_count > meta_raw.len() / 6
            || name_gram_count.saturating_add(body_gram_count) > meta_raw.len() / 2
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid snapshot record counts",
            ));
        }

        let mut mcur = 0_usize;
        let mut docs = Vec::with_capacity(doc_count);
        let mut path_to_slot =
            FxHashMap::with_capacity_and_hasher(doc_count, FxBuildHasher::default());
        let mut ext_postings: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut prev_id = 0_u64;
        let mut prev_mod = 0_u128;
        let mut prev_path_buf = Vec::<u8>::with_capacity(128);
        let mut expected_body_offset = 0_u64;
        for slot in 0..doc_count {
            let id_diff = read_zigzag_i64(&meta_raw, &mut mcur)?;
            let id = prev_id.wrapping_add(id_diff as u64);
            prev_id = id;
            let common = read_varint_u64(&meta_raw, &mut mcur)? as usize;
            let suffix_len = read_varint_u64(&meta_raw, &mut mcur)? as usize;
            if common > prev_path_buf.len() || suffix_len > meta_raw.len() - mcur {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof path"));
            }
            prev_path_buf.truncate(common);
            prev_path_buf.extend_from_slice(&meta_raw[mcur..mcur + suffix_len]);
            mcur += suffix_len;
            let path = std::str::from_utf8(&prev_path_buf)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 path"))?
                .to_owned();
            let size = read_varint_u64(&meta_raw, &mut mcur)?;
            let mod_zz = read_varint_u128(&meta_raw, &mut mcur)?;
            let mod_diff = ((mod_zz >> 1) as i128) ^ -((mod_zz & 1) as i128);
            let modified_ns = prev_mod.wrapping_add(mod_diff as u128);
            prev_mod = modified_ns;
            let seen = read_zigzag_i64(&meta_raw, &mut mcur)?;
            if mcur >= meta_raw.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof flags"));
            }
            let flags = meta_raw[mcur];
            mcur += 1;
            let directory = (flags & 1) != 0;
            let has_body = (flags & 2) != 0;
            let foldable_non_ascii = (flags & 4) != 0;
            let contiguous = (flags & 8) != 0;
            let (body_offset, body_comp_len, body_raw_len) = if has_body {
                let off = if contiguous {
                    expected_body_offset
                } else {
                    read_varint_u64(&meta_raw, &mut mcur)?
                };
                let clen = u32::try_from(read_varint_u64(&meta_raw, &mut mcur)?)
                    .map_err(io::Error::other)?;
                let rlen = u32::try_from(read_varint_u64(&meta_raw, &mut mcur)?)
                    .map_err(io::Error::other)?;
                expected_body_offset = off.saturating_add(u64::from(clen));
                (off, clen, rlen)
            } else {
                (0, 0, 0)
            };
            if body_offset.saturating_add(u64::from(body_comp_len)) > arena_len as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "snapshot body is out of bounds",
                ));
            }
            if !directory && let Some(ext) = lower_ext(&path) {
                ext_postings.entry(ext).or_default().push(slot as u32);
            }
            path_to_slot.insert(path.clone(), slot);
            docs.push(DocMeta {
                id,
                path,
                size,
                modified_ns,
                seen,
                directory,
                has_body,
                foldable_non_ascii,
                body_offset,
                body_comp_len,
                body_raw_len,
            });
        }

        let name_postings = deserialize_postings(&meta_raw, &mut mcur, name_gram_count, doc_count)?;
        let body_postings = deserialize_postings(&meta_raw, &mut mcur, body_gram_count, doc_count)?;
        if mcur != meta_raw.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected snapshot metadata",
            ));
        }
        let body_arena = if arena_is_comp {
            let mut raw = Vec::new();
            decompress_into(
                &snapshot[arena_start..arena_start + arena_disk_len],
                arena_len,
                &mut raw,
            )?;
            raw
        } else {
            snapshot.copy_within(arena_start..arena_start + arena_len, 0);
            snapshot.truncate(arena_len);
            snapshot
        };

        Ok(Self {
            next_file_id,
            docs,
            path_to_slot,
            body_arena,
            name_postings,
            ext_postings,
            body_postings,
            dirty_postings: false,
            dirty_snapshot: false,
            sorted_path_index: Vec::new(),
            sorted_index_dirty: true,
            dirty_docs: Vec::new(),
            dirty_docs_set: HashSet::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersect_postings_bitset_dense_case() {
        // small list has 2048 entries, large list has > 4x that: exercises
        // the bitset membership path.
        let mut map: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let small: Vec<u32> = (0..2048).map(|i| i * 2).collect();
        let large: Vec<u32> = (0..10_000).collect();
        map.insert(1, small);
        map.insert(2, large);
        let result = IndexState::intersect_postings(&map, &[1, 2]).unwrap();
        assert_eq!(result, (0..2048).map(|i| i * 2).collect::<Vec<u32>>());
    }

    #[test]
    fn intersect_postings_basic_cases() {
        let mut map: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        map.insert(1, vec![1, 3, 5]);
        map.insert(2, vec![3, 5, 7]);
        map.insert(3, vec![5]);
        assert_eq!(
            IndexState::intersect_postings(&map, &[1, 2]).unwrap(),
            vec![3, 5]
        );
        assert_eq!(
            IndexState::intersect_postings(&map, &[1, 2, 3]).unwrap(),
            vec![5]
        );
        assert_eq!(
            IndexState::intersect_postings(&map, &[1]).unwrap(),
            vec![1, 3, 5]
        );
        assert_eq!(IndexState::intersect_postings(&map, &[]), None);
        assert!(
            IndexState::intersect_postings(&map, &[99, 1])
                .unwrap()
                .is_empty()
        );
    }
}
