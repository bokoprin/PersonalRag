use personalrag_v2::hyper::{HyperIndex, build_and_publish_hyper};
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn builds_reopens_and_searches_hyper_index() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let workspace =
        std::env::temp_dir().join(format!("personalrag-hyper-{}-{stamp}", std::process::id()));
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
