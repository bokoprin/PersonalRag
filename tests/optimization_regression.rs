//! Comprehensive regression suite locking down exact search semantics, persistence,
//! incremental updates, compression, and SIMD parity before refactoring and optimization.

use personalrag_v2::content_index::{ContentIndex, ContentSource, compress};
use personalrag_v2::extraction::ExtractorConfig;
use personalrag_v2::gui::{GuiContentMode, GuiFileScope, GuiSearchRequest};
use personalrag_v2::hyper::{HyperIndex, IncrementalSearchSession, build_and_publish_hyper};
use personalrag_v2::{
    MetadataIndex, MetadataRecord, MetadataSearchRequest, load_latest, publish_generation, simd,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{nanos}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn opt_reg_compress_round_trip_edge_cases() {
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![0x41],
        b"short".to_vec(),
        b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
        (0..4096_usize)
            .map(|i| ((i * 73 + 19) & 0xFF) as u8)
            .collect(),
        b"The quick brown fox jumps over the lazy dog. ".repeat(300),
        "日本語テキストの圧縮テスト。高速検索エンジンと軽量インデックスの検証。\n"
            .as_bytes()
            .repeat(200),
        (0..10_000_usize)
            .map(|i| {
                if i % 17 == 0 {
                    b'\n'
                } else {
                    b'a' + (i % 26) as u8
                }
            })
            .collect(),
    ];
    let mut comp = Vec::new();
    let mut decomp = Vec::new();
    for (idx, input) in cases.iter().enumerate() {
        comp.clear();
        compress::compress_into(input, &mut comp);
        decomp.clear();
        compress::decompress_into(&comp, input.len(), &mut decomp)
            .unwrap_or_else(|e| panic!("case {idx} decompress failed: {e}"));
        assert_eq!(decomp, *input, "case {idx} round-trip mismatch");
    }
}

#[test]
fn opt_reg_simd_boundary_parity_all_lengths() {
    // Test lengths 0..=135 to exercise scalar, 16B, 32B (AVX2), and 64B (AVX-512) boundaries.
    for len in 0..=135 {
        let mut buf: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
        assert!(simd::is_all_ascii(&buf));
        assert_eq!(simd::find_non_ascii(&buf), None);

        // Put uppercase in the middle
        if len > 0 {
            let mid = len / 2;
            buf[mid] = b'Z';
            assert_eq!(simd::memchr(&buf, b'Z'), Some(mid));
            assert_eq!(simd::memrchr(&buf, b'Z'), Some(mid));
            assert_eq!(
                simd::memchr_ascii_ci(&buf, b'z'),
                buf.iter().position(|&b| b.eq_ignore_ascii_case(&b'z'))
            );
            assert_eq!(
                simd::count_byte(&buf, b'Z'),
                buf.iter().filter(|&&b| b == b'Z').count()
            );

            let mut folded = Vec::new();
            assert!(simd::fold_ascii_lower_if_ascii(&buf, &mut folded));
            let expected_folded: Vec<u8> = buf.iter().map(|b| b.to_ascii_lowercase()).collect();
            assert_eq!(folded, expected_folded);
        }

        // Non-ASCII injection at end
        if len > 0 {
            let mut non_ascii = buf.clone();
            non_ascii[len - 1] = 0xE3;
            assert!(!simd::is_all_ascii(&non_ascii));
            assert_eq!(simd::find_non_ascii(&non_ascii), Some(len - 1));
            let mut folded = Vec::new();
            assert!(!simd::fold_ascii_lower_if_ascii(&non_ascii, &mut folded));
        }
    }

    // Multi-line scan_matches_cs & scan_matches_ascii_ci & for_each_line parity
    let text = concat!(
        "Alpha beta Gamma\n",
        "alpha BETA gamma\r\n",
        "Line with no hit at all\n",
        "ALPHA_BETA_GAMMA_TAIL_0123456789_0123456789_0123456789_0123456789_Alpha"
    );
    let bytes = text.as_bytes();
    let mut cs_hits = Vec::new();
    simd::scan_matches_cs(bytes, b"Alpha", 1, |abs_pos, line, _col| {
        cs_hits.push((line, abs_pos));
        true
    });
    assert_eq!(cs_hits, vec![(1, 0), (4, bytes.len() - 5)]);

    let mut ci_hits = Vec::new();
    simd::scan_matches_ascii_ci(bytes, b"alpha", 1, |abs_pos, line, _col| {
        ci_hits.push((line, abs_pos));
        true
    });
    assert_eq!(ci_hits.len(), 4);
    assert_eq!(ci_hits[0].0, 1);
    assert_eq!(ci_hits[1].0, 2);
    assert_eq!(ci_hits[2].0, 4);
    assert_eq!(ci_hits[3].0, 4);

    let mut lines = Vec::new();
    let line_count = simd::for_each_line(bytes, |slice| {
        lines.push(slice.to_vec());
    });
    assert_eq!(line_count, 3); // returns newline count
    assert_eq!(lines.len(), 4);
}

#[test]
fn opt_reg_content_index_lifecycle_and_semantics() {
    let base = temp_dir("pr-opt-reg-ci");
    let root = base.join("root");
    let store = base.join("store");
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(&store).unwrap();

    let files = [
        (
            "src/alpha.rs",
            "fn compute_score() -> u32 { 42 }\n// UNIQUE_TOKEN_101\n",
        ),
        (
            "src/beta.rs",
            "fn compute_score() -> u32 { 99 }\n// Straße und Café\n",
        ),
        (
            "docs/設計書.md",
            "# 設計書\n今月の給与明細を確認してください。\n検索エンジンの高速化。\n",
        ),
        (
            "docs/notes.txt",
            "Plain ASCII notes\nNeedle_Mixed_Case_Here\n",
        ),
    ];

    let mut sources = Vec::new();
    for (i, (rel, body)) in files.iter().enumerate() {
        let p = root.join(rel);
        fs::write(&p, body.as_bytes()).unwrap();
        sources.push(ContentSource {
            path: p,
            size: body.len() as u64,
            modified_ns: 1000 + i as u128,
            directory: false,
        });
    }

    let extractor = ExtractorConfig::default();
    {
        let mut ci = ContentIndex::open(&store).unwrap();
        let gen1 = ci.begin_scan().unwrap();
        ci.update_batch(gen1, &sources, &extractor, &|| false)
            .unwrap();
        let docs = ci.finish_scan(gen1).unwrap();
        assert_eq!(docs, 4);
    }

    // Reopen from disk and verify exact search results
    let mut ci = ContentIndex::open(&store).unwrap();

    // 1. Rare literal CI
    let (res, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "unique_token_101".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res.rows.len(), 1);
    assert!(res.rows[0].name.ends_with("alpha.rs"));

    // 2. Case-sensitive vs case-insensitive
    let (res_cs_miss, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "needle_mixed_case_here".into(),
                case_sensitive: true,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_cs_miss.rows.len(), 0);

    let (res_cs_hit, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "Needle_Mixed_Case_Here".into(),
                case_sensitive: true,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_cs_hit.rows.len(), 1);

    // 3. Unicode full-fold (Straße == STRASSE)
    let (res_eszett, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "STRASSE".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_eszett.rows.len(), 1);
    assert!(res_eszett.rows[0].name.ends_with("beta.rs"));

    // 4. CJK 1-char & 2-char
    let (res_jp1, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "給".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_jp1.rows.len(), 1);

    let (res_jp2, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "給与明細".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_jp2.rows.len(), 1);

    // 5. Regex content search
    let (res_re, _) = ci
        .search(
            &GuiSearchRequest {
                content_query: "compute_[a-z]+\\(\\)".into(),
                content_mode: GuiContentMode::Regex,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_re.rows.len(), 2);

    // 6. Name search: ext filter, CJK, regex, zero-hit
    let (res_ext, _) = ci
        .search_names(
            &GuiSearchRequest {
                file_query: "ext:rs".into(),
                ..GuiSearchRequest::default()
            },
            false,
            false,
        )
        .unwrap();
    assert_eq!(res_ext.rows.len(), 2);

    let (res_njp, _) = ci
        .search_names(
            &GuiSearchRequest {
                file_query: "設計".into(),
                ..GuiSearchRequest::default()
            },
            false,
            false,
        )
        .unwrap();
    assert_eq!(res_njp.rows.len(), 1);

    let (res_nre, _) = ci
        .search_names(
            &GuiSearchRequest {
                file_query: "^alpha\\.rs$".into(),
                file_scope: GuiFileScope::Filename,
                ..GuiSearchRequest::default()
            },
            true,
            false,
        )
        .unwrap();
    assert_eq!(res_nre.rows.len(), 1);

    // 7. Incremental update: modify alpha.rs, delete notes.txt, add gamma.rs
    let new_alpha = "fn compute_score() -> u32 { 777 }\n// UPDATED_TOKEN_202\n";
    fs::write(&sources[0].path, new_alpha.as_bytes()).unwrap();
    sources[0].size = new_alpha.len() as u64;
    sources[0].modified_ns += 500;

    let gamma_path = root.join("src/gamma.rs");
    let gamma_body = "fn added_later() {}\n// GAMMA_NEW_TOKEN\n";
    fs::write(&gamma_path, gamma_body.as_bytes()).unwrap();
    sources.pop(); // remove notes.txt
    sources.push(ContentSource {
        path: gamma_path,
        size: gamma_body.len() as u64,
        modified_ns: 9999,
        directory: false,
    });

    let gen2 = ci.begin_scan().unwrap();
    ci.update_batch(gen2, &sources, &extractor, &|| false)
        .unwrap();
    let docs2 = ci.finish_scan(gen2).unwrap();
    assert_eq!(docs2, 4);

    // Old token must be gone, new token present, deleted file gone, added file present
    assert_eq!(
        ci.search(
            &GuiSearchRequest {
                content_query: "UNIQUE_TOKEN_101".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap()
        .0
        .rows
        .len(),
        0
    );
    assert_eq!(
        ci.search(
            &GuiSearchRequest {
                content_query: "UPDATED_TOKEN_202".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap()
        .0
        .rows
        .len(),
        1
    );
    assert_eq!(
        ci.search(
            &GuiSearchRequest {
                content_query: "Needle_Mixed_Case_Here".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap()
        .0
        .rows
        .len(),
        0
    );
    assert_eq!(
        ci.search(
            &GuiSearchRequest {
                content_query: "GAMMA_NEW_TOKEN".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap()
        .0
        .rows
        .len(),
        1
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn opt_reg_v2_metadata_persistent_and_v3_hyper_oracle_parity() {
    let base = temp_dir("pr-opt-reg-engines");
    let root = base.join("corpus");
    let store_v2 = base.join("store_v2");
    let store_hyp = base.join("store_hyp");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&store_v2).unwrap();
    fs::create_dir_all(&store_hyp).unwrap();

    // Build deterministic mini-corpus (60 files)
    let mut meta_records = Vec::new();
    let mut expected_rare = BTreeSet::new();
    let mut expected_jp = BTreeSet::new();

    for i in 0..60_usize {
        let rel = if i % 6 == 0 {
            format!("docs/設計書_{i:03}.md")
        } else {
            format!("src/mod_{i:03}.rs")
        };
        let p = root.join(&rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut body = format!("// file {i}\nfn common_fn_{i}() {{ let x = 1; }}\n");
        if i == 7 || i == 43 {
            body.push_str("EXACT_RARE_ORACLE_987\n");
            expected_rare.insert(rel.clone());
        }
        if i % 10 == 0 {
            body.push_str("今月の給与明細を確認してください。\n");
            expected_jp.insert(rel.clone());
        }
        fs::write(&p, body.as_bytes()).unwrap();
        meta_records.push(MetadataRecord::file(
            (i + 1) as u64,
            rel,
            body.len() as u64,
            100 + i as u128,
        ));
    }

    // 1. V2 MetadataIndex
    let meta = MetadataIndex::build(meta_records).unwrap();
    let m_jp = meta.search(MetadataSearchRequest::filename("設計書"));
    assert_eq!(m_jp.hits.len(), 10);
    let m_sub = meta.search(MetadataSearchRequest::filename("mod_01"));
    assert_eq!(m_sub.hits.len(), 8); // 010..019 excluding 012, 018 (divisible by 6)
    let m_zero = meta.search(MetadataSearchRequest::filename("zz"));
    assert!(m_zero.hits.is_empty());

    // 2. V2 PersistentIndex
    let _ = publish_generation(&root, &store_v2, 1, 1).unwrap();
    let v2 = load_latest(&root, &store_v2).unwrap();
    let v2_rare = v2
        .search_first_batch("EXACT_RARE_ORACLE_987", false)
        .unwrap();
    assert_eq!(v2_rare.hits.len(), expected_rare.len());
    let v2_jp = v2.search_first_batch("給与明細", false).unwrap();
    assert_eq!(v2_jp.hits.len(), expected_jp.len());
    let v2_zero = v2.search_first_batch("NO_SUCH_TOKEN_XYZ", false).unwrap();
    assert!(v2_zero.hits.is_empty());

    // 3. V3.2 HyperIndex + IncrementalSearchSession
    let (hyp_path, hyp_rep) = build_and_publish_hyper(&root, &store_hyp).unwrap();
    assert!(hyp_rep.total_index_bytes > 0);
    let hyp = HyperIndex::open(&root, &hyp_path).unwrap();

    let h_rare = hyp
        .search_first_batch("EXACT_RARE_ORACLE_987", false)
        .unwrap();
    assert_eq!(h_rare.hits.len(), expected_rare.len());
    let h_rare_ci = hyp
        .search_first_batch("exact_rare_oracle_987", false)
        .unwrap();
    assert_eq!(h_rare_ci.hits.len(), expected_rare.len());
    let h_rare_cs_miss = hyp
        .search_first_batch("exact_rare_oracle_987", true)
        .unwrap();
    assert_eq!(h_rare_cs_miss.hits.len(), 0);
    let h_jp = hyp.search_first_batch("給与明細", false).unwrap();
    assert_eq!(h_jp.hits.len(), expected_jp.len());
    let h_zero = hyp.search_first_batch("NO_SUCH_TOKEN_XYZ", false).unwrap();
    assert!(h_zero.hits.is_empty());

    // Incremental session refine -> backtrack -> reset
    let mut sess = IncrementalSearchSession::new(&hyp, false, 100);
    let u1 = sess.update_query("EXACT_RARE").unwrap();
    assert_eq!(u1.hits.len(), expected_rare.len());
    let u2 = sess.update_query("EXACT_RARE_ORACLE_987").unwrap();
    assert_eq!(u2.hits.len(), expected_rare.len());
    let u3 = sess.update_query("EXACT_RARE_ORACLE_987_NOPE").unwrap();
    assert_eq!(u3.hits.len(), 0);
    let u4 = sess.update_query("EXACT_RARE").unwrap();
    assert_eq!(u4.hits.len(), expected_rare.len());

    let _ = fs::remove_dir_all(&base);
}
