use super::*;

impl ContentIndex {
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

        let limit = request.max_files.max(1);
        let slots: Vec<usize> = match candidates {
            Some(slots) => slots.into_iter().map(|s| s as usize).collect(),
            None => (0..self.state.docs.len()).collect(),
        };
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        // Parallel evaluation only pays off when per-candidate work is
        // substantial (large bodies); for small bodies thread spawn/join
        // overhead dominates and the sequential early-stop is faster.
        let avg_body_len = if slots.is_empty() {
            0
        } else {
            slots
                .iter()
                .map(|&s| self.state.docs[s].body_raw_len as u64)
                .sum::<u64>()
                / slots.len() as u64
        };
        if slots.len() >= 1024 && threads > 1 && avg_body_len >= 32_768 {
            // Parallel decompress + match in windows of `limit + 1` candidates,
            // merged in slot order. A window is enough to fill `limit` matches
            // (plus one extra to detect `more`), so dense queries never
            // evaluate more candidates than the sequential path.
            let state = &self.state;
            let pattern = &pattern;
            let name_filter = &name_filter;
            let mut rows = Vec::with_capacity(limit.min(128));
            let mut examined = 0_usize;
            let mut more = false;
            'chunks: for chunk in slots.chunks(limit + 1) {
                if chunk.len() < 32 {
                    // Small window: evaluate sequentially (thread spawn cost
                    // would dominate).
                    let mut body_buf = Vec::with_capacity(8192);
                    let mut chunk_rows = Vec::new();
                    for &slot in chunk {
                        let doc = &state.docs[slot];
                        if !doc.has_body {
                            continue;
                        }
                        let path = Path::new(&doc.path);
                        if !name_filter.matches_path(path, &doc.path, doc.directory) {
                            continue;
                        }
                        examined += 1;
                        if state.decompress_body(slot, &mut body_buf).is_err() {
                            continue;
                        }
                        let body = if crate::simd::is_all_ascii(&body_buf) {
                            // SAFETY: all bytes are < 0x80, hence valid UTF-8
                            unsafe { std::str::from_utf8_unchecked(&body_buf) }
                        } else {
                            let Ok(s) = std::str::from_utf8(&body_buf) else {
                                continue;
                            };
                            s
                        };
                        let matches = pattern.find_matches(path, body, doc.foldable_non_ascii);
                        if matches.is_empty() {
                            continue;
                        }
                        let (parent, name) = split_parent_name(&doc.path);
                        chunk_rows.push(GuiResultRow {
                            file_id: doc.id,
                            name: name.to_owned(),
                            relative_path: PathBuf::from(parent),
                            absolute_path: PathBuf::from(&doc.path),
                            size: doc.size,
                            modified_ns: doc.modified_ns,
                            kind: MetadataFileKind::File,
                            matches,
                        });
                    }
                    for row in chunk_rows {
                        if rows.len() == limit {
                            more = true;
                            break 'chunks;
                        }
                        rows.push(row);
                    }
                    continue;
                }
                // Search jobs borrow `state`/`pattern`/`name_filter`, so
                // Scoped spawn (only reached for large-candidate, large-body queries).
                // here (only reached for large-candidate, large-body queries).
                let sub_size = chunk.len().div_ceil(threads);
                let mut chunk_results: Vec<(Vec<GuiResultRow>, usize)> = Vec::new();
                std::thread::scope(|scope| {
                    let mut handles = Vec::new();
                    for sub in chunk.chunks(sub_size) {
                        handles.push(scope.spawn(move || {
                            let mut body_buf = Vec::with_capacity(8192);
                            let mut out = Vec::new();
                            let mut examined = 0_usize;
                            for &slot in sub {
                                let doc = &state.docs[slot];
                                if !doc.has_body {
                                    continue;
                                }
                                let path = Path::new(&doc.path);
                                if !name_filter.matches_path(path, &doc.path, doc.directory) {
                                    continue;
                                }
                                examined += 1;
                                if state.decompress_body(slot, &mut body_buf).is_err() {
                                    continue;
                                }
                                let body = if crate::simd::is_all_ascii(&body_buf) {
                                    // SAFETY: all bytes are < 0x80, hence valid UTF-8
                                    unsafe { std::str::from_utf8_unchecked(&body_buf) }
                                } else {
                                    let Ok(s) = std::str::from_utf8(&body_buf) else {
                                        continue;
                                    };
                                    s
                                };
                                let matches =
                                    pattern.find_matches(path, body, doc.foldable_non_ascii);
                                if matches.is_empty() {
                                    continue;
                                }
                                let (parent, name) = split_parent_name(&doc.path);
                                out.push(GuiResultRow {
                                    file_id: doc.id,
                                    name: name.to_owned(),
                                    relative_path: PathBuf::from(parent),
                                    absolute_path: PathBuf::from(&doc.path),
                                    size: doc.size,
                                    modified_ns: doc.modified_ns,
                                    kind: MetadataFileKind::File,
                                    matches,
                                });
                            }
                            (out, examined)
                        }));
                    }
                    for handle in handles {
                        chunk_results.push(handle.join().expect("content search worker"));
                    }
                });
                for (chunk_rows, chunk_examined) in chunk_results {
                    examined += chunk_examined;
                    for row in chunk_rows {
                        if rows.len() == limit {
                            more = true;
                            break 'chunks;
                        }
                        rows.push(row);
                    }
                }
            }
            let stats = GuiSearchStats {
                elapsed: started.elapsed(),
                candidate_content_hits: examined,
                returned_files: rows.len(),
                ..GuiSearchStats::default()
            };
            return Ok((GuiSearchResponse { rows, stats }, more));
        }
        let mut rows = Vec::with_capacity(limit.min(128));
        let mut examined = 0_usize;
        let mut more = false;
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
            // Early-exit prefix decode for SIMD fast-path literal queries:
            // decode geometrically and stop once matches are fully formed.
            let literal_fast = match &pattern {
                CompiledContentPattern::Literal {
                    needle,
                    case_sensitive,
                    ascii_only,
                    exact_utf8_safe,
                    pure_cjk_exact,
                } if !needle.is_empty()
                    && (*pure_cjk_exact
                        || (*exact_utf8_safe && !doc.foldable_non_ascii)
                        || (*ascii_only && !doc.foldable_non_ascii)) =>
                {
                    Some((needle.as_slice(), *case_sensitive))
                }
                _ => None,
            };
            if let Some((needle, case_sensitive)) = literal_fast {
                let mut decode_limit = 16_384_usize;
                loop {
                    let Ok(decoded) =
                        self.state
                            .decompress_body_prefix(slot, &mut body_buf, decode_limit)
                    else {
                        return false;
                    };
                    let complete = decoded >= doc.body_raw_len as usize;
                    if let Some(matches) = query::prefix_literal_matches(
                        path,
                        &body_buf[..decoded],
                        needle,
                        case_sensitive,
                        complete,
                    ) {
                        if matches.is_empty() && complete {
                            return false;
                        }
                        if !matches.is_empty() {
                            if rows.len() == limit {
                                more = true;
                                return true;
                            }
                            let (parent, name) = split_parent_name(&doc.path);
                            rows.push(GuiResultRow {
                                file_id: doc.id,
                                name: name.to_owned(),
                                relative_path: PathBuf::from(parent),
                                absolute_path: PathBuf::from(&doc.path),
                                size: doc.size,
                                modified_ns: doc.modified_ns,
                                kind: MetadataFileKind::File,
                                matches,
                            });
                            return false;
                        }
                    }
                    if complete {
                        return false;
                    }
                    decode_limit = (decode_limit * 2).max(decoded + 1);
                }
            }
            if self.state.decompress_body(slot, &mut body_buf).is_err() {
                return false;
            }
            let body = if crate::simd::is_all_ascii(&body_buf) {
                // SAFETY: all bytes are < 0x80, hence valid UTF-8
                unsafe { std::str::from_utf8_unchecked(&body_buf) }
            } else {
                let Ok(s) = std::str::from_utf8(&body_buf) else {
                    return false;
                };
                s
            };
            let matches = pattern.find_matches(path, body, doc.foldable_non_ascii);
            if matches.is_empty() {
                return false;
            }
            if rows.len() == limit {
                more = true;
                return true;
            }
            let (parent, name) = split_parent_name(&doc.path);
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: name.to_owned(),
                relative_path: PathBuf::from(parent),
                absolute_path: PathBuf::from(&doc.path),
                size: doc.size,
                modified_ns: doc.modified_ns,
                kind: MetadataFileKind::File,
                matches,
            });
            false
        };

        for slot in slots {
            if check_slot(slot) {
                break;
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
            let limit = request.max_files.max(1);
            let mut rows = Vec::with_capacity(limit.min(128));
            let mut more = false;
            let pure_ext = compiled.is_pure_extensions();
            'outer: for ext in exts {
                if let Some(list) = self.state.ext_postings.get(ext) {
                    for &slot in list {
                        let doc = &self.state.docs[slot as usize];
                        let path = Path::new(&doc.path);
                        if !pure_ext && !compiled.matches_path(path, &doc.path, doc.directory) {
                            continue;
                        }
                        if rows.len() >= limit {
                            more = true;
                            break 'outer;
                        }
                        let (parent, name) = split_parent_name(&doc.path);
                        rows.push(GuiResultRow {
                            file_id: doc.id,
                            name: name.to_owned(),
                            relative_path: PathBuf::from(parent),
                            absolute_path: PathBuf::from(&doc.path),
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

        let limit = request.max_files.max(1);
        let mut rows = Vec::with_capacity(limit.min(128));
        let mut more = false;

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
            let (parent, name) = split_parent_name(&doc.path);
            rows.push(GuiResultRow {
                file_id: doc.id,
                name: name.to_owned(),
                relative_path: PathBuf::from(parent),
                absolute_path: PathBuf::from(&doc.path),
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
