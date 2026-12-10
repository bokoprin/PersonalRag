use personalrag_v2::hyper::{HyperIndex, IncrementalSearchSession, build_and_publish_hyper};
use personalrag_v2::simd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn percentile(values: &mut [Duration], p: usize) -> Duration {
    values.sort_unstable();
    let idx = ((values.len() - 1) * p).div_ceil(100);
    values[idx.min(values.len() - 1)]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000_000.0
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().ok_or("usage: hyper_bench ROOT STORE_V3 [REPEATS]")?);
    let store_v3 = PathBuf::from(args.next().ok_or("missing STORE_V3")?);
    let repeats: usize = args
        .next()
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(21)
        .max(1);

    // Ensure no leftover temp directory from a prior interrupted run
    let tmp_dir = root.join("_v32_delta_tmp");
    if tmp_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!("Active SIMD ISA: {} | Threads: {}", simd::active_isa(), threads);

    if store_v3.exists() {
        std::fs::remove_dir_all(&store_v3)?;
    }
    let build_start = Instant::now();
    let (index_path, cap) = build_and_publish_hyper(&root, &store_v3)?;
    let build_time = build_start.elapsed();

    let load_start = Instant::now();
    let v3 = HyperIndex::open(&root, &index_path)?;
    let load_time = load_start.elapsed();

    let throughput_mibs =
        (cap.selected_source_bytes as f64 / (1024.0 * 1024.0)) / build_time.as_secs_f64();
    println!(
        "V3.2 source_bytes={} index_bytes={} ratio={:.6}% files={} blocks={} observed_bigrams={} bloom_bytes={} anchors={} build_ms={:.3} ({:.1} MiB/s) load_ms={:.3}",
        cap.selected_source_bytes,
        cap.total_index_bytes,
        cap.index_source_ratio() * 100.0,
        cap.file_count,
        cap.block_count,
        cap.observed_bigrams,
        cap.bloom_bytes,
        cap.anchor_count,
        ms(build_time),
        throughput_mibs,
        ms(load_time),
    );

    // Mirror the builder's floor-aware capacity gate: the 0.30% hard limit is
    // only enforceable once the corpus budget covers the fixed index-layout
    // floor (header 80 + 256 unigram rows + dense bigram dictionary 10,240 +
    // bloom). Below that the builder does not fail closed, so the bench must
    // not either; report the ratio instead.
    let bench_wpb = cap.block_count.div_ceil(64).max(1);
    let layout_floor_bytes = (80 + 256 * bench_wpb * 8 + 10_240 + cap.bloom_bytes) as u64;
    let gate_budget_bytes = (cap.selected_source_bytes as f64 * 0.003) as u64;
    if gate_budget_bytes >= layout_floor_bytes {
        assert!(
            cap.index_source_ratio() <= 0.003,
            "V3.2 index ratio {:.6}% exceeded 0.30% hard limit!",
            cap.index_source_ratio() * 100.0
        );
    } else {
        eprintln!(
            "note: corpus budget {} B < layout floor {} B; 0.30% limit not enforceable (ratio {:.6}%)",
            gate_budget_bytes, layout_floor_bytes, cap.index_source_ratio() * 100.0
        );
    }

    println!("\n--- Plain Text & Unicode Queries (Persistent MmapPool) ---");
    for (query, expected_hits) in [
        ("abd", 1),
        ("wxyz", 1),
        ("klmno", 1),
        ("abcde", 0),
        ("日本語", 1),
        ("STRASSE", 1),
        ("CAFÉ", 1),
    ] {
        let warm = v3.search_first_batch(query, false)?;
        assert!(
            warm.hits.len() >= expected_hits && (expected_hits != 0 || warm.hits.is_empty()),
            "Unexpected hits for {query:?}: {}",
            warm.hits.len()
        );
        let mut samples = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let t0 = Instant::now();
            let _ = v3.search_first_batch(query, false)?;
            samples.push(t0.elapsed());
        }
        let p50 = percentile(&mut samples, 50);
        println!(
            "query={query:?} hits={} p50_ms={:.4} ({:.1} us) cand_blocks={}",
            warm.hits.len(),
            ms(p50),
            us(p50),
            warm.metrics.candidate_blocks,
        );
    }

    println!("\n--- Multi-Block Parallel SIMD Verification (std::thread::scope) ---");
    for query in ["UNIQUE_V2_SENTINEL", "lorem", "fn ", "nonexistent_multi_block_check"] {
        let warm = v3.search_all(query, false)?;
        let mut samples = Vec::with_capacity(repeats.min(11));
        for _ in 0..repeats.min(11) {
            let t0 = Instant::now();
            let _ = v3.search_all(query, false)?;
            samples.push(t0.elapsed());
        }
        let p50 = percentile(&mut samples, 50);
        let verified_mib = warm.metrics.verification_bytes as f64 / (1024.0 * 1024.0);
        let gbps = if p50.as_secs_f64() > 0.0 {
            (warm.metrics.verification_bytes as f64 / 1e9) / p50.as_secs_f64()
        } else {
            0.0
        };
        println!(
            "search_all({query:?}) hits={} cand_blocks={} verified={:.2} MiB p50_ms={:.4} ({:.1} us) eff_bw={:.2} GB/s",
            warm.hits.len(),
            warm.metrics.candidate_blocks,
            verified_mib,
            ms(p50),
            us(p50),
            gbps,
        );
    }

    println!("\n--- Office (Word/Excel/PowerPoint) & PDF Queries ---");
    for (label, query) in [
        ("Word(.docx)", "DOCX_UNIQUE_NEEDLE_7711"),
        ("Word(.docx) JP", "Word日本語テスト & 検証"),
        ("Excel(.xlsx)", "XLSX_UNIQUE_NEEDLE_8822"),
        ("Excel Formula", "SUM(B1:B500)"),
        ("PowerPoint(.pptx)", "PPTX_UNIQUE_NEEDLE_9933"),
        ("PDF(.pdf)", "PDF_UNIQUE_NEEDLE_6644"),
    ] {
        let cold_t0 = Instant::now();
        let cold = v3.search_first_batch(query, false)?;
        let cold_time = cold_t0.elapsed();
        assert!(!cold.hits.is_empty(), "Missing hit for {label}");
        let mut samples = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let t0 = Instant::now();
            let _ = v3.search_first_batch(query, false)?;
            samples.push(t0.elapsed());
        }
        let p50 = percentile(&mut samples, 50);
        println!(
            "[{label}] hits={} cold_ms={:.4} warm_p50_ms={:.4} ({:.1} us)",
            cold.hits.len(),
            ms(cold_time),
            ms(p50),
            us(p50),
        );
    }

    println!("\n--- Keystroke-by-Keystroke Incremental Search Simulation ---");
    let mut session = IncrementalSearchSession::new(&v3, false, 50);
    for seq in [
        vec!["U", "UN", "UNI", "UNIQ", "UNIQU", "UNIQUE", "UNIQUE_V2", "UNIQUE", "UNIQ"],
        vec!["D", "DO", "DOC", "DOCX", "DOCX_UNIQUE"],
        vec!["日", "日本", "日本語"],
        vec!["P", "PD", "PDF", "PDF_UNIQUE"],
    ] {
        session.clear();
        println!("Sequence: {:?}", seq);
        for q in seq {
            let upd = session.update_query(q)?;
            let mode = if upd.used_history_cache {
                "HISTORY(BS)"
            } else if upd.used_prefix_narrowing {
                "RAM-NARROW"
            } else {
                "SIMD-SCAN"
            };
            println!(
                "  type={q:?} -> hits={:<2} complete={:<5} mode={:<11} time={:.4} ms ({:.1} us)",
                upd.hits.len(),
                upd.is_complete,
                mode,
                ms(upd.elapsed),
                us(upd.elapsed),
            );
        }
    }

    println!("\n--- Live & Durable Delta Overlay (PRV3DEL1) E2E Verification ---");
    std::fs::create_dir_all(&tmp_dir)?;
    let rel_added = Path::new("_v32_delta_tmp/live_added.txt");
    let abs_added = root.join(rel_added);
    std::fs::write(
        &abs_added,
        "PersonalRag V3.2 live delta create test line.\nNeedle: DELTA_CREATE_NEEDLE_2026\n",
    )?;

    // 1) apply_create
    let t0 = Instant::now();
    let created_id = v3.apply_create(rel_added)?;
    let create_dt = t0.elapsed();
    let hit_create = v3.search_first_batch("DELTA_CREATE_NEEDLE_2026", false)?;
    assert_eq!(hit_create.hits.len(), 1, "apply_create hit missing");
    assert_eq!(hit_create.hits[0].file_id, created_id);
    // Also verify IncrementalSearchSession sees the live overlay immediately (generation invalidated)
    let inc_create = session.update_query("DELTA_CREATE_NEEDLE")?;
    assert_eq!(inc_create.hits.len(), 1, "incremental session missed delta create");
    println!(
        "  apply_create:  {:.1} us | search_hits={} | inc_hits={} ({:.1} us)",
        us(create_dt),
        hit_create.hits.len(),
        inc_create.hits.len(),
        us(inc_create.elapsed),
    );

    // 2) apply_modify
    std::fs::write(
        &abs_added,
        "PersonalRag V3.2 live delta modify test line.\nNeedle: DELTA_MODIFY_NEEDLE_9090\n",
    )?;
    let t0 = Instant::now();
    let mod_id = v3.apply_modify(rel_added)?;
    let mod_dt = t0.elapsed();
    let hit_old = v3.search_first_batch("DELTA_CREATE_NEEDLE_2026", false)?;
    let hit_new = v3.search_first_batch("DELTA_MODIFY_NEEDLE_9090", false)?;
    assert_eq!(hit_old.hits.len(), 0, "stale create needle still matched after modify");
    assert_eq!(hit_new.hits.len(), 1, "modified needle missing");
    assert_eq!(hit_new.hits[0].file_id, mod_id);
    println!(
        "  apply_modify:  {:.1} us | old_hits={} | new_hits={}",
        us(mod_dt),
        hit_old.hits.len(),
        hit_new.hits.len(),
    );

    // 3) apply_rename (zero re-indexing on an existing base Office file)
    let old_doc_rel = Path::new("office_docs/spec_report.docx");
    let new_doc_rel = Path::new("office_docs/spec_report_renamed.docx");
    let old_doc_abs = root.join(old_doc_rel);
    let new_doc_abs = root.join(new_doc_rel);
    std::fs::rename(&old_doc_abs, &new_doc_abs)?;
    let t0 = Instant::now();
    let renamed = v3.apply_rename(old_doc_rel, new_doc_rel)?;
    let rename_dt = t0.elapsed();
    assert!(renamed, "apply_rename returned false");
    let hit_renamed = v3.search_first_batch("DOCX_UNIQUE_NEEDLE_7711", false)?;
    assert_eq!(hit_renamed.hits.len(), 1, "renamed docx hit missing");
    let resolved = v3
        .resolve_path(hit_renamed.hits[0].file_id)
        .expect("resolve_path returned None");
    assert_eq!(resolved, new_doc_rel, "resolve_path did not reflect rename");
    println!(
        "  apply_rename:  {:.1} us (zero re-index) | resolved_path={}",
        us(rename_dt),
        resolved.display(),
    );

    // 4) save_delta (PRV3DEL1) + cold reload + <= 0.30% combined cap check
    let t0 = Instant::now();
    let (delta_path, delta_bytes) = v3.save_delta(&store_v3)?;
    let save_dt = t0.elapsed();
    let combined_bytes = v3.total_index_bytes() + delta_bytes as u64;
    let combined_ratio = combined_bytes as f64 / v3.selected_source_bytes() as f64;
    assert!(
        combined_ratio <= 0.003,
        "Base + Delta ratio {:.6}% exceeded 0.30% cap!",
        combined_ratio * 100.0
    );

    let v3_reloaded = HyperIndex::open(&root, &index_path)?;
    let t0 = Instant::now();
    v3_reloaded.load_delta(&delta_path)?;
    let load_delta_dt = t0.elapsed();
    let reloaded_mod = v3_reloaded.search_first_batch("DELTA_MODIFY_NEEDLE_9090", false)?;
    let reloaded_ren = v3_reloaded.search_first_batch("DOCX_UNIQUE_NEEDLE_7711", false)?;
    assert_eq!(reloaded_mod.hits.len(), 1, "reloaded delta modify missing");
    assert_eq!(reloaded_ren.hits.len(), 1, "reloaded delta rename missing");
    assert_eq!(
        v3_reloaded.resolve_path(reloaded_ren.hits[0].file_id).as_deref(),
        Some(new_doc_rel)
    );
    println!(
        "  save_delta:    {:.1} us ({} B) | load_delta: {:.1} us | base+delta={:.6}% (<=0.30% OK)",
        us(save_dt),
        delta_bytes,
        us(load_delta_dt),
        combined_ratio * 100.0,
    );

    // Restore renamed base file immediately
    std::fs::rename(&new_doc_abs, &old_doc_abs)?;
    assert!(v3.apply_rename(new_doc_rel, old_doc_rel)?);

    // 5) apply_delete
    let t0 = Instant::now();
    let deleted = v3.apply_delete(rel_added);
    let del_dt = t0.elapsed();
    assert!(deleted, "apply_delete returned false");
    let _ = std::fs::remove_file(&abs_added);
    let hit_after_del = v3.search_first_batch("DELTA_MODIFY_NEEDLE_9090", false)?;
    assert_eq!(hit_after_del.hits.len(), 0, "deleted file still matched");
    println!(
        "  apply_delete:  {:.1} us | hits_after_delete={}",
        us(del_dt),
        hit_after_del.hits.len(),
    );

    // 6) reconcile_dir (automatic diff scan)
    let rel_rec = Path::new("_v32_delta_tmp/reconcile_auto.txt");
    let abs_rec = root.join(rel_rec);
    std::fs::write(&abs_rec, "Auto reconcile needle: RECONCILE_AUTO_NEEDLE_5555\n")?;
    let t0 = Instant::now();
    let rec1 = v3.reconcile_dir()?;
    let rec1_dt = t0.elapsed();
    assert_eq!(rec1.created, 1, "reconcile_dir did not detect created file");
    let hit_rec = v3.search_first_batch("RECONCILE_AUTO_NEEDLE_5555", false)?;
    assert_eq!(hit_rec.hits.len(), 1, "reconcile_dir created file not searchable");

    std::fs::remove_dir_all(&tmp_dir)?;
    let rec2 = v3.reconcile_dir()?;
    assert_eq!(rec2.deleted, 1, "reconcile_dir did not detect deleted file");
    println!(
        "  reconcile_dir: {:.3} ms (created={}, modified={}, deleted={})",
        ms(rec1_dt),
        rec1.created,
        rec1.modified,
        rec2.deleted,
    );

    println!("\nALL V3.2 PARALLEL SIMD / DELTA OVERLAY / INCREMENTAL / OFFICE / PDF / <=0.30% CHECKS PASSED!");
    Ok(())
}
