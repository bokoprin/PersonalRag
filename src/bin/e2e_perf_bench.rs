//! Reproducible end-to-end performance benchmark across all PersonalRag layers:
//! - ContentIndex (GUI persistent index: build, disk size, incremental, name/content search, bg jitter)
//! - V2 MetadataIndex (50k records build & search)
//! - V2 PersistentIndex (publish & search)
//! - V3.2 HyperIndex (build, disk size, search, IncrementalSearchSession)

use personalrag_v2::content_index::{ContentIndex, ContentSource};
use personalrag_v2::extraction::ExtractorConfig;
use personalrag_v2::gui::{GuiContentMode, GuiFileScope, GuiSearchRequest};
use personalrag_v2::hyper::{HyperIndex, IncrementalSearchSession, build_and_publish_hyper};
use personalrag_v2::{
    MetadataIndex, MetadataRecord, MetadataSearchRequest, load_latest, publish_generation, simd,
};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn percentile_us(samples: &mut [u64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() as f64 * pct).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[idx] as f64 / 1000.0 // ns -> us
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0_u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(m) = entry.metadata() {
                total += m.len();
            }
        }
    }
    total
}

fn read_vm_hwm_kb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    return rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
        }
    }
    0
}

fn generate_corpus(root: &Path, file_count: usize) -> (Vec<ContentSource>, u64) {
    let mut sources = Vec::with_capacity(file_count + 32);
    let mut total_bytes = 0_u64;
    let dirs = [
        "src/core",
        "src/gui",
        "src/engine",
        "docs/specs",
        "docs/設計書",
        "logs/2026",
        "notes/給与",
        "scripts/tools",
    ];
    for d in &dirs {
        let p = root.join(d);
        fs::create_dir_all(&p).unwrap();
        sources.push(ContentSource {
            path: p,
            size: 0,
            modified_ns: 1_000_000,
            directory: true,
        });
    }

    let exts = ["rs", "md", "txt", "toml", "log", "json", "py", "ts"];
    let base_block = concat!(
        "pub fn process_pipeline_chunk(input: &[u8], out: &mut Vec<u8>) -> usize {\n",
        "    // Deterministic local desktop search engine indexing payload\n",
        "    let mut acc = 0usize;\n",
        "    for &b in input { acc = acc.wrapping_add(b as usize); }\n",
        "    out.extend_from_slice(input);\n",
        "    acc\n",
        "}\n",
        "仕様書メモ: 高速ローカル検索エンジンの設計とキャッシュ最適化の記録。\n",
        "Performance target: sub-millisecond query latency and minimal disk footprint.\n",
    );

    for i in 0..file_count {
        let dir = dirs[i % dirs.len()];
        let ext = exts[i % exts.len()];
        let fname = if i % 7 == 0 {
            format!("設計書_モジュール_{i:04}.{ext}")
        } else {
            format!("module_{i:04}_handler.{ext}")
        };
        let path = root.join(dir).join(fname);
        let mut content = String::with_capacity(4096);
        let repeats = 6 + (i % 6);
        for r in 0..repeats {
            content.push_str(&format!("// file={i} section={r}\n"));
            content.push_str(base_block);
        }
        if i == 42 || i == 1337 {
            content.push_str("UNIQUE_RARE_NEEDLE_ALPHA_999\n");
        }
        if i % 100 == 0 {
            content.push_str("今月の給与明細を確認してください。\n");
        }
        if i % 250 == 0 {
            content.push_str("Straße und Café normalization check.\n");
        }
        let bytes = content.as_bytes();
        fs::write(&path, bytes).unwrap();
        total_bytes += bytes.len() as u64;
        sources.push(ContentSource {
            path,
            size: bytes.len() as u64,
            modified_ns: 1_000_000 + i as u128,
            directory: false,
        });
    }
    (sources, total_bytes)
}

fn bench_op<F: FnMut()>(iters: usize, mut f: F) -> (f64, f64) {
    // Warmup
    for _ in 0..3 {
        f();
    }
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        times.push(t0.elapsed().as_nanos() as u64);
    }
    let p50 = percentile_us(&mut times, 0.50);
    let p95 = percentile_us(&mut times, 0.95);
    (p50, p95)
}

fn main() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("personalrag-e2e-bench-{nanos}"));
    let root = base.join("corpus");
    let store_ci = base.join("store_content");
    let store_v2 = base.join("store_v2");
    let store_hyper = base.join("store_hyper");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&store_ci).unwrap();
    fs::create_dir_all(&store_v2).unwrap();
    fs::create_dir_all(&store_hyper).unwrap();

    println!(
        "=== PersonalRag E2E Benchmark (ISA: {}) ===",
        simd::active_isa()
    );
    let file_count = 2000;
    let (mut sources, source_bytes) = generate_corpus(&root, file_count);
    println!(
        "CORPUS: files={file_count} source_bytes={source_bytes} ({:.2} MiB)",
        source_bytes as f64 / (1024.0 * 1024.0)
    );

    // ------------------------------------------------------------------
    // 1. ContentIndex (GUI persistent index)
    // ------------------------------------------------------------------
    let extractor = ExtractorConfig::default();
    let t0 = Instant::now();
    let mut ci = ContentIndex::open(&store_ci).unwrap();
    let gen1 = ci.begin_scan().unwrap();
    for chunk in sources.chunks(1024) {
        ci.update_batch(gen1, chunk, &extractor, &|| false).unwrap();
    }
    let indexed_docs = ci.finish_scan(gen1).unwrap();
    let ci_build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let ci_disk_bytes = dir_size_bytes(&store_ci);
    let ci_ratio = (ci_disk_bytes as f64 / source_bytes as f64) * 100.0;
    let ci_mb_s = (source_bytes as f64 / (1024.0 * 1024.0)) / (ci_build_ms / 1000.0);
    println!(
        "CI_BUILD: ms={ci_build_ms:.2} throughput_mbs={ci_mb_s:.2} docs={indexed_docs} disk_bytes={ci_disk_bytes} ratio_pct={ci_ratio:.2}"
    );

    // Incremental no-op rescan
    let t0 = Instant::now();
    let gen2 = ci.begin_scan().unwrap();
    for chunk in sources.chunks(1024) {
        ci.update_batch(gen2, chunk, &extractor, &|| false).unwrap();
    }
    ci.finish_scan(gen2).unwrap();
    let ci_noop_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Incremental 50-file modify
    for src in sources.iter_mut().filter(|s| !s.directory).take(50) {
        let mut bytes = fs::read(&src.path).unwrap();
        bytes.extend_from_slice(b"\nMODIFIED_DELTA_MARKER_2026\n");
        fs::write(&src.path, &bytes).unwrap();
        src.size = bytes.len() as u64;
        src.modified_ns += 9999;
    }
    let t0 = Instant::now();
    let gen3 = ci.begin_scan().unwrap();
    for chunk in sources.chunks(1024) {
        ci.update_batch(gen3, chunk, &extractor, &|| false).unwrap();
    }
    ci.finish_scan(gen3).unwrap();
    let ci_inc50_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("CI_INCREMENTAL: noop_rescan_ms={ci_noop_ms:.2} mod50_rescan_ms={ci_inc50_ms:.2}");

    // ContentIndex filename searches
    let (n_ascii_p50, n_ascii_p95) = bench_op(40, || {
        let r = ci
            .search_names(
                &GuiSearchRequest {
                    file_query: "module_042".into(),
                    ..GuiSearchRequest::default()
                },
                false,
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (n_jp_p50, n_jp_p95) = bench_op(40, || {
        let r = ci
            .search_names(
                &GuiSearchRequest {
                    file_query: "設計".into(),
                    ..GuiSearchRequest::default()
                },
                false,
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (n_ext_p50, n_ext_p95) = bench_op(40, || {
        let r = ci
            .search_names(
                &GuiSearchRequest {
                    file_query: "ext:rs;md".into(),
                    ..GuiSearchRequest::default()
                },
                false,
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (n_re_p50, n_re_p95) = bench_op(40, || {
        let r = ci
            .search_names(
                &GuiSearchRequest {
                    file_query: "^module_0[0-9]{3}_handler\\.rs$".into(),
                    file_scope: GuiFileScope::Filename,
                    ..GuiSearchRequest::default()
                },
                true,
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (n_zero_p50, n_zero_p95) = bench_op(40, || {
        let r = ci
            .search_names(
                &GuiSearchRequest {
                    file_query: "zzzz_not_found_xyz".into(),
                    ..GuiSearchRequest::default()
                },
                false,
                false,
            )
            .unwrap();
        assert!(r.0.rows.is_empty());
    });
    println!(
        "CI_NAME_US: ascii={n_ascii_p50:.1}/{n_ascii_p95:.1} jp={n_jp_p50:.1}/{n_jp_p95:.1} ext={n_ext_p50:.1}/{n_ext_p95:.1} regex={n_re_p50:.1}/{n_re_p95:.1} zero={n_zero_p50:.1}/{n_zero_p95:.1}"
    );

    // ContentIndex content searches
    let (c_rare_p50, c_rare_p95) = bench_op(30, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "UNIQUE_RARE_NEEDLE_ALPHA_999".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(r.0.rows.len(), 2);
    });
    let (c_common_p50, c_common_p95) = bench_op(20, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "process_pipeline_chunk".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(r.0.rows.len(), 100);
    });
    let (c_jp1_p50, c_jp1_p95) = bench_op(30, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "給".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (c_jp2_p50, c_jp2_p95) = bench_op(30, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "給与".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert!(!r.0.rows.is_empty());
    });
    let (c_re_p50, c_re_p95) = bench_op(20, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "unique_rare_[a-z_]+_999".into(),
                    content_mode: GuiContentMode::Regex,
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(r.0.rows.len(), 2);
    });
    let (c_zero_p50, c_zero_p95) = bench_op(30, || {
        let r = ci
            .search(
                &GuiSearchRequest {
                    content_query: "totally_missing_needle_98765".into(),
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert!(r.0.rows.is_empty());
    });
    println!(
        "CI_CONTENT_US: rare={c_rare_p50:.1}/{c_rare_p95:.1} common={c_common_p50:.1}/{c_common_p95:.1} jp1={c_jp1_p50:.1}/{c_jp1_p95:.1} jp2={c_jp2_p50:.1}/{c_jp2_p95:.1} regex={c_re_p50:.1}/{c_re_p95:.1} zero={c_zero_p50:.1}/{c_zero_p95:.1}"
    );

    // Concurrent foreground search latency while background indexing runs
    let stop_bg = Arc::new(AtomicBool::new(false));
    let stop_bg_clone = Arc::clone(&stop_bg);
    let store_bg = store_ci.clone();
    let sources_bg = sources.clone();
    let bg_handle = std::thread::spawn(move || {
        let ext = ExtractorConfig::default();
        if let Ok(mut bg_ci) = ContentIndex::open(&store_bg) {
            while !stop_bg_clone.load(Ordering::Relaxed) {
                if let Ok(g) = bg_ci.begin_scan() {
                    for chunk in sources_bg.chunks(64) {
                        if stop_bg_clone.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = bg_ci.update_batch(g, chunk, &ext, &|| {
                            stop_bg_clone.load(Ordering::Relaxed)
                        });
                    }
                    let _ = bg_ci.finish_scan(g);
                }
            }
        }
    });
    std::thread::sleep(Duration::from_millis(20));
    let (fg_bg_p50, fg_bg_p95) = bench_op(25, || {
        let _ = ci.search(
            &GuiSearchRequest {
                content_query: "UNIQUE_RARE_NEEDLE_ALPHA_999".into(),
                ..GuiSearchRequest::default()
            },
            false,
        );
    });
    stop_bg.store(true, Ordering::Relaxed);
    let _ = bg_handle.join();
    println!("CI_FG_UNDER_BG_US: p50={fg_bg_p50:.1} p95={fg_bg_p95:.1}");

    // ------------------------------------------------------------------
    // 2. V2 MetadataIndex (50,000 records)
    // ------------------------------------------------------------------
    let meta_records: Vec<MetadataRecord> = (0..50_000_u64)
        .map(|i| {
            let path = if i % 10 == 0 {
                format!("projects/dept_{}/設計書_{i:05}.md", i % 50)
            } else {
                format!("workspace/pkg_{}/src/file_{i:05}.rs", i % 100)
            };
            MetadataRecord::file(i + 1, path, 4096, i as u128)
        })
        .collect();
    let t0 = Instant::now();
    let meta = MetadataIndex::build(meta_records).unwrap();
    let meta_build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let meta_bytes = meta.persistent_bytes();
    let (m_sub_p50, _) = bench_op(40, || {
        let o = meta.search(MetadataSearchRequest::filename("file_1234"));
        assert!(!o.hits.is_empty());
    });
    let (m_jp_p50, _) = bench_op(40, || {
        let o = meta.search(MetadataSearchRequest::filename("設計書"));
        assert!(!o.hits.is_empty());
    });
    let (m_short_p50, _) = bench_op(20, || {
        let o = meta.search(MetadataSearchRequest::filename("zz"));
        assert!(o.hits.is_empty());
    });
    println!(
        "V2_META_50K: build_ms={meta_build_ms:.2} bytes={meta_bytes} sub_us={m_sub_p50:.1} jp_us={m_jp_p50:.1} short_zero_us={m_short_p50:.1}"
    );

    // ------------------------------------------------------------------
    // 3. V2 PersistentIndex
    // ------------------------------------------------------------------
    let t0 = Instant::now();
    let _ = publish_generation(&root, &store_v2, 1, 1).unwrap();
    let v2_build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let v2_disk_bytes = dir_size_bytes(&store_v2);
    let v2_idx = load_latest(&root, &store_v2).unwrap();
    let (v2_rare_p50, _) = bench_op(30, || {
        let o = v2_idx
            .search_first_batch("UNIQUE_RARE_NEEDLE_ALPHA_999", false)
            .unwrap();
        assert_eq!(o.hits.len(), 2);
    });
    let (v2_jp_p50, _) = bench_op(30, || {
        let o = v2_idx.search_first_batch("給与明細", false).unwrap();
        assert!(!o.hits.is_empty());
    });
    println!(
        "V2_PERSIST: build_ms={v2_build_ms:.2} disk_bytes={v2_disk_bytes} rare_us={v2_rare_p50:.1} jp_us={v2_jp_p50:.1}"
    );

    // ------------------------------------------------------------------
    // 4. V3.2 HyperIndex
    // ------------------------------------------------------------------
    let t0 = Instant::now();
    let (hyp_path, hyp_report) = build_and_publish_hyper(&root, &store_hyper).unwrap();
    let hyp_build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let hyp_bytes = hyp_report.total_index_bytes;
    let hyp_ratio = hyp_report.index_source_ratio() * 100.0;
    let hyp = HyperIndex::open(&root, &hyp_path).unwrap();
    let (h_rare_p50, _) = bench_op(30, || {
        let o = hyp
            .search_first_batch("UNIQUE_RARE_NEEDLE_ALPHA_999", false)
            .unwrap();
        assert_eq!(o.hits.len(), 2);
    });
    let (h_common_p50, _) = bench_op(30, || {
        let o = hyp
            .search_first_batch("process_pipeline_chunk", false)
            .unwrap();
        assert!(!o.hits.is_empty());
    });
    let (h_jp_p50, _) = bench_op(30, || {
        let o = hyp.search_first_batch("給与明細", false).unwrap();
        assert!(!o.hits.is_empty());
    });
    let mut sess = IncrementalSearchSession::new(&hyp, false, 100);
    let _ = sess.update_query("UNIQUE_RARE_").unwrap();
    let (h_inc_p50, _) = bench_op(30, || {
        let _ = sess.update_query("UNIQUE_RARE_NEEDLE").unwrap();
        let _ = sess.update_query("UNIQUE_RARE_NEEDLE_ALPHA_999").unwrap();
    });
    println!(
        "V3_HYPER: build_ms={hyp_build_ms:.2} bytes={hyp_bytes} ratio_pct={hyp_ratio:.4} rare_us={h_rare_p50:.1} common_us={h_common_p50:.1} jp_us={h_jp_p50:.1} inc_us={h_inc_p50:.1}"
    );

    // Large-corpus baseline (Step 0): 20k files, build / noop rescan /
    // 100-file modify / checkpoint publish / frequent-term & CJK search.
    // Enabled with PR_BENCH_LARGE=1 (off by default to keep CI fast).
    if std::env::var_os("PR_BENCH_LARGE").is_some() {
        let large_root = base.join("large_corpus");
        let large_store = base.join("store_large");
        fs::create_dir_all(&large_root).unwrap();
        let (mut large_sources, large_bytes) = generate_corpus(&large_root, 20_000);
        let t0 = Instant::now();
        let mut lci = ContentIndex::open(&large_store).unwrap();
        let generation = lci.begin_scan().unwrap();
        for chunk in large_sources.chunks(1024) {
            lci.update_batch(generation, chunk, &extractor, &|| false)
                .unwrap();
        }
        let large_docs = lci.finish_scan(generation).unwrap();
        let large_build_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t0 = Instant::now();
        let generation = lci.begin_scan().unwrap();
        for chunk in large_sources.chunks(1024) {
            lci.update_batch(generation, chunk, &extractor, &|| false)
                .unwrap();
        }
        lci.finish_scan(generation).unwrap();
        let large_noop_ms = t0.elapsed().as_secs_f64() * 1000.0;
        for src in large_sources.iter_mut().filter(|s| !s.directory).take(100) {
            let mut bytes = fs::read(&src.path).unwrap();
            bytes.extend_from_slice(b"\nLARGE_DELTA_MARKER_2026\n");
            fs::write(&src.path, &bytes).unwrap();
            src.size = bytes.len() as u64;
            src.modified_ns += 9999;
        }
        let t0 = Instant::now();
        let generation = lci.begin_scan().unwrap();
        for chunk in large_sources.chunks(1024) {
            lci.update_batch(generation, chunk, &extractor, &|| false)
                .unwrap();
        }
        // Checkpoint publish cost on a large index (mid-scan save).
        let t_cp = Instant::now();
        let published = lci.publish_checkpoint(generation).unwrap();
        let large_cp_ms = t_cp.elapsed().as_secs_f64() * 1000.0;
        lci.finish_scan(generation).unwrap();
        let large_mod100_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (lc_common_p50, _) = bench_op(20, || {
            let r = lci
                .search(
                    &GuiSearchRequest {
                        content_query: "process_pipeline_chunk".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(r.0.rows.len(), 100);
        });
        let (lc_jp_p50, _) = bench_op(20, || {
            let r = lci
                .search(
                    &GuiSearchRequest {
                        content_query: "給与".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(r.0.rows.len(), 100);
        });
        let (lc_name_p50, _) = bench_op(20, || {
            let r = lci
                .search_names(
                    &GuiSearchRequest {
                        file_query: "module_042".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                    false,
                )
                .unwrap();
            assert!(!r.0.rows.is_empty());
        });
        println!(
            "CI_LARGE: docs={large_docs} source_bytes={large_bytes} build_ms={large_build_ms:.2} noop_ms={large_noop_ms:.2} mod100_ms={large_mod100_ms:.2} checkpoint_ms={large_cp_ms:.2} published={published} common_us={lc_common_p50:.1} jp_us={lc_jp_p50:.1} name_us={lc_name_p50:.1}"
        );
    }

    println!("PEAK_RSS_KB: {}", read_vm_hwm_kb());
    let _ = fs::remove_dir_all(&base);
}
