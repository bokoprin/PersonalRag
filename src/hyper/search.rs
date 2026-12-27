use super::*;

type FilterCandidatesResult = (Vec<(usize, u8)>, bool, Option<usize>, Option<u8>);
type VerifyResults = Vec<Mutex<Option<Result<(Vec<SearchHit>, u64)>>>>;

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

    pub(super) fn invalidate_caches(&self, file_id: u32) {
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
    pub(super) fn get_plain_mmap_base(
        &self,
        file_id: u32,
        rel_path: &Path,
    ) -> Result<MmapSlice<'_>> {
        let slot = &self.base_mmaps[file_id as usize];
        if let Some(view) = slot.get() {
            return Ok(MmapSlice::Borrowed(view));
        }
        let full = self.root.join(rel_path);
        let view = MmapView::open(&full)?;
        let _ = slot.set(view);
        Ok(MmapSlice::Borrowed(
            slot.get().expect("OnceLock initialized"),
        ))
    }

    #[cfg(windows)]
    pub(super) fn get_plain_mmap_base(
        &self,
        file_id: u32,
        rel_path: &Path,
    ) -> Result<MmapSlice<'_>> {
        Ok(MmapSlice::Owned(self.get_plain_mmap_at(file_id, rel_path)?))
    }

    #[cfg(windows)]
    pub(super) fn get_plain_mmap_at(
        &self,
        _file_id: u32,
        rel_path: &Path,
    ) -> Result<Arc<MmapView>> {
        // Unmap after verification so editors can overwrite a source between searches.
        Ok(Arc::new(MmapView::open(&self.root.join(rel_path))?))
    }

    #[cfg(not(windows))]
    #[inline]
    pub(super) fn get_plain_mmap_at(&self, file_id: u32, rel_path: &Path) -> Result<Arc<MmapView>> {
        if let Ok(pool) = self.mmap_pool.lock()
            && let Some(hit) = pool.get(file_id)
        {
            return Ok(hit);
        }
        let full = self.root.join(rel_path);
        let view = Arc::new(MmapView::open(&full)?);
        if let Ok(mut pool) = self.mmap_pool.lock() {
            pool.insert(file_id, Arc::clone(&view));
        }
        Ok(view)
    }

    #[inline]
    pub(super) fn get_doc_bytes_at(
        &self,
        file_id: u32,
        rel_path: &Path,
        kind: DocKind,
    ) -> Result<Arc<Vec<u8>>> {
        if let Ok(cache) = self.doc_cache.lock()
            && let Some(hit) = cache.get(file_id)
        {
            return Ok(hit);
        }
        let full = self.root.join(rel_path);
        let extracted = Arc::new(hyper_doc::extract_logical_units_bytes(&full, kind)?);
        if let Ok(mut cache) = self.doc_cache.lock() {
            cache.insert(file_id, Arc::clone(&extracted));
        }
        Ok(extracted)
    }

    #[inline]
    pub(super) fn bloom_contains(&self, tagged: u64) -> bool {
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
    pub(super) fn lookup_bigram_row(&self, bg: usize) -> Option<usize> {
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
    pub(super) fn lookup_anchor(&self, kind: u64, gram: u64) -> Option<u64> {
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

    pub(super) fn decode_anchor_blocks(&self, entry: u64, out: &mut Vec<(usize, u8)>) {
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

    pub(super) fn filter_candidates(&self, folded: &[u8]) -> FilterCandidatesResult {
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
        if folded.len() >= 3 && self.anchor_count > 0 {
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

        if self.words_per_bitmap == 1 {
            let mut word = if self.block_count == 64 {
                !0_u64
            } else {
                (1_u64 << self.block_count) - 1
            };
            if folded.len() == 1 {
                let row_off = self.unigram_offset + (folded[0] as usize) * 8;
                word &= read_u64_le(data, row_off);
            } else {
                let rows_base = self.bigram_offset + 10_240;
                for w in folded.windows(2) {
                    let Some(row) = self.lookup_bigram_row(k2(w[0], w[1])) else {
                        return (Vec::new(), true, None, None);
                    };
                    word &= read_u64_le(data, rows_base + row * 8);
                    if word == 0 {
                        return (Vec::new(), false, None, None);
                    }
                }
            }
            let mut candidates = Vec::with_capacity(word.count_ones() as usize);
            while word != 0 {
                let bid = word.trailing_zeros() as usize;
                candidates.push((bid, SUB_FULL_BLOCK));
                word &= word - 1;
            }
            return (candidates, false, None, None);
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
    pub(super) fn collect_ascii_fold_triggers(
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
    #[inline]
    fn is_exact_utf8_cjk_bytes(bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let mut i = 0_usize;
        let len = bytes.len();
        while i < len {
            let b0 = bytes[i];
            if b0 < 0x80 {
                if !matches!(b0, 0x20..=0x40 | 0x5B..=0x60 | 0x7B..=0x7E) {
                    return false;
                }
                i += 1;
            } else if (b0 & 0xF0) == 0xE0 && i + 2 < len {
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 {
                    return false;
                }
                let cp = (((b0 & 0x0F) as u32) << 12)
                    | (((b1 & 0x3F) as u32) << 6)
                    | ((b2 & 0x3F) as u32);
                if !matches!(
                    cp,
                    0x3000..=0x303F
                        | 0x3041..=0x3096
                        | 0x30A1..=0x30FC
                        | 0x3400..=0x4DBF
                        | 0x4E00..=0x9FFF
                ) {
                    return false;
                }
                i += 3;
            } else {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn verify_slice_literal(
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
        if !query_is_ascii && Self::is_exact_utf8_cjk_bytes(query_bytes) {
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
                    simd::scan_matches_cs(tail, query_bytes, current_line, &mut emit);
                } else {
                    simd::scan_matches_ascii_ci(tail, query_bytes, current_line, |p, l, c| {
                        emit(p, l, c)
                    });
                }
            }
            return;
        }

        // Exact-UTF8-safe CJK fast path: CJK Unified Ideographs (U+4E00..=U+9FFF, U+3400..=U+4DBF)
        // and CJK punctuation (U+3000..=U+303F) have zero NFC decompositions, zero compositions,
        // and zero case foldings, so raw UTF-8 SIMD memmem_cs is 100% exact.
        if !query_is_ascii
            && !query_bytes.is_empty()
            && std::str::from_utf8(query_bytes).is_ok_and(|qs| {
                qs.chars().all(
                    |c| matches!(c as u32, 0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF),
                )
            })
        {
            let mut search_pos = 0_usize;
            let mut counted_until = 0_usize;
            let mut current_line = start_line;
            while search_pos < span_bytes.len() {
                if (emitted & 63) == 0 && stop_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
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
                if emitted >= max_per_file {
                    return;
                }
                search_pos = abs_pos + 1;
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
        if norm_query_is_ascii {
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
    pub(super) fn fold_for_index_fast<'a>(bytes: &[u8], stack: &'a mut [u8; 128]) -> Cow<'a, [u8]> {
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

    pub(super) fn search_literal(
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
            let results: VerifyResults = (0..chunks.len()).map(|_| Mutex::new(None)).collect();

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
                                            mmap_holder = MmapSlice::Owned(v);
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
                        if cur_blk_off >= sub_hi {
                            break;
                        }
                        if blk_off <= sub_lo {
                            continue;
                        }
                    }
                    if !ov.tombstones.is_empty() && ov.tombstones.contains(&sp.file_id) {
                        continue;
                    }
                    let entry = &self.files[sp.file_id as usize];
                    let override_path = if ov.path_overrides.is_empty() {
                        None
                    } else {
                        ov.path_overrides.get(&sp.file_id)
                    };
                    let rel_path = override_path
                        .map(PathBuf::as_path)
                        .unwrap_or(&entry.rel_path);
                    let doc_holder;
                    let mmap_holder;
                    let full_slice: &[u8] = if entry.kind.is_document() {
                        doc_holder = self.get_doc_bytes_at(sp.file_id, rel_path, entry.kind)?;
                        doc_holder.as_slice()
                    } else if override_path.is_some() {
                        mmap_holder =
                            MmapSlice::Owned(self.get_plain_mmap_at(sp.file_id, rel_path)?);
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

    pub(super) fn search_pattern<F>(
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
            if let Some(folded) = folded_anchor.as_deref()
                && !up.may_match(folded)
            {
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
                if !ov.tombstones.is_empty() && ov.tombstones.contains(&sp.file_id) {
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
