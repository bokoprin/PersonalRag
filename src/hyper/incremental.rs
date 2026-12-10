use super::*;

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
                        mmap_holder = MmapSlice::Owned(index.get_plain_mmap_at(sp.file_id, rel_path)?);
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

pub(super) fn extract_line_at(span_bytes: &[u8], target_line: u32, start_line: u32) -> String {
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
pub(super) fn record_hit(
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
