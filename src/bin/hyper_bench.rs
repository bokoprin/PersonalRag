use personalrag_v2::hyper::{HyperIndex, build_and_publish_hyper};
use personalrag_v2::simd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn percentile(values: &mut [Duration], p: usize) -> Duration {
    values.sort_unstable();
    let idx = ((values.len() - 1) * p).div_ceil(100);
    values[idx.min(values.len() - 1)]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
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

    println!("Active SIMD ISA: {}", simd::active_isa());

    if store_v3.exists() {
        std::fs::remove_dir_all(&store_v3)?;
    }
    let build_start = Instant::now();
    let (index_path, cap) = build_and_publish_hyper(&root, &store_v3)?;
    let build_time = build_start.elapsed();

    let load_start = Instant::now();
    let v3 = HyperIndex::open(&root, &index_path)?;
    let load_time = load_start.elapsed();

    println!(
        "V3 source_bytes={} index_bytes={} ratio={:.6}% files={} blocks={} observed_bigrams={} bloom_bytes={} anchors={} build_ms={:.3} load_ms={:.3}",
        cap.selected_source_bytes,
        cap.total_index_bytes,
        cap.index_source_ratio() * 100.0,
        cap.file_count,
        cap.block_count,
        cap.observed_bigrams,
        cap.bloom_bytes,
        cap.anchor_count,
        ms(build_time),
        ms(load_time),
    );

    assert!(
        cap.index_source_ratio() <= 0.003,
        "V3 index ratio {:.6}% exceeded 0.30% hard limit!",
        cap.index_source_ratio() * 100.0
    );

    println!("\n--- Plain Text & Unicode Queries ---");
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
        let max = *samples.iter().max().unwrap();
        let p50 = percentile(&mut samples, 50);
        println!(
            "query={query:?} hits={} p50_ms={:.4} max_ms={:.4} cand_blocks={}",
            warm.hits.len(),
            ms(p50),
            ms(max),
            warm.metrics.candidate_blocks,
        );
    }

    println!("\n--- Office (Word/Excel/PowerPoint) & PDF Queries (Cold vs Warm) ---");
    for (label, query) in [
        ("Word(.docx) ASCII", "DOCX_UNIQUE_NEEDLE_7711"),
        ("Word(.docx) JP+XML", "Word日本語テスト & 検証"),
        ("Excel(.xlsx) SharedStr", "XLSX_UNIQUE_NEEDLE_8822"),
        ("Excel(.xlsx) Formula", "SUM(B1:B500)"),
        ("Excel(.xlsx) JP", "売上集計シート"),
        ("PowerPoint(.pptx) Notes", "PPTX_UNIQUE_NEEDLE_9933"),
        ("PowerPoint(.pptx) JP", "発表者ノート日本語"),
        ("PDF(.pdf) FlateDecode", "PDF_UNIQUE_NEEDLE_6644"),
    ] {
        let cold_t0 = Instant::now();
        let cold = v3.search_first_batch(query, false)?;
        let cold_time = cold_t0.elapsed();
        assert!(
            !cold.hits.is_empty(),
            "Document query failed to match for {label} ({query:?})"
        );
        let mut samples = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let t0 = Instant::now();
            let _ = v3.search_first_batch(query, false)?;
            samples.push(t0.elapsed());
        }
        let p50 = percentile(&mut samples, 50);
        println!(
            "[{label}] query={query:?} hits={} cold_ms={:.4} warm_p50_ms={:.4} cand_blocks={}",
            cold.hits.len(),
            ms(cold_time),
            ms(p50),
            cold.metrics.candidate_blocks,
        );
    }

    println!("\n--- Regex & Wildcard (Plain Text + Office/PDF) ---");
    for (kind, pattern) in [
        ("regex", r"UNIQUE_V2_SENTINEL_[0-9A-F]{4}"),
        ("wildcard", "UNIQUE_V2_SENTINEL_*"),
        ("regex", r"DOCX_UNIQUE_NEEDLE_[0-9]{4}"),
        ("regex", r"PDF_UNIQUE_NEEDLE_[0-9]{4}"),
    ] {
        let warm = if kind == "regex" {
            v3.search_regex_first_batch(pattern, false)?
        } else {
            v3.search_wildcard_first_batch(pattern, false)?
        };
        assert!(!warm.hits.is_empty(), "Pattern {pattern:?} returned 0 hits");
        let mut samples = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let t0 = Instant::now();
            let _ = if kind == "regex" {
                v3.search_regex_first_batch(pattern, false)?
            } else {
                v3.search_wildcard_first_batch(pattern, false)?
            };
            samples.push(t0.elapsed());
        }
        let p50 = percentile(&mut samples, 50);
        println!(
            "kind={kind} pattern={pattern:?} hits={} p50_ms={:.4} cand_blocks={}",
            warm.hits.len(),
            ms(p50),
            warm.metrics.candidate_blocks,
        );
    }

    println!("\nALL DOCX / XLSX / PPTX / PDF / PLAIN-TEXT / <=0.30% CHECKS PASSED!");
    Ok(())
}
