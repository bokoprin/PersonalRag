use super::*;

impl ContentIndex {
    pub fn update_batch(
        &mut self,
        scan: i64,
        sources: &[ContentSource],
        extractor: &ExtractorConfig,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<ContentProgress> {
        let latest = current_generation(&self.store)?;
        if latest != scan {
            return Err(io::Error::other("a newer content scan has started").into());
        }
        let mut progress = ContentProgress::default();
        let mut to_index: Vec<(&ContentSource, String, bool)> = Vec::new();

        for source in sources {
            if stopped() {
                break;
            }
            progress.visited += 1;
            let path_str = source.path.to_string_lossy();
            let wants_body = !source.directory && supports_content(&source.path);

            if let Some(&slot) = self.state.path_to_slot.get(path_str.as_ref()) {
                let doc = &mut self.state.docs[slot];
                if doc.size == source.size
                    && doc.modified_ns == source.modified_ns
                    && (!wants_body || (source.modified_ns != 0 && doc.has_body))
                    && doc.directory == source.directory
                {
                    doc.seen = scan;
                    continue;
                }
            }
            to_index.push((source, path_str.into_owned(), wants_body));
        }

        let workers = recommended_bg_threads().max(2).min(to_index.len());
        if to_index.len() >= 16 && workers > 1 {
            struct PrecomputedMeta {
                path: String,
                size: u64,
                modified_ns: u128,
                directory: bool,
                skipped: bool,
                has_body: bool,
                foldable_non_ascii: bool,
                comp_start: usize,
                comp_end: usize,
                raw_len: u32,
                name_start: usize,
                name_end: usize,
                body_start: usize,
                body_end: usize,
            }
            #[derive(Default)]
            struct WorkerBatch {
                items: Vec<PrecomputedMeta>,
                comp_arena: Vec<u8>,
                name_grams_arena: Vec<u64>,
                body_grams_arena: Vec<u64>,
            }
            let chunk_size = to_index.len().div_ceil(workers);
            let chunks: Vec<Vec<(ContentSource, String, bool)>> = to_index
                .chunks(chunk_size)
                .map(|c| {
                    c.iter()
                        .map(|(src, path, wants)| ((*src).clone(), path.clone(), *wants))
                        .collect()
                })
                .collect();
            let results: Vec<WorkerBatch> = std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for mut chunk in chunks {
                    let extractor = extractor.clone();
                    handles.push(scope.spawn(move || {
                        let mut pacer = BackgroundPacer::low_impact();
                        let mut items = Vec::with_capacity(chunk.len());
                        let mut comp_arena = Vec::with_capacity(chunk.len() * 1024);
                        let mut name_grams_arena = Vec::with_capacity(chunk.len() * 24);
                        let mut body_grams_arena = Vec::with_capacity(chunk.len() * 128);
                        let mut gram_tmp = Vec::with_capacity(2048);
                        for (source, path_str, wants_body) in chunk.iter_mut() {
                            pacer.checkpoint();
                            let name_start = name_grams_arena.len();
                            if path_str.contains('\\') {
                                let norm_path = path_str.replace('\\', "/");
                                extract_document_grams(&norm_path, &mut gram_tmp);
                            } else {
                                extract_document_grams(path_str, &mut gram_tmp);
                            }
                            name_grams_arena.extend_from_slice(&gram_tmp);
                            let name_end = name_grams_arena.len();
                            let owned_path = std::mem::take(path_str);
                            if *wants_body {
                                match read_stable_text(&source.path, &extractor) {
                                    Ok(text) => {
                                        let raw = text.as_bytes();
                                        let foldable = has_foldable_non_ascii(raw);
                                        let comp_start = comp_arena.len();
                                        compress::compress_into(raw, &mut comp_arena);
                                        let comp_end = comp_arena.len();
                                        extract_document_grams(&text, &mut gram_tmp);
                                        let body_start = body_grams_arena.len();
                                        body_grams_arena.extend_from_slice(&gram_tmp);
                                        let body_end = body_grams_arena.len();
                                        items.push(PrecomputedMeta {
                                            path: owned_path,
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: false,
                                            has_body: true,
                                            foldable_non_ascii: foldable,
                                            comp_start,
                                            comp_end,
                                            raw_len: raw.len() as u32,
                                            name_start,
                                            name_end,
                                            body_start,
                                            body_end,
                                        });
                                    }
                                    Err(_) => {
                                        items.push(PrecomputedMeta {
                                            path: owned_path,
                                            size: source.size,
                                            modified_ns: source.modified_ns,
                                            directory: source.directory,
                                            skipped: true,
                                            has_body: false,
                                            foldable_non_ascii: false,
                                            comp_start: 0,
                                            comp_end: 0,
                                            raw_len: 0,
                                            name_start,
                                            name_end,
                                            body_start: 0,
                                            body_end: 0,
                                        });
                                    }
                                }
                            } else {
                                items.push(PrecomputedMeta {
                                    path: owned_path,
                                    size: source.size,
                                    modified_ns: source.modified_ns,
                                    directory: source.directory,
                                    skipped: false,
                                    has_body: false,
                                    foldable_non_ascii: false,
                                    comp_start: 0,
                                    comp_end: 0,
                                    raw_len: 0,
                                    name_start,
                                    name_end,
                                    body_start: 0,
                                    body_end: 0,
                                });
                            }
                        }
                        WorkerBatch {
                            items,
                            comp_arena,
                            name_grams_arena,
                            body_grams_arena,
                        }
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("index worker"))
                    .collect()
            });
            for batch in results {
                for item in batch.items {
                    if item.skipped {
                        progress.skipped += 1;
                    }
                    self.state.upsert_precomputed(
                        item.path,
                        item.size,
                        item.modified_ns,
                        scan,
                        item.directory,
                        item.has_body,
                        item.foldable_non_ascii,
                        &batch.comp_arena[item.comp_start..item.comp_end],
                        item.raw_len,
                        &batch.name_grams_arena[item.name_start..item.name_end],
                        &batch.body_grams_arena[item.body_start..item.body_end],
                    );
                }
            }
        } else {
            for (source, path_str, wants_body) in to_index {
                if stopped() {
                    break;
                }
                self.pacer.checkpoint();
                let body = if wants_body {
                    match read_stable_text(&source.path, extractor) {
                        Ok(text) => Some(text),
                        Err(_) => {
                            progress.skipped += 1;
                            None
                        }
                    }
                } else {
                    None
                };
                self.state.upsert_doc(
                    path_str,
                    source.size,
                    source.modified_ns,
                    scan,
                    source.directory,
                    body.as_deref(),
                    &mut self.gram_scratch,
                );
            }
        }
        Ok(progress)
    }

    pub fn finish_scan(&mut self, scan: i64) -> Result<usize> {
        let latest = current_generation(&self.store)?;
        let with_body = if latest == scan {
            self.state.prune_unseen_and_compact(scan)
        } else {
            self.state.docs.iter().filter(|d| d.has_body).count()
        };
        if latest == scan {
            self.state.save(&self.store, scan)?;
            self.state.dirty_snapshot = false;
        }
        Ok(with_body)
    }

    pub fn preserve_unreadable_folder(&mut self, scan: i64, folder: &Path) -> Result<()> {
        let prefix = format!(
            "{}{}",
            folder.display().to_string().trim_end_matches(['\\', '/']),
            std::path::MAIN_SEPARATOR
        );
        self.state.mark_seen_prefix(scan, &prefix);
        Ok(())
    }
}
