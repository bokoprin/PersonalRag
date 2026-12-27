use super::*;

// ---------------------------------------------------------------------------
// Ultra-Fast Single-Pass Parallel Index Builder
// ---------------------------------------------------------------------------

pub(super) fn collect_files(root: &Path) -> io::Result<Vec<FileEntry>> {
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
pub(super) fn index_folded_ascii_line(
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
pub(super) fn index_folded_line(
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
pub(super) fn has_special_ascii_fold_bytes(raw: &[u8]) -> bool {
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
pub(super) fn ingest_span_bytes(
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
                let mut read_buf = Vec::<u8>::with_capacity(32 * 1024);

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
                        let mut f = File::open(&full_path)?;
                        let cap = entry.size as usize;
                        read_buf.resize(cap, 0);
                        if f.read_exact(&mut read_buf).is_err() {
                            read_buf.clear();
                            let mut f2 = File::open(&full_path)?;
                            f2.read_to_end(&mut read_buf)?;
                        }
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
    let mut q3_df: FxHashMap<u32, u8> = FxHashMap::default();
    q3_df.reserve(65_536);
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
            let cnt = q3_df.entry(g3).or_insert_with(|| {
                observed_q3.push(g3);
                0
            });
            if *cnt <= MAX_RARE_DF {
                *cnt += 1;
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

    let mut catalog_buf = Vec::with_capacity(files.len() * 32);
    let mut prev_path_bytes: Vec<u8> = Vec::with_capacity(128);
    for f in &files {
        let cow = f.rel_path.to_string_lossy();
        let path_bytes = cow.as_bytes();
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
        prev_path_bytes.clear();
        prev_path_bytes.extend_from_slice(path_bytes);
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
        let df = q3_df[&g3];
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
            selected_q3.insert(g3, Vec::with_capacity(df));
            used_anchor_bytes += est_cost;
        }
    }

    if !selected_q3.is_empty() {
        for (bid, blk) in built_blocks.iter().enumerate() {
            let bid_u32 = bid as u32;
            for &entry in &blk.trigrams {
                let g3 = entry & 0x00FF_FFFF;
                if let Some(list) = selected_q3.get_mut(&g3) {
                    let sub = (entry >> 24) as u8;
                    list.push((bid_u32, sub));
                }
            }
        }
    }

    let mut anchor_entries: Vec<u64> = Vec::with_capacity(selected_q3.len());
    let mut postings_buf: Vec<u8> = Vec::new();
    for (g3, list) in selected_q3 {
        if list.is_empty() {
            continue;
        }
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
pub(super) fn compute_span_sub_window(
    span_bytes: &[u8],
    blk_off: usize,
    sub: u8,
) -> Option<(usize, usize)> {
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
pub(super) fn base_line_at_offset(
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
