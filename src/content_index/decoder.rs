//! Stable text reading & encoding detection for `ContentIndex`.

use crate::extraction::{ExtractorConfig, extract_document_stream};
use crate::hyper_doc::{DocKind, extract_logical_units_bytes};
use crate::simd;
use std::fs;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

const SUPPORTED_EXTENSIONS: &str = "txt text md rst adoc log csv tsv json jsonl ndjson xml yaml yml toml ini cfg conf properties html htm css scss sql rs c h cc cpp hpp cs java kt swift go rb py ps1 cmd bat sh js mjs cjs ts tsx jsx vue svelte pdf docx docm xlsx xlsm pptx pptm";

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

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn read_stable_text(path: &Path, config: &ExtractorConfig) -> Result<String> {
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
        // Fast in-process extraction first for OOXML; fallback to external helper if needed.
        Some("docx" | "xlsx" | "pptx") => {
            extract_logical_units_bytes(path, DocKind::from_path(path))
                .or_else(|_| extract_document_stream(path, config).map_err(io::Error::other))?
        }
        Some("pdf") => extract_document_stream(path, config)
            .or_else(|_| extract_logical_units_bytes(path, DocKind::Pdf))?,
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
    decode_text_bytes(bytes)
}

#[inline]
pub(crate) fn decode_text_bytes(bytes: Vec<u8>) -> Result<String> {
    if let Some((encoding, offset)) = encoding_rs::Encoding::for_bom(&bytes) {
        return Ok(encoding
            .decode_without_bom_handling(&bytes[offset..])
            .0
            .into_owned());
    }
    // SIMD-accelerated NUL byte detection (AVX-512BW / AVX2)
    if simd::memchr(&bytes, 0).is_some() {
        return Err(io::Error::other("binary text source").into());
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => Ok(encoding_rs::SHIFT_JIS
            .decode_without_bom_handling(error.as_bytes())
            .0
            .into_owned()),
    }
}
