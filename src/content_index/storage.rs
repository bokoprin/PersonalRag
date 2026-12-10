//! Compact binary persistent storage (`PRV4CNT1`) for `ContentIndex`.
//!
//! Replaces SQLite FTS5 with:
//! - Structure-of-Arrays (SoA) file metadata & path catalog
//! - Pure-Rust LZ4-compressed body arena (zero source-file opens on search/preview)
//! - Delta-varint compressed inverted posting lists for both filename grams (`name_grams`)
//!   and content grams (`body_grams`)
//! - Atomic snapshot publish (`tmp` + `rename`) for lock-free concurrent readers

use crate::content_index::compress::{compress_into, decompress_into};
use crate::content_index::query::{extract_document_grams, has_foldable_non_ascii};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, Write};
use std::path::Path;
use std::time::SystemTime;

pub(crate) const SNAPSHOT_MAGIC: &[u8; 8] = b"PRV4CNT1";
pub(crate) const SNAPSHOT_VERSION: u32 = 2;
const SNAPSHOT_FILE: &str = "content-index-v4.prv4cnt1";
const GEN_FILE: &str = "catalog.gen";

#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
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

pub(crate) type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;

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
}

impl IndexState {
    pub(crate) fn snapshot_stamp(store: &Path) -> io::Result<Option<(SystemTime, u64)>> {
        match fs::metadata(store.join(SNAPSHOT_FILE)) {
            Ok(metadata) => Ok(Some((metadata.modified()?, metadata.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub(crate) fn load(store: &Path) -> io::Result<Self> {
        let path = store.join(SNAPSHOT_FILE);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        Self::deserialize(bytes)
    }

    pub(crate) fn save(&self, store: &Path, scan: i64) -> io::Result<()> {
        let _guard = lock_generation(store)?;
        if current_generation(store)? != scan {
            return Err(io::Error::other("a newer content scan has started"));
        }
        let (header, metadata) = self.serialize_metadata();
        let tmp = store.join(format!(
            "{SNAPSHOT_FILE}.{}.{:p}.tmp",
            std::process::id(),
            self
        ));
        let result = (|| {
            let mut file = File::create(&tmp)?;
            file.write_all(&header)?;
            file.write_all(&self.body_arena)?;
            file.write_all(&metadata)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, store.join(SNAPSHOT_FILE))
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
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
            if self.docs[slot].has_body {
                let mut old_raw = Vec::new();
                let mut old_grams = Vec::new();
                if self.decompress_body(slot, &mut old_raw).is_ok()
                    && let Ok(old_text) = std::str::from_utf8(&old_raw)
                {
                    extract_document_grams(old_text, &mut old_grams);
                    for &g in &old_grams {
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
            if has_body {
                for &g in body_grams {
                    let list = self.body_postings.entry(g).or_default();
                    if let Err(pos) = list.binary_search(&slot_u32) {
                        list.insert(pos, slot_u32);
                    }
                }
            }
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
        if grams.is_empty() {
            return None;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(grams.len());
        for &g in grams {
            match postings_map.get(&g) {
                Some(list) if !list.is_empty() => lists.push(list.as_slice()),
                _ => return Some(Vec::new()), // Missing gram -> 0 candidates immediately!
            }
        }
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

    fn serialize_metadata(&self) -> (Vec<u8>, Vec<u8>) {
        let mut header = Vec::with_capacity(36);
        let out = &mut header;
        out.extend_from_slice(SNAPSHOT_MAGIC);
        put_u32(out, SNAPSHOT_VERSION);
        put_u64(out, self.next_file_id);
        put_u32(out, self.docs.len() as u32);
        put_u64(out, self.body_arena.len() as u64);
        put_u32(out, self.name_postings.len() as u32);
        put_u32(out, self.body_postings.len() as u32);

        // Build uncompressed metadata+postings payload, then LZ4-compress it in one pass!
        let mut meta_raw = Vec::with_capacity(
            self.docs.len() * 64 + self.name_postings.len() * 12 + self.body_postings.len() * 12,
        );
        for doc in &self.docs {
            put_u64(&mut meta_raw, doc.id);
            put_varint_u64(&mut meta_raw, doc.path.len() as u64);
            meta_raw.extend_from_slice(doc.path.as_bytes());
            put_varint_u64(&mut meta_raw, doc.size);
            put_u128(&mut meta_raw, doc.modified_ns);
            put_i64(&mut meta_raw, doc.seen);
            let flags = (u8::from(doc.directory))
                | (u8::from(doc.has_body) << 1)
                | (u8::from(doc.foldable_non_ascii) << 2);
            meta_raw.push(flags);
            if doc.has_body {
                put_varint_u64(&mut meta_raw, doc.body_offset);
                put_varint_u64(&mut meta_raw, u64::from(doc.body_comp_len));
                put_varint_u64(&mut meta_raw, u64::from(doc.body_raw_len));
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
        if bytes.len() < 36 || &bytes[0..8] != SNAPSHOT_MAGIC {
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
        let name_gram_count = read_u32(bytes, &mut cur)? as usize;
        let body_gram_count = read_u32(bytes, &mut cur)? as usize;

        if arena_len > bytes.len() - cur {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof arena"));
        }
        let arena_start = cur;
        cur += arena_len;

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
        if doc_count > meta_raw.len() / 35
            || name_gram_count.saturating_add(body_gram_count) > meta_raw.len() / 9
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
        for slot in 0..doc_count {
            let id = read_u64(&meta_raw, &mut mcur)?;
            let path_len = read_varint_u64(&meta_raw, &mut mcur)? as usize;
            if path_len > meta_raw.len() - mcur {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof path"));
            }
            let path = String::from_utf8(meta_raw[mcur..mcur + path_len].to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 path"))?;
            mcur += path_len;
            let size = read_varint_u64(&meta_raw, &mut mcur)?;
            let modified_ns = read_u128(&meta_raw, &mut mcur)?;
            let seen = read_i64(&meta_raw, &mut mcur)?;
            if mcur >= meta_raw.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof flags"));
            }
            let flags = meta_raw[mcur];
            mcur += 1;
            let directory = (flags & 1) != 0;
            let has_body = (flags & 2) != 0;
            let foldable_non_ascii = (flags & 4) != 0;
            let (body_offset, body_comp_len, body_raw_len) = if has_body {
                (
                    read_varint_u64(&meta_raw, &mut mcur)?,
                    u32::try_from(read_varint_u64(&meta_raw, &mut mcur)?)
                        .map_err(io::Error::other)?,
                    u32::try_from(read_varint_u64(&meta_raw, &mut mcur)?)
                        .map_err(io::Error::other)?,
                )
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
        snapshot.copy_within(arena_start..arena_start + arena_len, 0);
        snapshot.truncate(arena_len);

        Ok(Self {
            next_file_id,
            docs,
            path_to_slot,
            body_arena: snapshot,
            name_postings,
            ext_postings,
            body_postings,
            dirty_postings: false,
            dirty_snapshot: false,
        })
    }
}

/// Fast two-pointer / galloping sorted `u32` slice intersection in-place.
#[inline]
fn intersect_sorted_in_place(acc: &mut Vec<u32>, other: &[u32]) {
    let mut write = 0_usize;
    let mut i = 0_usize;
    let mut j = 0_usize;
    let a_len = acc.len();
    let b_len = other.len();
    if b_len > a_len.saturating_mul(8) {
        // Galloping / binary search when `other` is much larger than `acc`
        for read in 0..a_len {
            let target = acc[read];
            if j >= b_len {
                break;
            }
            match other[j..].binary_search(&target) {
                Ok(pos) => {
                    acc[write] = target;
                    write += 1;
                    j += pos + 1;
                }
                Err(pos) => {
                    j += pos;
                }
            }
        }
    } else {
        while i < a_len && j < b_len {
            let a = acc[i];
            let b = other[j];
            if a == b {
                acc[write] = a;
                write += 1;
                i += 1;
                j += 1;
            } else if a < b {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    acc.truncate(write);
}

fn serialize_postings(map: &FxHashMap<u64, Vec<u32>>, out: &mut Vec<u8>) {
    for (&gram, list) in map {
        put_u64(out, gram);
        put_varint_u64(out, list.len() as u64);
        let mut prev = 0_u32;
        for (i, &doc_id) in list.iter().enumerate() {
            let delta = if i == 0 { doc_id } else { doc_id - prev };
            prev = doc_id;
            put_varint_u64(out, u64::from(delta));
        }
    }
}

fn deserialize_postings(
    bytes: &[u8],
    cur: &mut usize,
    count: usize,
    doc_count: usize,
) -> io::Result<FxHashMap<u64, Vec<u32>>> {
    let mut map = FxHashMap::with_capacity_and_hasher(count, FxBuildHasher::default());
    for _ in 0..count {
        let gram = read_u64(bytes, cur)?;
        let len = read_varint_u64(bytes, cur)? as usize;
        if len > doc_count || len > bytes.len() - *cur {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid posting list length",
            ));
        }
        let mut list = Vec::with_capacity(len);
        let mut prev = 0_u32;
        for i in 0..len {
            let delta = u32::try_from(read_varint_u64(bytes, cur)?).map_err(io::Error::other)?;
            let val = prev
                .checked_add(delta)
                .filter(|val| (*val as usize) < doc_count && (i == 0 || delta != 0))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid posting document id")
                })?;
            prev = val;
            list.push(val);
        }
        map.insert(gram, list);
    }
    Ok(map)
}

#[inline]
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u128(out: &mut Vec<u8>, v: u128) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_varint_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn read_u32(bytes: &[u8], cur: &mut usize) -> io::Result<u32> {
    if *cur + 4 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u32"));
    }
    let v = u32::from_le_bytes(bytes[*cur..*cur + 4].try_into().unwrap());
    *cur += 4;
    Ok(v)
}
#[inline]
fn read_u64(bytes: &[u8], cur: &mut usize) -> io::Result<u64> {
    if *cur + 8 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u64"));
    }
    let v = u64::from_le_bytes(bytes[*cur..*cur + 8].try_into().unwrap());
    *cur += 8;
    Ok(v)
}
#[inline]
fn read_i64(bytes: &[u8], cur: &mut usize) -> io::Result<i64> {
    if *cur + 8 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof i64"));
    }
    let v = i64::from_le_bytes(bytes[*cur..*cur + 8].try_into().unwrap());
    *cur += 8;
    Ok(v)
}
#[inline]
fn read_u128(bytes: &[u8], cur: &mut usize) -> io::Result<u128> {
    if *cur + 16 > bytes.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof u128"));
    }
    let v = u128::from_le_bytes(bytes[*cur..*cur + 16].try_into().unwrap());
    *cur += 16;
    Ok(v)
}
#[inline]
fn read_varint_u64(bytes: &[u8], cur: &mut usize) -> io::Result<u64> {
    let mut out = 0_u64;
    let mut shift = 0_u32;
    loop {
        if *cur >= bytes.len() || shift >= 64 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof varint"));
        }
        let b = bytes[*cur];
        *cur += 1;
        if shift == 63 && b > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint overflow",
            ));
        }
        out |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}
