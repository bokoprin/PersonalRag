//! Persistent full-text snapshots for the Windows desktop search.
//!
//! SQLite stores the extracted text and a contentless FTS5 index of Unicode
//! grams. Candidate selection includes one- and two-character substrings;
//! exact verification and previews only read the stored text.

use crate::extraction::{ExtractorConfig, extract_document_stream};
use crate::gui::{
    GuiContentMode, GuiFileScope, GuiResultRow, GuiSearchRequest, GuiSearchResponse,
    GuiSearchStats, format_gui_match, gui_file_query_matches,
};
use crate::hyper_doc::{DocKind, extract_logical_units_bytes};
use crate::{MetadataFileKind, RegexPattern, WildcardPattern, normalize_str, normalize_utf8};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

const SUPPORTED_EXTENSIONS: &str = "txt text md rst adoc log csv tsv json jsonl ndjson xml yaml yml toml ini cfg conf properties html htm css scss sql rs c h cc cpp hpp cs java kt swift go rb py ps1 cmd bat sh js mjs cjs ts tsx jsx vue svelte pdf docx docm xlsx xlsm pptx pptm";
const INDEX_FILE: &str = "content-index-v1.sqlite3";

pub fn supports_content(path: &Path) -> bool {
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        return SUPPORTED_EXTENSIONS
            .split_ascii_whitespace()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension));
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["README", "LICENSE", "Makefile", "Dockerfile"]
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(name))
        })
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone)]
pub struct ContentSource {
    pub path: PathBuf,
    pub size: u64,
    pub modified_ns: u128,
    pub directory: bool,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct ContentProgress {
    pub visited: usize,
    pub skipped: usize,
}

pub struct ContentIndex {
    connection: Connection,
}

impl ContentIndex {
    pub fn open(store: &Path) -> Result<Self> {
        fs::create_dir_all(store)?;
        let connection = Connection::open(store.join(INDEX_FILE))?;
        connection.busy_timeout(Duration::from_secs(4))?;
        if connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? == 0 {
            connection.execute_batch(
                "PRAGMA journal_mode=WAL;
                 BEGIN IMMEDIATE;
                 CREATE TABLE IF NOT EXISTS files (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    path TEXT UNIQUE NOT NULL, size INTEGER NOT NULL,
                    modified INTEGER NOT NULL, seen INTEGER NOT NULL, directory INTEGER NOT NULL, body TEXT
                 );
                 CREATE VIRTUAL TABLE IF NOT EXISTS grams USING fts5(term,
                    content='', contentless_delete=1, detail=none, tokenize='ascii');
                 CREATE VIRTUAL TABLE IF NOT EXISTS name_grams USING fts5(term,
                    content='', contentless_delete=1, detail=none, tokenize='ascii');
                 CREATE TABLE IF NOT EXISTS catalog (id INTEGER PRIMARY KEY, generation INTEGER NOT NULL);
                 INSERT OR IGNORE INTO catalog VALUES (1, 0);
                 PRAGMA user_version=1;
                 COMMIT;",
            )?;
        }
        Ok(Self { connection })
    }

    pub fn begin_scan(&mut self) -> Result<i64> {
        Ok(self.connection.query_row(
            "UPDATE catalog SET generation = generation + 1 WHERE id=1 RETURNING generation",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn update_batch(
        &mut self,
        scan: i64,
        sources: &[ContentSource],
        extractor: &ExtractorConfig,
        stopped: &impl Fn() -> bool,
    ) -> Result<ContentProgress> {
        let tx = self.connection.transaction()?;
        let latest: i64 = tx.query_row("SELECT generation FROM catalog WHERE id=1", [], |row| {
            row.get(0)
        })?;
        if latest != scan {
            return Err(io::Error::other("a newer content scan has started").into());
        }
        let mut progress = ContentProgress::default();
        let mut locate = tx.prepare_cached(
            "SELECT id, size, modified, body IS NOT NULL, directory FROM files WHERE path=?1",
        )?;
        let mut touch = tx.prepare_cached("UPDATE files SET seen=?1 WHERE id=?2")?;
        let mut record = tx.prepare_cached(
            "INSERT INTO files(path,size,modified,seen,body,directory) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(path) DO UPDATE SET size=excluded.size, modified=excluded.modified,
             seen=excluded.seen, body=excluded.body, directory=excluded.directory RETURNING id",
        )?;
        let mut erase = tx.prepare_cached("DELETE FROM grams WHERE rowid=?1")?;
        let mut index = tx.prepare_cached("INSERT INTO grams(rowid,term) VALUES (?1,?2)")?;
        let mut names = tx.prepare_cached("INSERT INTO name_grams(rowid,term) VALUES (?1,?2)")?;
        for source in sources {
            if stopped() {
                break;
            }
            progress.visited += 1;
            let path = source.path.to_string_lossy();
            let old = locate
                .query_row([path.as_ref()], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, bool>(4)?,
                    ))
                })
                .optional()?;
            let size = i64::try_from(source.size).unwrap_or(i64::MAX);
            let modified = i64::try_from(source.modified_ns).unwrap_or(i64::MAX);
            let wants_body = !source.directory && supports_content(&source.path);
            if let Some((id, old_size, old_modified, has_body, directory)) = old
                && old_size == size
                && old_modified == modified
                && (!wants_body || (modified != 0 && has_body))
                && directory == source.directory
            {
                touch.execute(params![scan, id])?;
                continue;
            }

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
            let id: i64 = record.query_row(
                params![path.as_ref(), size, modified, scan, body, source.directory],
                |r| r.get(0),
            )?;
            if old.is_none() {
                names.execute(params![id, document_terms(&path.replace('\\', "/"))])?;
            }
            if let Some((_, _, _, true, _)) = old {
                erase.execute([id])?;
            }
            if let Some(text) = body.as_deref() {
                index.execute(params![id, document_terms(text)])?;
            }
        }
        drop((locate, touch, record, erase, index, names));
        tx.commit()?;
        Ok(progress)
    }

    pub fn finish_scan(&mut self, scan: i64) -> Result<usize> {
        let tx = self.connection.transaction()?;
        // A newer scan may have been started by another desktop instance.
        let latest: i64 = tx.query_row("SELECT generation FROM catalog WHERE id=1", [], |r| {
            r.get(0)
        })?;
        if latest == scan {
            tx.execute("DELETE FROM grams WHERE rowid IN (SELECT id FROM files WHERE seen < ?1 AND body IS NOT NULL)", [scan])?;
            tx.execute(
                "DELETE FROM name_grams WHERE rowid IN (SELECT id FROM files WHERE seen < ?1)",
                [scan],
            )?;
            tx.execute("DELETE FROM files WHERE seen < ?1", [scan])?;
        }
        let total: i64 = tx.query_row(
            "SELECT count(*) FROM files WHERE body IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(total as usize)
    }

    pub fn preserve_unreadable_folder(&self, scan: i64, folder: &Path) -> Result<()> {
        let prefix = format!(
            "{}{}",
            folder.display().to_string().trim_end_matches(['\\', '/']),
            std::path::MAIN_SEPARATOR
        );
        // Replace the final separator with the next scalar to bound a prefix range.
        let mut end = prefix.clone();
        let separator = end.pop().expect("folder path separator");
        end.push(char::from_u32(u32::from(separator) + 1).expect("ASCII separator"));
        self.connection.execute(
            "UPDATE files SET seen=?1 WHERE seen < ?1 AND path >= ?2 AND path < ?3",
            params![scan, prefix, end],
        )?;
        Ok(())
    }

    pub fn search(
        &self,
        request: &GuiSearchRequest,
        filename_regex: bool,
    ) -> Result<(GuiSearchResponse, bool)> {
        let started = Instant::now();
        let pattern = ContentPattern::new(request)?;
        let terms = pattern.candidate_terms();
        let path_regex = (filename_regex && !request.file_query.is_empty())
            .then(|| RegexPattern::compile(&request.file_query, request.case_sensitive))
            .transpose()?;
        let mut statement = self.connection.prepare_cached(if terms.is_empty() {
            "SELECT id,path,size,modified,body FROM files WHERE body IS NOT NULL"
        } else {
            "SELECT f.id,f.path,f.size,f.modified,f.body
             FROM grams JOIN files f ON f.id=grams.rowid WHERE grams MATCH ?1 AND f.body IS NOT NULL"
        })?;
        let mut cursor = if terms.is_empty() {
            statement.query([])?
        } else {
            statement.query([terms])?
        };
        let mut rows = Vec::new();
        let mut examined = 0;
        let mut more = false;
        let limit = request.max_files.max(1);
        while let Some(item) = cursor.next()? {
            let path = Path::new(item.get_ref(1)?.as_str()?);
            if !file_matches(path, request, path_regex.as_ref()) {
                continue;
            }
            examined += 1;
            let body = item.get_ref(4)?.as_str()?;
            let matches = pattern.matches(path, body);
            if matches.is_empty() {
                continue;
            }
            if rows.len() == limit {
                more = true;
                break;
            }
            rows.push(GuiResultRow {
                file_id: item.get::<_, i64>(0)? as u64,
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                relative_path: path.parent().unwrap_or(path).to_path_buf(),
                absolute_path: path.to_path_buf(),
                size: item.get::<_, i64>(2)? as u64,
                modified_ns: item.get::<_, i64>(3)? as u128,
                kind: MetadataFileKind::File,
                matches,
            });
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
        let start = Instant::now();
        let expression = request.file_query.trim();
        let regex = (filename_regex && !expression.is_empty())
            .then(|| RegexPattern::compile(expression, request.case_sensitive))
            .transpose()?;
        let anchor = if let Some(pattern) = &regex {
            pattern
                .mandatory_literal()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or_default()
        } else if expression.contains(['|', '!', '*', '?', ':', '"', '\\', '/']) {
            ""
        } else {
            expression
                .split_whitespace()
                .max_by_key(|term| term.len())
                .unwrap_or_default()
        };
        let terms = query_terms(anchor);
        let mut sql = self.connection.prepare_cached(if terms.is_empty() {
            "SELECT id,path,size,modified,directory FROM files"
        } else {
            "SELECT f.id,f.path,f.size,f.modified,f.directory FROM name_grams JOIN files f ON f.id=name_grams.rowid WHERE name_grams MATCH ?1"
        })?;
        let mut cursor = if terms.is_empty() {
            sql.query([])?
        } else {
            sql.query([terms])?
        };
        let mut rows = Vec::new();
        let mut more = false;
        while let Some(item) = cursor.next()? {
            let path = Path::new(item.get_ref(1)?.as_str()?);
            let directory = item.get::<_, bool>(4)?;
            if !catalog_name_matches(path, directory, request, regex.as_ref(), whole_word) {
                continue;
            }
            if rows.len() >= request.max_files.max(1) {
                more = true;
                break;
            }
            rows.push(GuiResultRow {
                file_id: item.get::<_, i64>(0)? as u64,
                name: path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                relative_path: path.parent().unwrap_or(path).to_path_buf(),
                absolute_path: path.to_path_buf(),
                size: item.get::<_, i64>(2)? as u64,
                modified_ns: item.get::<_, i64>(3)? as u128,
                kind: if directory {
                    MetadataFileKind::Directory
                } else {
                    MetadataFileKind::File
                },
                matches: Vec::new(),
            });
        }
        let stats = GuiSearchStats {
            elapsed: start.elapsed(),
            returned_files: rows.len(),
            ..GuiSearchStats::default()
        };
        Ok((GuiSearchResponse { rows, stats }, more))
    }
}

fn catalog_name_matches(
    path: &Path,
    directory: bool,
    request: &GuiSearchRequest,
    regex: Option<&RegexPattern>,
    whole_word: bool,
) -> bool {
    if regex.is_some() {
        return file_matches(path, request, regex);
    }
    request.file_query.split('|').any(|group| {
        group.split('"').enumerate().all(|(i, part)| {
            let matches = |term: &str| {
                let (negate, term) = term
                    .strip_prefix('!')
                    .map_or((false, term), |term| (true, term));
                let matched = match term {
                    "file:" => !directory,
                    "folder:" => directory,
                    _ if whole_word && !term.contains([':', '\\', '/', '*', '?']) => {
                        let name = if request.file_scope == GuiFileScope::FullPath {
                            path.as_os_str()
                        } else {
                            path.file_name().unwrap_or(path.as_os_str())
                        };
                        name.to_string_lossy()
                            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                            .any(|word| {
                                normalize_str(word, request.case_sensitive).bytes()
                                    == normalize_str(term, request.case_sensitive).bytes()
                            })
                    }
                    _ if (term.contains('*') || term.contains('?')) && !term.starts_with("*.") => {
                        let name = if request.file_scope == GuiFileScope::FullPath {
                            path.as_os_str()
                        } else {
                            path.file_name().unwrap_or(path.as_os_str())
                        };
                        WildcardPattern::compile(term, request.case_sensitive).is_ok_and(|p| {
                            !p.find_starts(name.to_string_lossy().as_bytes()).is_empty()
                        })
                    }
                    _ => match_file_term(path, request, term),
                };
                matched != negate
            };
            if i % 2 == 1 {
                matches(part)
            } else {
                part.split_whitespace().all(matches)
            }
        })
    })
}

fn file_matches(path: &Path, request: &GuiSearchRequest, regex: Option<&RegexPattern>) -> bool {
    if let Some(regex) = regex {
        let name = match request.file_scope {
            GuiFileScope::FullPath => path.to_str(),
            GuiFileScope::Filename => path.file_name().and_then(|name| name.to_str()),
        };
        return name.is_some_and(|name| !regex.find_starts(name.as_bytes()).is_empty());
    }
    request.file_query.split('"').enumerate().all(|(i, part)| {
        if i % 2 == 1 {
            return match_file_term(path, request, part);
        }
        part.split_whitespace()
            .all(|term| match_file_term(path, request, term))
    })
}

fn match_file_term(path: &Path, request: &GuiSearchRequest, term: &str) -> bool {
    if let Some(extensions) = term
        .strip_prefix("ext:")
        .or_else(|| term.strip_prefix("*."))
    {
        return path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                extensions
                    .split(';')
                    .any(|wanted| ext.eq_ignore_ascii_case(wanted))
            });
    }
    let (term, scope) = if let Some(term) = term.strip_prefix("exact:") {
        return path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                normalize_str(name, request.case_sensitive).bytes()
                    == normalize_str(term, request.case_sensitive).bytes()
            });
    } else if term.contains(['/', '\\']) {
        (term, GuiFileScope::FullPath)
    } else {
        (term, request.file_scope)
    };
    gui_file_query_matches(path, term, scope, request.case_sensitive)
}

enum ContentPattern {
    Literal(String, bool),
    Regex(RegexPattern),
    Wildcard(WildcardPattern),
}

impl ContentPattern {
    fn new(request: &GuiSearchRequest) -> Result<Self> {
        let query = &request.content_query;
        let case = request.case_sensitive;
        Ok(match request.content_mode {
            GuiContentMode::Literal => Self::Literal(
                String::from_utf8(normalize_str(query, case).bytes().to_vec())?,
                case,
            ),
            GuiContentMode::Regex => Self::Regex(RegexPattern::compile(query, case)?),
            GuiContentMode::Wildcard => Self::Wildcard(WildcardPattern::compile(query, case)?),
        })
    }

    fn candidate_terms(&self) -> String {
        let anchor = match self {
            Self::Literal(query, _) => Some(query.as_bytes()),
            Self::Regex(pattern) => pattern.mandatory_literal(),
            Self::Wildcard(pattern) => pattern.mandatory_literal(),
        };
        let Some(anchor) = anchor.and_then(|bytes| std::str::from_utf8(bytes).ok()) else {
            return String::new();
        };
        query_terms(anchor)
    }
}

fn query_terms(anchor: &str) -> String {
    let normalized = normalize_str(anchor, false);
    let chars: Vec<_> = std::str::from_utf8(normalized.bytes())
        .unwrap_or_default()
        .chars()
        .collect();
    if chars.is_empty() {
        return String::new();
    }
    let width = chars.len().min(3);
    let step = (chars.len() - width + 1).div_ceil(8);
    let mut keys = HashSet::new();
    let mut terms = String::new();
    for window in chars.windows(width).step_by(step) {
        let gram = window
            .iter()
            .fold(1, |key, ch| (key << 21) | u64::from(*ch));
        if keys.insert(gram) {
            if !terms.is_empty() {
                terms.push(' ');
            }
            write!(terms, "g{gram:x}").expect("write to String");
        }
    }
    terms
}

impl ContentPattern {
    fn matches(&self, path: &Path, body: &str) -> Vec<crate::gui::GuiMatch> {
        let mut matches = Vec::new();
        for (i, line) in body.lines().enumerate() {
            let offsets = match self {
                Self::Literal(query, case) => {
                    let normalized = normalize_utf8(line.as_bytes(), *case);
                    let bytes = normalized.as_ref().map_or(line.as_bytes(), |n| n.bytes());
                    if query.is_empty() {
                        continue;
                    }
                    bytes
                        .windows(query.len())
                        .enumerate()
                        .filter(|(_, w)| *w == query.as_bytes())
                        .take(3 - matches.len())
                        .map(|(offset, _)| {
                            normalized
                                .as_ref()
                                .map_or(offset as u32, |n| n.origin_at(offset))
                        })
                        .collect()
                }
                Self::Regex(pattern) => pattern.find_starts(line.as_bytes()),
                Self::Wildcard(pattern) => pattern.find_starts(line.as_bytes()),
            };
            for offset in offsets.into_iter().take(3 - matches.len()) {
                matches.push(format_gui_match(path, (i + 1) as u32, offset, line));
            }
            if matches.len() == 3 {
                break;
            }
        }
        matches
    }
}

fn document_terms(body: &str) -> String {
    let mut keys = HashSet::new();
    for line in body.lines() {
        let normalized = normalize_str(line, false);
        let mut previous = 0;
        let mut second_previous = 0;
        for ch in std::str::from_utf8(normalized.bytes())
            .unwrap_or_default()
            .chars()
        {
            let single = (1 << 21) | u64::from(ch);
            keys.insert(single);
            if previous != 0 {
                keys.insert((previous << 21) | u64::from(ch));
            }
            if second_previous != 0 {
                let pair = (second_previous << 21) | (previous & ((1 << 21) - 1));
                keys.insert((pair << 21) | u64::from(ch));
            }
            second_previous = previous;
            previous = single;
        }
    }
    let mut terms = String::new();
    for key in keys {
        write!(terms, "g{key:x} ").expect("write to String");
    }
    terms
}

fn read_stable_text(path: &Path, config: &ExtractorConfig) -> Result<String> {
    let before = fs::metadata(path)?;
    if !before.is_file() {
        return Err(io::Error::other("source is not a file").into());
    }
    let bytes = match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("docm") => extract_logical_units_bytes(path, DocKind::Docx)?,
        Some("xlsm") => extract_logical_units_bytes(path, DocKind::Xlsx)?,
        Some("pptm") => extract_logical_units_bytes(path, DocKind::Pptx)?,
        Some("pdf" | "docx" | "xlsx" | "pptx") => extract_document_stream(path, config)
            .or_else(|_| extract_logical_units_bytes(path, DocKind::from_path(path)))?,
        _ => fs::read(path)?,
    };
    let after = fs::metadata(path)?;
    let stamp = |metadata: &fs::Metadata| {
        metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    };
    if before.len() != after.len() || stamp(&before) != stamp(&after) {
        return Err(io::Error::other("source changed while indexing").into());
    }
    let text = if let Some((encoding, offset)) = encoding_rs::Encoding::for_bom(&bytes) {
        encoding
            .decode_without_bom_handling(&bytes[offset..])
            .0
            .into_owned()
    } else {
        if bytes.contains(&0) {
            return Err(io::Error::other("binary text source").into());
        }
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => encoding_rs::SHIFT_JIS
                .decode_without_bom_handling(error.as_bytes())
                .0
                .into_owned(),
        }
    };
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn japanese_queries_and_previews_use_saved_text_across_restarts() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "personalrag-content-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&base).unwrap();
        let file = base.join("sample.txt");
        let second = base.join("spread.txt");
        let store = base.join("store");
        fs::write(&file, "明細\n今月の給与です\nStraße").unwrap();
        fs::write(&second, "給\n与\n今月の給付").unwrap();
        let src = |path: &Path, stamp| ContentSource {
            path: path.to_path_buf(),
            size: fs::metadata(path).unwrap().len(),
            modified_ns: stamp,
            directory: false,
        };
        let config = ExtractorConfig::default();
        let mut index = ContentIndex::open(&store).unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(
                generation,
                &[src(&file, 1), src(&second, 1)],
                &config,
                &|| false,
            )
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 2);
        assert_eq!(
            index
                .search_names(
                    &GuiSearchRequest {
                        file_query: "sam".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                    false
                )
                .unwrap()
                .0
                .rows[0]
                .absolute_path,
            file
        );

        drop(index);
        fs::remove_file(&file).unwrap();
        let mut index = ContentIndex::open(&store).unwrap();
        let query = |text: &str, mode| GuiSearchRequest {
            content_query: text.into(),
            content_mode: mode,
            ..GuiSearchRequest::default()
        };
        for (text, mode) in [
            ("給与", GuiContentMode::Literal),
            ("今月の給[与]", GuiContentMode::Regex),
            ("今月の給?です", GuiContentMode::Wildcard),
        ] {
            let (response, more) = index.search(&query(text, mode), false).unwrap();
            assert!(!more);
            assert_eq!(response.rows.len(), 1, "{text}");
            let row = &response.rows[0];
            assert_eq!(row.absolute_path, file);
            assert_eq!(row.matches[0].line_number, 2);
            assert!(row.matches[0].preview.contains("給与"));
        }
        assert_eq!(
            index
                .search(&query("給", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .len(),
            2
        );
        assert_eq!(
            index
                .search(&query("STRASSE", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .len(),
            1
        );
        assert!(
            index
                .search(&query("給与額", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .is_empty()
        );

        // A successful new catalog removes absent files and replaces modified text.
        fs::write(&second, "新しい給与情報").unwrap();
        let generation = index.begin_scan().unwrap();
        index
            .update_batch(generation, &[src(&second, 2)], &config, &|| false)
            .unwrap();
        assert_eq!(index.finish_scan(generation).unwrap(), 1);
        assert!(
            index
                .search_names(
                    &GuiSearchRequest {
                        file_query: "sample".into(),
                        ..GuiSearchRequest::default()
                    },
                    false,
                    false
                )
                .unwrap()
                .0
                .rows
                .is_empty()
        );
        let result = index
            .search(&query("給与", GuiContentMode::Literal), false)
            .unwrap()
            .0;
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].absolute_path, second);
        assert!(
            index
                .search(&query("給付", GuiContentMode::Literal), false)
                .unwrap()
                .0
                .rows
                .is_empty()
        );
        drop(index);
        fs::remove_dir_all(base).unwrap();
    }
}
