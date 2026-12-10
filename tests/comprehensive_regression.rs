//! Comprehensive regression test suite locking down behavior across:
//! 1. `ContentIndex` (GUI persistent index: scan, update, persistence, search, search_names,
//!    Unicode/Japanese 1-2 char queries, encodings, Office docs, unreadable-folder preservation)
//! 2. V2 frozen engines (`persistent`, `metadata`, `incremental`, `extraction`, `product`)
//! 3. V3.2 `HyperEngine` (`hyper`, `hyper_doc`, `simd`, live delta, `IncrementalSearchSession`)

use personalrag_v2::content_index::{ContentIndex, ContentSource, supports_content};
use personalrag_v2::extraction::{
    EXTRACTION_FORMAT_REVISION, ExtractorConfig, VERIFICATION_FORMAT_VERSION, VERIFICATION_MAGIC,
    VERIFICATION_SEMANTIC_ID,
};
use personalrag_v2::gui::{GuiContentMode, GuiFileScope, GuiSearchRequest};
use personalrag_v2::hyper::{
    HYPER_DELTA_MAGIC, HYPER_INDEX_MAGIC, HYPER_INDEX_VERSION, HyperIndex,
    IncrementalSearchSession, build_and_publish_hyper,
};
use personalrag_v2::hyper_doc::{DocKind, extract_logical_units_bytes};
use personalrag_v2::incremental::{
    BUNDLE_FORMAT_VERSION, BUNDLE_MAGIC, DELTA_FORMAT_VERSION, DELTA_MAGIC,
    INCREMENTAL_STATE_FORMAT_VERSION, INCREMENTAL_STATE_MAGIC,
};
use personalrag_v2::{
    Corpus, METADATA_INDEX_FORMAT_VERSION, METADATA_INDEX_MAGIC, MetadataIndex, MetadataRecord,
    MetadataSearchRequest, PRODUCTION_INDEX_FORMAT_VERSION, PRODUCTION_INDEX_MAGIC,
    PRODUCTION_SEARCH_SEMANTIC_ID, PrototypeVariant, load_latest, naive_search, publish_generation,
    simd,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(prefix: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "personalrag-reg-{prefix}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_source(path: &Path, modified_ns: u128, directory: bool) -> ContentSource {
    let size = if directory {
        0
    } else {
        fs::metadata(path).map_or(0, |m| m.len())
    };
    ContentSource {
        path: path.to_path_buf(),
        size,
        modified_ns,
        directory,
    }
}

#[test]
fn open_readers_see_partial_and_final_snapshots_and_invalid_snapshots_rebuild() {
    let base = TempGuard(temp_dir("checkpoint"));
    let store = base.0.join("index");
    let file = base.0.join("pay.txt");
    fs::write(&file, "12月の給与").unwrap();
    let mut reader = ContentIndex::open(&store).unwrap();
    let mut writer = ContentIndex::open_for_scan(&store).unwrap();
    let generation = writer.begin_scan().unwrap();
    let extractor = ExtractorConfig::default();
    let request = GuiSearchRequest {
        content_query: "給与".into(),
        ..GuiSearchRequest::default()
    };
    writer
        .update_batch(
            generation,
            &[make_source(&file, 1, false)],
            &extractor,
            &|| false,
        )
        .unwrap();
    assert!(writer.publish_checkpoint(generation).unwrap());
    reader.refresh().unwrap();
    assert_eq!(
        reader.search(&request, false).unwrap().0.rows[0].absolute_path,
        file
    );
    let generation = writer.begin_scan().unwrap();
    assert_eq!(writer.finish_scan(generation).unwrap(), 0);
    reader.refresh().unwrap();
    assert!(reader.search(&request, false).unwrap().0.rows.is_empty());

    fs::write(store.join("content-index-v4.prv4cnt1"), b"broken snapshot").unwrap();
    assert!(ContentIndex::open(&store).is_err());
    let mut rebuild = ContentIndex::open_for_scan(&store).unwrap();
    let generation = rebuild.begin_scan().unwrap();
    rebuild
        .update_batch(
            generation,
            &[make_source(&file, 1, false)],
            &extractor,
            &|| false,
        )
        .unwrap();
    assert_eq!(rebuild.finish_scan(generation).unwrap(), 1);
    assert_eq!(
        ContentIndex::open(&store)
            .unwrap()
            .search(&request, false)
            .unwrap()
            .0
            .rows
            .len(),
        1
    );
}

#[test]
fn bytewise_fast_paths_preserve_canonical_japanese_and_ascii_equivalence() {
    let base = TempGuard(temp_dir("canonical-utf8"));
    let root = base.0.join("root");
    fs::create_dir(&root).unwrap();
    let source = root.join("カ\u{3099}.txt");
    fs::write(&source, "カ\u{3099}\n\u{212a}\n").unwrap();
    let desktop = base.0.join("desktop");
    let mut index = ContentIndex::open_for_scan(&desktop).unwrap();
    let generation = index.begin_scan().unwrap();
    index
        .update_batch(
            generation,
            &[make_source(&source, 1, false)],
            &ExtractorConfig::default(),
            &|| false,
        )
        .unwrap();
    index.finish_scan(generation).unwrap();
    let reader = ContentIndex::open(&desktop).unwrap();
    let names = GuiSearchRequest {
        file_query: "ガ".into(),
        ..GuiSearchRequest::default()
    };
    assert_eq!(
        reader
            .search_names(&names, false, false)
            .unwrap()
            .0
            .rows
            .len(),
        1
    );

    let store = base.0.join("v2");
    publish_generation(&root, &store, 1, 0).unwrap();
    let persistent = load_latest(&root, &store).unwrap();
    for query in ["ガ", "K"] {
        assert_eq!(
            persistent.search_all(query, true).unwrap().hits.len(),
            1,
            "{query}"
        );
        for mode in [
            GuiContentMode::Literal,
            GuiContentMode::Regex,
            GuiContentMode::Wildcard,
        ] {
            let request = GuiSearchRequest {
                content_query: query.into(),
                content_mode: mode,
                case_sensitive: true,
                ..GuiSearchRequest::default()
            };
            assert_eq!(
                reader.search(&request, false).unwrap().0.rows.len(),
                1,
                "{mode:?}: {query}"
            );
        }
    }
}

/// Builds a minimal valid Stored-mode (method=0) ZIP archive in pure Rust so tests
/// never depend on external `zip` binaries.
fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        // Local file header
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // stored
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    // EOCD
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

// ============================================================================
// 1. ContentIndex Regression Tests
// ============================================================================

#[test]
fn reg_content_index_supports_content_extensions_and_filenames() {
    assert!(supports_content(Path::new("foo.rs")));
    assert!(supports_content(Path::new("DOC.PDF")));
    assert!(supports_content(Path::new("report.xlsx")));
    assert!(supports_content(Path::new("slides.pptx")));
    assert!(supports_content(Path::new("README")));
    assert!(supports_content(Path::new("Makefile")));
    assert!(supports_content(Path::new("Dockerfile")));
    assert!(!supports_content(Path::new("image.png")));
    assert!(!supports_content(Path::new("archive.zip")));
    assert!(!supports_content(Path::new("program.exe")));
}

#[test]
fn reg_content_index_full_search_semantics_and_encodings() {
    let dir = TempGuard(temp_dir("content-sem"));
    let root = dir.0.join("root");
    let store = dir.0.join("store");
    let sub = root.join("sub dir");
    fs::create_dir_all(&sub).unwrap();

    let f_utf8 = root.join("alpha_report.txt");
    let f_jp = sub.join("給与明細_2026.md");
    let f_sjis = root.join("legacy_sjis.txt");
    let f_bom = root.join("utf16_note.txt");
    let f_bin = root.join("fake_binary.txt");
    let f_code = root.join("engine.rs");

    fs::write(
        &f_utf8,
        "First line AlphaBeta\nSecond line Cafe\u{0301} Straße\nThird AlphaBeta again\nFourth AlphaBeta\nFifth AlphaBeta\n",
    )
    .unwrap();
    fs::write(&f_jp, "タイトル\n今月の給与は確定です\n賞与予定\n").unwrap();

    // Shift_JIS encoded Japanese text
    let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode("日本語シフトジス検索テスト\n行2");
    fs::write(&f_sjis, sjis_bytes.as_ref()).unwrap();

    // UTF-16LE with BOM
    let mut utf16_bytes = vec![0xFF_u8, 0xFE];
    for u in "UTF16BOM_Needle_東京\n".encode_utf16() {
        utf16_bytes.extend_from_slice(&u.to_le_bytes());
    }
    fs::write(&f_bom, &utf16_bytes).unwrap();

    // Binary file with NUL bytes disguised as .txt
    fs::write(&f_bin, b"hello\0world\0binary").unwrap();

    fs::write(&f_code, "fn compute_fast() -> usize { 42 }\n// AlphaBeta\n").unwrap();

    let sources = vec![
        make_source(&sub, 10, true),
        make_source(&f_utf8, 10, false),
        make_source(&f_jp, 10, false),
        make_source(&f_sjis, 10, false),
        make_source(&f_bom, 10, false),
        make_source(&f_bin, 10, false),
        make_source(&f_code, 10, false),
    ];

    let extractor = ExtractorConfig::default();
    let mut idx = ContentIndex::open(&store).unwrap();
    let scan = idx.begin_scan().unwrap();
    let prog = idx
        .update_batch(scan, &sources, &extractor, &|| false)
        .unwrap();
    assert_eq!(prog.visited, sources.len());
    assert_eq!(prog.skipped, 1, "binary .txt must be skipped");
    let with_body = idx.finish_scan(scan).unwrap();
    assert_eq!(with_body, 5, "5 valid text files must have bodies");

    // 1) Unicode NFC & full case fold
    let (res, more) = idx
        .search(
            &GuiSearchRequest {
                content_query: "café strasse".into(),
                content_mode: GuiContentMode::Literal,
                case_sensitive: false,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert!(!more);
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0].absolute_path, f_utf8);
    assert_eq!(res.rows[0].matches[0].line_number, 2);

    // 2) Case-sensitive vs case-insensitive
    let (res_cs, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "alphabeta".into(),
                content_mode: GuiContentMode::Literal,
                case_sensitive: true,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert!(res_cs.rows.is_empty());

    let (res_ci, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "alphabeta".into(),
                content_mode: GuiContentMode::Literal,
                case_sensitive: false,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_ci.rows.len(), 2);
    // Max 3 matches per file
    let alpha_row = res_ci
        .rows
        .iter()
        .find(|r| r.absolute_path == f_utf8)
        .unwrap();
    assert_eq!(alpha_row.matches.len(), 3);
    assert_eq!(alpha_row.matches[0].line_number, 1);
    assert_eq!(alpha_row.matches[1].line_number, 3);
    assert_eq!(alpha_row.matches[2].line_number, 4);

    // 3) Japanese 1-char, 2-char, Shift_JIS, UTF-16 BOM
    for (q, expected_path) in [
        ("給", &f_jp),
        ("給与", &f_jp),
        ("シフトジス", &f_sjis),
        ("UTF16BOM_Needle_東京", &f_bom),
    ] {
        let (r, _) = idx
            .search(
                &GuiSearchRequest {
                    content_query: q.into(),
                    content_mode: GuiContentMode::Literal,
                    ..GuiSearchRequest::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(r.rows.len(), 1, "query={q}");
        assert_eq!(r.rows[0].absolute_path, *expected_path, "query={q}");
    }

    // 4) Regex and Wildcard content search
    let (r_re, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "compute_[a-z]+\\(\\)".into(),
                content_mode: GuiContentMode::Regex,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(r_re.rows.len(), 1);
    assert_eq!(r_re.rows[0].absolute_path, f_code);

    let (r_wc, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "今月の*確定*".into(),
                content_mode: GuiContentMode::Wildcard,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(r_wc.rows.len(), 1);
    assert_eq!(r_wc.rows[0].absolute_path, f_jp);

    // 5) Combined content + file_query filter (ext: and regex)
    let (r_comb, _) = idx
        .search(
            &GuiSearchRequest {
                file_query: "ext:rs".into(),
                content_query: "AlphaBeta".into(),
                content_mode: GuiContentMode::Literal,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(r_comb.rows.len(), 1);
    assert_eq!(r_comb.rows[0].absolute_path, f_code);

    let (r_comb_re, _) = idx
        .search(
            &GuiSearchRequest {
                file_query: "^alpha_.*\\.txt$".into(),
                content_query: "AlphaBeta".into(),
                content_mode: GuiContentMode::Literal,
                ..GuiSearchRequest::default()
            },
            true,
        )
        .unwrap();
    assert_eq!(r_comb_re.rows.len(), 1);
    assert_eq!(r_comb_re.rows[0].absolute_path, f_utf8);

    // 6) Pagination (`max_files` + `more`)
    let (r_page, more) = idx
        .search(
            &GuiSearchRequest {
                content_query: "AlphaBeta".into(),
                content_mode: GuiContentMode::Literal,
                max_files: 1,
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(r_page.rows.len(), 1);
    assert!(more);
}

#[test]
fn reg_content_index_filename_search_operators() {
    let dir = TempGuard(temp_dir("name-ops"));
    let root = dir.0.join("root");
    let store = dir.0.join("store");
    let sub = root.join("my folder");
    fs::create_dir_all(&sub).unwrap();

    let f1 = root.join("alpha_one.rs");
    let f2 = root.join("beta_two.toml");
    let f3 = sub.join("report 2026.md");
    let f4 = sub.join("alpha.txt");
    for f in [&f1, &f2, &f3, &f4] {
        fs::write(f, "x").unwrap();
    }

    let sources = vec![
        make_source(&sub, 1, true),
        make_source(&f1, 1, false),
        make_source(&f2, 1, false),
        make_source(&f3, 1, false),
        make_source(&f4, 1, false),
    ];
    let mut idx = ContentIndex::open(&store).unwrap();
    let scan = idx.begin_scan().unwrap();
    idx.update_batch(scan, &sources, &ExtractorConfig::default(), &|| false)
        .unwrap();
    idx.finish_scan(scan).unwrap();

    let run = |q: &str, scope: GuiFileScope, regex: bool, whole_word: bool| -> Vec<PathBuf> {
        let (res, _) = idx
            .search_names(
                &GuiSearchRequest {
                    file_query: q.into(),
                    file_scope: scope,
                    ..GuiSearchRequest::default()
                },
                regex,
                whole_word,
            )
            .unwrap();
        let mut paths: Vec<PathBuf> = res.rows.into_iter().map(|r| r.absolute_path).collect();
        paths.sort();
        paths
    };

    assert_eq!(
        run("ext:rs;toml", GuiFileScope::Filename, false, false),
        vec![f1.clone(), f2.clone()]
    );
    assert_eq!(
        run("folder:", GuiFileScope::Filename, false, false),
        vec![sub.clone()]
    );
    assert_eq!(
        run("file: ext:md", GuiFileScope::Filename, false, false),
        vec![f3.clone()]
    );
    assert_eq!(
        run("alpha !ext:txt", GuiFileScope::Filename, false, false),
        vec![f1.clone()]
    );
    assert_eq!(
        run(
            "exact:alpha.txt | ext:toml",
            GuiFileScope::Filename,
            false,
            false
        ),
        vec![f2.clone(), f4.clone()]
    );
    assert_eq!(
        run("\"report 2026\"", GuiFileScope::Filename, false, false),
        vec![f3.clone()]
    );
    assert_eq!(
        run("alpha_*.rs", GuiFileScope::Filename, false, false),
        vec![f1.clone()]
    );
    assert_eq!(
        run("alpha", GuiFileScope::Filename, false, true),
        vec![f4.clone()]
    );
    assert_eq!(
        run("my folder", GuiFileScope::FullPath, false, false),
        vec![sub.clone(), f4.clone(), f3.clone()]
    );
    assert_eq!(
        run("^beta_.*\\.toml$", GuiFileScope::Filename, true, false),
        vec![f2.clone()]
    );
}

#[test]
fn reg_content_index_office_docs_and_generation_lifecycle() {
    let dir = TempGuard(temp_dir("office-life"));
    let root = dir.0.join("root");
    let store = dir.0.join("store");
    let locked_dir = root.join("unreadable");
    fs::create_dir_all(&locked_dir).unwrap();

    // Minimal valid DOCX
    let docx_path = root.join("memo.docx");
    let docx_xml = r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>DocxUniquePhrase_議事録</w:t></w:r></w:p></w:body></w:document>"#;
    let docx_bytes = build_stored_zip(&[("word/document.xml", docx_xml.as_bytes())]);
    fs::write(&docx_path, &docx_bytes).unwrap();

    let kept_file = locked_dir.join("kept.txt");
    fs::write(&kept_file, "PreservedSecretToken").unwrap();

    let mut idx = ContentIndex::open(&store).unwrap();
    let gen1 = idx.begin_scan().unwrap();
    idx.update_batch(
        gen1,
        &[
            make_source(&docx_path, 100, false),
            make_source(&kept_file, 100, false),
        ],
        &ExtractorConfig::default(),
        &|| false,
    )
    .unwrap();
    assert_eq!(idx.finish_scan(gen1).unwrap(), 2);

    // Search DOCX content
    let (res, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "DocxUniquePhrase_議事録".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0].absolute_path, docx_path);

    // Next scan: preserve_unreadable_folder keeps kept_file while docx_path is absent -> removed
    let gen2 = idx.begin_scan().unwrap();
    idx.preserve_unreadable_folder(gen2, &locked_dir).unwrap();
    assert_eq!(idx.finish_scan(gen2).unwrap(), 1);

    let (res_kept, _) = idx
        .search(
            &GuiSearchRequest {
                content_query: "PreservedSecretToken".into(),
                ..GuiSearchRequest::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(res_kept.rows.len(), 1);
    assert_eq!(res_kept.rows[0].absolute_path, kept_file);

    // Stale generation must be rejected
    let gen3 = idx.begin_scan().unwrap();
    let _gen4 = idx.begin_scan().unwrap();
    let err = idx.update_batch(
        gen3,
        &[make_source(&kept_file, 100, false)],
        &ExtractorConfig::default(),
        &|| false,
    );
    assert!(err.is_err(), "stale generation batch must fail");
}

// ============================================================================
// 2. V2 Frozen Identities & Oracle Parity Tests
// ============================================================================

#[test]
fn reg_v2_frozen_format_identities_unchanged() {
    assert_eq!(PRODUCTION_INDEX_MAGIC, b"PRV2IDX1");
    assert_eq!(PRODUCTION_INDEX_FORMAT_VERSION, 2);
    assert_eq!(PRODUCTION_SEARCH_SEMANTIC_ID, 0x0003_0001);

    assert_eq!(METADATA_INDEX_MAGIC, b"PRV2MET1");
    assert_eq!(METADATA_INDEX_FORMAT_VERSION, 1);

    assert_eq!(DELTA_MAGIC, b"PRV2DEL1");
    assert_eq!(DELTA_FORMAT_VERSION, 1);
    assert_eq!(INCREMENTAL_STATE_MAGIC, b"PRV2INC1");
    assert_eq!(INCREMENTAL_STATE_FORMAT_VERSION, 1);
    assert_eq!(BUNDLE_MAGIC, b"PRV2BND1");
    assert_eq!(BUNDLE_FORMAT_VERSION, 1);

    assert_eq!(VERIFICATION_MAGIC, b"PRV2VER1");
    assert_eq!(VERIFICATION_FORMAT_VERSION, 1);
    assert_eq!(VERIFICATION_SEMANTIC_ID, 0x0003_0001);
    assert_eq!(EXTRACTION_FORMAT_REVISION, 1);
}

#[test]
fn reg_v2_persistent_and_metadata_oracle_parity() {
    let dir = TempGuard(temp_dir("v2-parity"));
    let root = dir.0.join("corpus");
    let store = dir.0.join("store");
    fs::create_dir_all(&root).unwrap();

    fs::write(root.join("a.rs"), "fn alpha() { println!(\"東京\"); }\n").unwrap();
    fs::write(root.join("b.txt"), "Straße cafe\u{0301} alpha beta\n").unwrap();
    fs::write(root.join("c.md"), "gamma delta epsilon\n").unwrap();

    let published = publish_generation(&root, &store, 1, 1).unwrap();
    assert_eq!(published.generation, 1);
    let loaded = load_latest(&root, &store).unwrap();

    let corpus = Corpus::from_directory(&root).unwrap();
    for query in ["alpha", "東京", "STRASSE", "café", "nonexistent_xyz"] {
        let expected = naive_search(&corpus, query, false);
        let actual = loaded.search_all(query, false).unwrap().hits;
        assert_eq!(actual, expected, "persistent mismatch for {query}");
    }

    // Metadata index parity
    let records = vec![
        MetadataRecord::file(1, "src/a.rs", 100, 1),
        MetadataRecord::file(2, "docs/計画書.md", 200, 2),
    ];
    let meta = MetadataIndex::build(records).unwrap();
    let meta_path = store.join("meta.prv2met1");
    meta.write_snapshot(&meta_path).unwrap();
    let reloaded = MetadataIndex::load_snapshot(&meta_path).unwrap();
    let out = reloaded.search(MetadataSearchRequest::filename("計画"));
    assert_eq!(out.hits.len(), 1);
    assert_eq!(out.hits[0].file_id, 2);
}

// ============================================================================
// 3. V3.2 HyperEngine, hyper_doc & SIMD Parity Tests
// ============================================================================

#[test]
fn reg_simd_exact_parity_with_scalar_oracle() {
    let mut buf = Vec::with_capacity(512);
    for i in 0..300_usize {
        buf.push(b'a' + (i % 26) as u8);
    }
    buf[137] = b'Z';
    buf[138] = b'Q';
    buf[139] = b'X';
    buf[250] = b'\n';

    assert!(simd::is_all_ascii(&buf));
    assert_eq!(simd::memchr(&buf, b'\n'), Some(250));
    assert_eq!(simd::memrchr(&buf, b'\n'), Some(250));
    assert_eq!(simd::count_byte(&buf, b'\n'), 1);
    assert_eq!(simd::memmem_cs(&buf, b"ZQX"), Some(137));
    assert_eq!(simd::memmem_ascii_ci(&buf, b"zqx"), Some(137));

    for start in 0..17 {
        let slice = &buf[start..];
        let expected_ci = slice
            .windows(3)
            .position(|w| w.eq_ignore_ascii_case(b"zqx"));
        assert_eq!(simd::memmem_ascii_ci(slice, b"zqx"), expected_ci);
    }

    let mut utf8 = buf.clone();
    utf8.extend_from_slice("日本語テスト".as_bytes());
    assert!(!simd::is_all_ascii(&utf8));
    assert_eq!(simd::find_non_ascii(&utf8), Some(300));
}

#[test]
fn reg_hyper_engine_and_hyper_doc_lifecycle() {
    assert_eq!(HYPER_INDEX_MAGIC, b"PRV3HYP1");
    assert_eq!(HYPER_DELTA_MAGIC, b"PRV3DEL1");
    assert_eq!(HYPER_INDEX_VERSION, 4);

    let dir = TempGuard(temp_dir("hyper"));
    let root = dir.0.join("root");
    let store = dir.0.join("store");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&store).unwrap();

    let mut filler = String::new();
    for i in 0..2000 {
        filler.push_str(&format!(
            "line_{i:04} common_payload_data_for_index_budget\n"
        ));
    }
    fs::write(root.join("big.txt"), &filler).unwrap();
    fs::write(
        root.join("special.rs"),
        "fn hyper_target_fn() {}\n// 日本語ハイパー検索\n",
    )
    .unwrap();

    let docx_path = root.join("brief.docx");
    let docx_bytes = build_stored_zip(&[(
        "word/document.xml",
        br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>HyperDocxToken_99</w:t></w:r></w:p></w:body></w:document>"#,
    )]);
    fs::write(&docx_path, &docx_bytes).unwrap();
    let extracted = extract_logical_units_bytes(&docx_path, DocKind::Docx).unwrap();
    assert!(
        std::str::from_utf8(&extracted)
            .unwrap()
            .contains("HyperDocxToken_99")
    );

    let (idx_path, report) = build_and_publish_hyper(&root, &store).unwrap();
    assert!(report.file_count >= 2);
    let idx = HyperIndex::open(&root, &idx_path).unwrap();

    let res = idx.search_first_batch("hyper_target_fn", false).unwrap();
    assert_eq!(res.hits.len(), 1);

    let res_jp = idx.search_first_batch("日本語ハイパー", false).unwrap();
    assert_eq!(res_jp.hits.len(), 1);

    // IncrementalSearchSession keystroke narrowing
    let mut session = IncrementalSearchSession::new(&idx, false, 100);
    let u1 = session.update_query("hyper_").unwrap();
    assert_eq!(u1.hits.len(), 1);
    let u2 = session.update_query("hyper_target_fn").unwrap();
    assert_eq!(u2.hits.len(), 1);
    let u3 = session.update_query("hyper_target_fn_nope").unwrap();
    assert!(u3.hits.is_empty());

    // Live delta overlay: create + delete without base rebuild
    let new_file = root.join("live_added.txt");
    fs::write(&new_file, "BrandNewDeltaNeedle\n").unwrap();
    idx.apply_create(Path::new("live_added.txt")).unwrap();
    assert_eq!(
        idx.search_first_batch("BrandNewDeltaNeedle", false)
            .unwrap()
            .hits
            .len(),
        1
    );
    idx.apply_delete(Path::new("live_added.txt"));
    assert!(
        idx.search_first_batch("BrandNewDeltaNeedle", false)
            .unwrap()
            .hits
            .is_empty()
    );

    assert_eq!(PrototypeVariant::D.as_str(), "D");
}
