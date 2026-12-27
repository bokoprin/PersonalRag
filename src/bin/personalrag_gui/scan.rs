use personalrag_v2::content_index::{ContentIndex, ContentProgress, ContentSource};
use personalrag_v2::extraction::ExtractorConfig;
use personalrag_v2::governor::BackgroundPriorityGuard;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub(super) fn folders(store: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_to_string(store.join("folders.txt")) {
        Ok(text) => Ok(text
            .lines()
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub(super) fn save_folders(store: &Path, folders: &[PathBuf]) -> io::Result<()> {
    fs::create_dir_all(store)?;
    let text = folders
        .iter()
        .map(|path| format!("{}\n", path.display()))
        .collect::<String>();
    let pending = store.join(format!("folders.{}.tmp", std::process::id()));
    fs::write(&pending, text)?;
    fs::rename(pending, store.join("folders.txt"))
}

/// Enumerates all entries under `root` via NTFS MFT (FSCTL_ENUM_USN_DATA),
/// avoiding recursive `read_dir` traversal. Returns `None` when the volume
/// is not NTFS, the caller lacks admin rights, or any step fails, so the
/// caller falls back to the classic directory walk.
#[cfg(windows)]
fn enumerate_usn_root(root: &Path, store: &Path) -> Option<Vec<ContentSource>> {
    use personalrag_v2::product::windows_volume_device;
    use personalrag_v2::usn::FrnTree;
    use personalrag_v2::windows_usn::live::VolumeHandle;

    let device = windows_volume_device(root).ok()?;
    let handle = VolumeHandle::open(&device).ok()?;
    let mut tree = FrnTree::default();
    let mut start_frn: u64 = 0;
    let mut iterations = 0_usize;
    loop {
        iterations += 1;
        if iterations > 100_000 {
            return None;
        }
        let (next_frn, records) = handle.enum_mft(start_frn, 0, i64::MAX, 1 << 20).ok()?;
        for record in records {
            tree.insert(
                record.file_reference,
                record.parent_reference,
                record.name,
                record.attributes & 0x10 != 0,
            );
        }
        if next_frn == 0 {
            break;
        }
        start_frn = next_frn;
    }
    let drive = root
        .components()
        .next()?
        .as_os_str()
        .to_string_lossy()
        .into_owned();
    let root_prefix = root
        .display()
        .to_string()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let mut out = Vec::new();
    for (file_id, _parent, _name, _is_dir) in tree.iter_all() {
        let Some(rel) = tree.path_from_root(file_id) else {
            continue;
        };
        let mut full = PathBuf::from(&drive);
        for part in rel.components() {
            if part.as_os_str() != "." {
                full.push(part);
            }
        }
        if !full
            .display()
            .to_string()
            .to_ascii_lowercase()
            .starts_with(&root_prefix)
        {
            continue;
        }
        if full.starts_with(store) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        let directory = metadata.is_dir();
        if !directory && !metadata.is_file() {
            continue;
        }
        out.push(ContentSource {
            path: full,
            size: if directory { 0 } else { metadata.len() },
            modified_ns: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_nanos()),
            directory,
        });
    }
    Some(out)
}

pub(super) fn scan_content(
    root: &Path,
    store: &Path,
    extractor: &ExtractorConfig,
    stop: &AtomicBool,
    publish: &impl Fn(String, bool),
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let _bg_prio = BackgroundPriorityGuard::enter();
    let mut extra = folders(store)?;
    extra.retain(|path| path.is_absolute() && path != root);
    let mut pending = extra;
    pending.push(root.to_path_buf());
    let mut visited = HashSet::new();
    let mut index = ContentIndex::open_for_scan(store)?;
    let generation = index.begin_scan()?;
    let mut progress = ContentProgress::default();
    let mut directory_errors = 0;
    let mut batch = Vec::with_capacity(1024);
    let mut last_ui = Instant::now();
    let mut last_refresh = None;
    let stopped = || stop.load(Ordering::Relaxed);
    // Fast path: enumerate via NTFS MFT when every root allows it; any
    // failure falls through to the classic recursive walk below.
    #[cfg(windows)]
    {
        let mut usn_sources: Option<Vec<ContentSource>> = Some(Vec::new());
        for dir in &pending {
            match enumerate_usn_root(dir, store) {
                Some(mut sources) => usn_sources.as_mut().unwrap().append(&mut sources),
                None => {
                    usn_sources = None;
                    break;
                }
            }
        }
        if let Some(sources) = usn_sources {
            let mut batch = Vec::with_capacity(1024);
            let mut last_ui = Instant::now();
            let mut last_refresh = None;
            for source in sources {
                if stopped() {
                    return Ok(false);
                }
                batch.push(source);
                if batch.len() == batch.capacity() {
                    let result = index.update_batch(generation, &batch, extractor, &stopped)?;
                    progress.visited += result.visited;
                    progress.skipped += result.skipped;
                    batch.clear();
                    let due = last_refresh
                        .is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(60));
                    let refresh = due && index.publish_checkpoint(generation)?;
                    if refresh || last_ui.elapsed() >= Duration::from_secs(2) {
                        publish(
                            format!(
                                "Indexing: {} entries checked (MFT) · {} unreadable files or folders",
                                progress.visited,
                                progress.skipped + directory_errors
                            ),
                            refresh,
                        );
                        last_ui = Instant::now();
                        if due {
                            last_refresh = Some(last_ui);
                        }
                    }
                }
            }
            let result = index.update_batch(generation, &batch, extractor, &stopped)?;
            progress.visited += result.visited;
            progress.skipped += result.skipped;
            if stopped() {
                return Ok(false);
            }
            let indexed = index.finish_scan(generation)?;
            publish(
                format!(
                    "Index ready: {} entries checked (MFT) · {indexed} with content · {} unreadable files or folders",
                    progress.visited,
                    progress.skipped + directory_errors
                ),
                true,
            );
            return Ok(true);
        }
    }
    let folder_priority = |path: &Path| match path.file_name().and_then(|name| name.to_str()) {
        Some("Windows" | "Program Files" | "Program Files (x86)" | "ProgramData") => 1,
        _ => 0,
    };
    while let Some(dir) = pending.pop() {
        if stopped() {
            return Ok(false);
        }
        if dir.starts_with(store) || !visited.insert(dir.clone()) {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                index.preserve_unreadable_folder(generation, &dir)?;
                directory_errors += 1;
                continue;
            }
        };
        let mut children = Vec::new();
        let mut incomplete = false;
        for entry in entries {
            if stopped() {
                return Ok(false);
            }
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            let path = entry.path();
            if path.starts_with(store) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                incomplete = true;
                continue;
            };
            let directory = metadata.is_dir();
            if !directory && !metadata.is_file() {
                continue;
            }
            // Keep junctions visible as names. Descend only through real directories to avoid cycles.
            if directory && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                children.push(path.clone());
            }
            batch.push(ContentSource {
                path,
                size: if directory { 0 } else { metadata.len() },
                modified_ns: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |time| time.as_nanos()),
                directory,
            });
            if batch.len() == batch.capacity() {
                let result = index.update_batch(generation, &batch, extractor, &stopped)?;
                progress.visited += result.visited;
                progress.skipped += result.skipped;
                batch.clear();
                let due =
                    last_refresh.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(60));
                let refresh = due && index.publish_checkpoint(generation)?;
                if refresh || last_ui.elapsed() >= Duration::from_secs(2) {
                    publish(
                        format!(
                            "Indexing: {} entries checked · {} unreadable files or folders",
                            progress.visited,
                            progress.skipped + directory_errors
                        ),
                        refresh,
                    );
                    last_ui = Instant::now();
                    if due {
                        last_refresh = Some(last_ui);
                    }
                }
            }
        }
        if incomplete {
            index.preserve_unreadable_folder(generation, &dir)?;
            directory_errors += 1;
        }
        children.sort_unstable_by(|left, right| {
            folder_priority(right)
                .cmp(&folder_priority(left))
                .then_with(|| right.cmp(left))
        });
        pending.extend(children);
    }
    let result = index.update_batch(generation, &batch, extractor, &stopped)?;
    progress.visited += result.visited;
    progress.skipped += result.skipped;
    if stopped() {
        return Ok(false);
    }
    let indexed = index.finish_scan(generation)?;
    publish(
        format!(
            "Index ready: {} entries checked · {indexed} with content · {} unreadable files or folders",
            progress.visited,
            progress.skipped + directory_errors
        ),
        true,
    );
    Ok(true)
}
