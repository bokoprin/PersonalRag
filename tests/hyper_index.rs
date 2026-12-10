use personalrag_v2::hyper::{HyperIndex, build_and_publish_hyper};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_workspace() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("personalrag-hyper-{}-{stamp}", std::process::id()))
}

#[test]
fn builds_reopens_and_searches_hyper_index() {
    let workspace = temp_workspace();
    let source = workspace.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("sample.txt"),
        "marker_42\nStra\u{00df}e\nleft\nright\n",
    )
    .unwrap();

    let (index_path, capacity) = build_and_publish_hyper(&source, workspace.join("store")).unwrap();
    assert_eq!(capacity.file_count, 1);

    {
        let index = HyperIndex::open(&source, &index_path).unwrap();
        assert_eq!(
            index
                .search_first_batch("MARKER_42", false)
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            index
                .search_first_batch("STRASSE", false)
                .unwrap()
                .hits
                .len(),
            1
        );
        assert!(
            index
                .search_first_batch("STRASSE", true)
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(
            index
                .search_first_batch("absent", false)
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            index
                .search_regex_first_batch("marker_[0-9]{2}", true)
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            index
                .search_wildcard_first_batch("marker_*", true)
                .unwrap()
                .hits
                .len(),
            1
        );
    }

    fs::remove_file(index_path).unwrap();
    fs::remove_file(source.join("sample.txt")).unwrap();
    fs::remove_dir(workspace.join("store")).unwrap();
    fs::remove_dir(&source).unwrap();
    fs::remove_dir(workspace).unwrap();
}

#[test]
fn dense_bigrams_can_exceed_the_capacity_target_and_remain_searchable() {
    let workspace = temp_workspace();
    let source = workspace.join("source");
    fs::create_dir_all(&source).unwrap();

    let alphabet: Vec<u8> = (b'!'..=b'~').filter(|b| !b.is_ascii_uppercase()).collect();
    let mut pairs = b"capacity_marker\n".to_vec();
    for &first in &alphabet {
        for &second in &alphabet {
            pairs.extend_from_slice(&[first, second, b'\n']);
        }
    }
    fs::write(source.join("pairs.txt"), pairs).unwrap();
    fs::write(source.join("padding.txt"), b"xxx\n".repeat(6 * 1024 * 256)).unwrap();

    let (index_path, capacity) = build_and_publish_hyper(&source, workspace.join("store")).unwrap();
    assert!(capacity.observed_bigrams >= alphabet.len().pow(2));
    assert!(capacity.index_source_ratio() > 0.003);
    assert_eq!(capacity.anchor_section_bytes, 0);
    assert_eq!(
        capacity.total_index_bytes,
        fs::metadata(&index_path).unwrap().len()
    );

    let index = HyperIndex::open(&source, &index_path).unwrap();
    for query in ["~!", "CAPACITY_MARKER"] {
        let result = index.search_first_batch(query, false).unwrap();
        assert_eq!(result.hits.len(), 1, "{query}");
        assert_eq!(
            index.resolve_path(result.hits[0].file_id).unwrap().to_str(),
            Some("pairs.txt")
        );
    }
    assert!(
        index
            .search_first_batch("absent_marker", false)
            .unwrap()
            .hits
            .is_empty()
    );
    drop(index);
    fs::remove_dir_all(workspace).unwrap();
}
