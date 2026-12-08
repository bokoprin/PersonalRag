//! Zero-dependency, in-process high-speed extractor for DOCX, XLSX, PPTX, and PDF.
//! - Pure-Rust ZIP reader + full RFC 1951 DEFLATE (Inflate) decoder operating directly on `mmap` slices.
//! - Streaming XML logical-unit extractors for Word (`w:p`), Excel (`c` + `sharedStrings`), PowerPoint (`a:p`).
//! - Dual-path PDF extractor: fast in-process FlateDecode + `BT/ET` text parser with automatic
//!   `pdftotext` fallback for CMap/CIDFont/complex encodings.

use crate::extraction::ExtractorConfig;
use crate::hyper::MmapView;
use std::io;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DocKind {
    PlainText = 0,
    Pdf = 1,
    Docx = 2,
    Xlsx = 3,
    Pptx = 4,
}

impl DocKind {
    #[inline]
    pub fn from_path(path: &Path) -> Self {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Self::PlainText;
        };
        if ext.eq_ignore_ascii_case("pdf") {
            Self::Pdf
        } else if ext.eq_ignore_ascii_case("docx") {
            Self::Docx
        } else if ext.eq_ignore_ascii_case("xlsx") {
            Self::Xlsx
        } else if ext.eq_ignore_ascii_case("pptx") {
            Self::Pptx
        } else {
            Self::PlainText
        }
    }

    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Pdf,
            2 => Self::Docx,
            3 => Self::Xlsx,
            4 => Self::Pptx,
            _ => Self::PlainText,
        }
    }

    #[inline]
    pub fn is_document(self) -> bool {
        self != Self::PlainText
    }
}

/// Extracts LF-delimited UTF-8 logical units from a PDF/DOCX/XLSX/PPTX file.
/// Each logical unit is a single line (internal CR/LF collapsed to spaces).
pub fn extract_logical_units_bytes(path: &Path, kind: DocKind) -> io::Result<Vec<u8>> {
    match kind {
        DocKind::PlainText => {
            let mapped = MmapView::open(path)?;
            Ok(mapped.as_slice().to_vec())
        }
        DocKind::Docx => {
            let mapped = MmapView::open(path)?;
            extract_docx(mapped.as_slice())
        }
        DocKind::Xlsx => {
            let mapped = MmapView::open(path)?;
            extract_xlsx(mapped.as_slice())
        }
        DocKind::Pptx => {
            let mapped = MmapView::open(path)?;
            extract_pptx(mapped.as_slice())
        }
        DocKind::Pdf => extract_pdf(path),
    }
}

// ---------------------------------------------------------------------------
// Minimal Pure-Rust RFC 1951 DEFLATE (Inflate) Decoder
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    #[inline]
    fn fill(&mut self) {
        while self.bit_cnt <= 56 && self.byte_pos < self.data.len() {
            self.bit_buf |= (self.data[self.byte_pos] as u64) << self.bit_cnt;
            self.byte_pos += 1;
            self.bit_cnt += 8;
        }
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> io::Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        if self.bit_cnt < n {
            self.fill();
            if self.bit_cnt < n {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "deflate eof"));
            }
        }
        let val = (self.bit_buf & ((1_u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    #[inline]
    fn align_byte(&mut self) {
        let drop = self.bit_cnt & 7;
        self.bit_buf >>= drop;
        self.bit_cnt -= drop;
    }

    fn read_aligned_u16(&mut self) -> io::Result<u16> {
        self.align_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_aligned_bytes(&mut self, len: usize, out: &mut Vec<u8>) -> io::Result<()> {
        self.align_byte();
        while self.bit_cnt >= 8 && out.len() < out.len() + len {
            break;
        }
        // Rewind buffered whole bytes back to byte_pos
        let buffered_bytes = (self.bit_cnt / 8) as usize;
        self.byte_pos -= buffered_bytes;
        self.bit_buf = 0;
        self.bit_cnt = 0;
        if self.byte_pos + len > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "deflate stored eof",
            ));
        }
        out.extend_from_slice(&self.data[self.byte_pos..self.byte_pos + len]);
        self.byte_pos += len;
        Ok(())
    }
}

struct HuffTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
    max_bits: u32,
}

impl HuffTable {
    fn from_lengths(lengths: &[u8]) -> io::Result<Self> {
        let mut counts = [0_u16; 16];
        let mut max_bits = 0_u32;
        for &l in lengths {
            if l as usize >= 16 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad huff len"));
            }
            if l > 0 {
                counts[l as usize] += 1;
                if l as u32 > max_bits {
                    max_bits = l as u32;
                }
            }
        }
        let mut offsets = [0_u16; 16];
        let mut total = 0_u16;
        for b in 1..16 {
            offsets[b] = total;
            total += counts[b];
        }
        let mut symbols = vec![0_u16; total as usize];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let idx = offsets[l as usize] as usize;
                symbols[idx] = sym as u16;
                offsets[l as usize] += 1;
            }
        }
        Ok(Self {
            counts,
            symbols,
            max_bits,
        })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader<'_>) -> io::Result<u16> {
        let mut code = 0_i32;
        let mut first = 0_i32;
        let mut index = 0_i32;
        for len in 1..=self.max_bits as usize {
            code |= br.read_bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "invalid huff code"))
    }
}

pub fn inflate_raw(input: &[u8], expected_size: usize) -> io::Result<Vec<u8>> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let mut br = BitReader::new(input);
    let mut out = Vec::with_capacity(expected_size.min(64 * 1024 * 1024));

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                let len = br.read_aligned_u16()? as usize;
                let nlen = br.read_aligned_u16()? as usize;
                if (len ^ 0xFFFF) != nlen {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "deflate stored len mismatch",
                    ));
                }
                br.read_aligned_bytes(len, &mut out)?;
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    let mut lit_lens = [0_u8; 288];
                    lit_lens[0..144].fill(8);
                    lit_lens[144..256].fill(9);
                    lit_lens[256..280].fill(7);
                    lit_lens[280..288].fill(8);
                    let dist_lens = [5_u8; 32];
                    (
                        HuffTable::from_lengths(&lit_lens)?,
                        HuffTable::from_lengths(&dist_lens)?,
                    )
                } else {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    let mut cl_lens = [0_u8; 19];
                    for i in 0..hclen {
                        cl_lens[CL_ORDER[i]] = br.read_bits(3)? as u8;
                    }
                    let cl_table = HuffTable::from_lengths(&cl_lens)?;
                    let total = hlit + hdist;
                    let mut lens = Vec::with_capacity(total);
                    while lens.len() < total {
                        let sym = cl_table.decode(&mut br)?;
                        match sym {
                            0..=15 => lens.push(sym as u8),
                            16 => {
                                let prev = *lens.last().ok_or_else(|| {
                                    io::Error::new(io::ErrorKind::InvalidData, "repeat empty")
                                })?;
                                let rep = br.read_bits(2)? as usize + 3;
                                for _ in 0..rep {
                                    lens.push(prev);
                                }
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                lens.resize(lens.len() + rep, 0);
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                lens.resize(lens.len() + rep, 0);
                            }
                            _ => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "bad cl sym",
                                ));
                            }
                        }
                    }
                    if lens.len() != total {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "huff lens overflow",
                        ));
                    }
                    (
                        HuffTable::from_lengths(&lens[..hlit])?,
                        HuffTable::from_lengths(&lens[hlit..])?,
                    )
                };

                loop {
                    let sym = lit_table.decode(&mut br)? as usize;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let lidx = sym - 257;
                        let length = LEN_BASE[lidx] as usize
                            + br.read_bits(LEN_EXTRA[lidx] as u32)? as usize;
                        let dsym = dist_table.decode(&mut br)? as usize;
                        if dsym >= 30 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "bad dist sym",
                            ));
                        }
                        let dist = DIST_BASE[dsym] as usize
                            + br.read_bits(DIST_EXTRA[dsym] as u32)? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "dist out of range",
                            ));
                        }
                        let start = out.len() - dist;
                        if dist >= length {
                            out.extend_from_within(start..start + length);
                        } else {
                            for i in 0..length {
                                let b = out[start + (i % dist)];
                                out.push(b);
                            }
                        }
                    } else {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad lit sym"));
                    }
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "reserved deflate btype",
                ));
            }
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

fn inflate_zlib(input: &[u8]) -> io::Result<Vec<u8>> {
    if input.len() < 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zlib too short"));
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0F) != 8 || (((cmf as u16) * 256 + flg as u16) % 31) != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad zlib header"));
    }
    let start = if (flg & 0x20) != 0 { 6 } else { 2 };
    if start >= input.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zlib truncated"));
    }
    inflate_raw(&input[start..], input.len() * 3)
}

// ---------------------------------------------------------------------------
// Zero-Copy In-Process ZIP Reader
// ---------------------------------------------------------------------------

struct ZipEntry<'a> {
    name: &'a str,
    method: u16,
    comp_size: usize,
    uncomp_size: usize,
    local_header_offset: usize,
}

#[inline]
fn u16_le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

#[inline]
fn u32_le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn parse_zip_directory(data: &[u8]) -> io::Result<Vec<ZipEntry<'_>>> {
    if data.len() < 22 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zip too short"));
    }
    let search_start = data.len().saturating_sub(65_557);
    let mut eocd_off = None;
    let mut i = data.len() - 22;
    loop {
        if &data[i..i + 4] == b"PK\x05\x06" {
            eocd_off = Some(i);
            break;
        }
        if i == search_start {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_off.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no EOCD"))?;
    let entry_count = u16_le(data, eocd + 10) as usize;
    let cd_offset = u32_le(data, eocd + 16) as usize;
    let mut cursor = cd_offset;
    let mut entries = Vec::with_capacity(entry_count);

    for _ in 0..entry_count {
        if cursor + 46 > data.len() || &data[cursor..cursor + 4] != b"PK\x01\x02" {
            break;
        }
        let method = u16_le(data, cursor + 10);
        let comp_size = u32_le(data, cursor + 20) as usize;
        let uncomp_size = u32_le(data, cursor + 24) as usize;
        let name_len = u16_le(data, cursor + 28) as usize;
        let extra_len = u16_le(data, cursor + 30) as usize;
        let comment_len = u16_le(data, cursor + 32) as usize;
        let local_header_offset = u32_le(data, cursor + 42) as usize;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end > data.len() {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&data[name_start..name_end]) {
            entries.push(ZipEntry {
                name,
                method,
                comp_size,
                uncomp_size,
                local_header_offset,
            });
        }
        cursor = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn read_zip_entry(data: &[u8], entry: &ZipEntry<'_>) -> io::Result<Vec<u8>> {
    let off = entry.local_header_offset;
    if off + 30 > data.len() || &data[off..off + 4] != b"PK\x03\x04" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad local header"));
    }
    let name_len = u16_le(data, off + 26) as usize;
    let extra_len = u16_le(data, off + 28) as usize;
    let payload_start = off + 30 + name_len + extra_len;
    let payload_end = payload_start + entry.comp_size;
    if payload_end > data.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zip payload eof"));
    }
    let payload = &data[payload_start..payload_end];
    match entry.method {
        0 => Ok(payload.to_vec()),
        8 => inflate_raw(payload, entry.uncomp_size),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported zip compression method",
        )),
    }
}

// ---------------------------------------------------------------------------
// Fast Streaming XML Entity Unescaper & Logical-Unit Extractors
// ---------------------------------------------------------------------------

fn unescape_xml_into(src: &str, out: &mut String) {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = bytes[i..].iter().position(|&b| b == b';') {
                let ent = &src[i + 1..i + semi];
                match ent {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        if let Ok(code) = u32::from_str_radix(&ent[2..], 16) {
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                    }
                    _ if ent.starts_with('#') => {
                        if let Ok(code) = ent[1..].parse::<u32>() {
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                    }
                    _ => {
                        out.push('&');
                        out.push_str(ent);
                        out.push(';');
                    }
                }
                i += semi + 1;
                continue;
            }
        }
        let ch = src[i..].chars().next().unwrap();
        if ch == '\r' || ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
}

fn push_unit(out: &mut Vec<u8>, unit: &str) {
    let trimmed = unit.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(b'\n');
    }
    out.extend_from_slice(trimmed.as_bytes());
}

/// Extracts all `<tag_open ...> ... </tag_close>` text elements inside each `<block_tag>`.
fn extract_xml_paragraphs(
    xml: &str,
    block_open: &str,
    block_close: &str,
    text_open: &str,
    text_close: &str,
    out: &mut Vec<u8>,
) {
    let mut pos = 0;
    let mut buf = String::with_capacity(256);
    while let Some(bstart_rel) = xml[pos..].find(block_open) {
        let bstart = pos + bstart_rel;
        let after_name = bstart + block_open.len();
        // Verify tag boundary (`>`, ` `, `/`)
        let next_b = xml.as_bytes().get(after_name).copied().unwrap_or(0);
        if next_b != b'>' && next_b != b' ' && next_b != b'/' && next_b != b'\t' && next_b != b'\n'
        {
            pos = after_name;
            continue;
        }
        let Some(tag_end_rel) = xml[after_name..].find('>') else {
            break;
        };
        let content_start = after_name + tag_end_rel + 1;
        // Self-closing block tag?
        if xml.as_bytes().get(content_start - 2) == Some(&b'/') {
            pos = content_start;
            continue;
        }
        let Some(bend_rel) = xml[content_start..].find(block_close) else {
            break;
        };
        let block_body = &xml[content_start..content_start + bend_rel];
        buf.clear();
        let mut tpos = 0;
        while let Some(tstart_rel) = block_body[tpos..].find(text_open) {
            let tstart = tpos + tstart_rel;
            let t_after = tstart + text_open.len();
            let nb = block_body.as_bytes().get(t_after).copied().unwrap_or(0);
            if nb != b'>' && nb != b' ' && nb != b'/' {
                tpos = t_after;
                continue;
            }
            let Some(gt_rel) = block_body[t_after..].find('>') else {
                break;
            };
            let inner_start = t_after + gt_rel + 1;
            if block_body.as_bytes().get(inner_start - 2) == Some(&b'/') {
                tpos = inner_start;
                continue;
            }
            let Some(tend_rel) = block_body[inner_start..].find(text_close) else {
                break;
            };
            unescape_xml_into(&block_body[inner_start..inner_start + tend_rel], &mut buf);
            tpos = inner_start + tend_rel + text_close.len();
        }
        push_unit(out, &buf);
        pos = content_start + bend_rel + block_close.len();
    }
}

fn extract_docx(zip_bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut entries = parse_zip_directory(zip_bytes)?;
    entries.sort_by(|a, b| a.name.cmp(b.name));
    let mut out = Vec::new();
    for e in &entries {
        if e.name == "word/document.xml"
            || (e.name.starts_with("word/header") && e.name.ends_with(".xml"))
            || (e.name.starts_with("word/footer") && e.name.ends_with(".xml"))
            || e.name == "word/footnotes.xml"
            || e.name == "word/endnotes.xml"
        {
            if let Ok(raw) = read_zip_entry(zip_bytes, e) {
                if let Ok(xml) = std::str::from_utf8(&raw) {
                    extract_xml_paragraphs(xml, "<w:p", "</w:p>", "<w:t", "</w:t>", &mut out);
                }
            }
        }
    }
    Ok(out)
}

fn extract_pptx(zip_bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut entries = parse_zip_directory(zip_bytes)?;
    entries.sort_by(|a, b| a.name.cmp(b.name));
    let mut out = Vec::new();
    for e in &entries {
        if (e.name.starts_with("ppt/slides/slide") && e.name.ends_with(".xml"))
            || (e.name.starts_with("ppt/notesSlides/notesSlide") && e.name.ends_with(".xml"))
        {
            if let Ok(raw) = read_zip_entry(zip_bytes, e) {
                if let Ok(xml) = std::str::from_utf8(&raw) {
                    extract_xml_paragraphs(xml, "<a:p", "</a:p>", "<a:t", "</a:t>", &mut out);
                }
            }
        }
    }
    Ok(out)
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut strings = Vec::new();
    let mut pos = 0;
    let mut buf = String::new();
    while let Some(s_rel) = xml[pos..].find("<si") {
        let s_start = pos + s_rel + 3;
        let Some(gt_rel) = xml[s_start..].find('>') else {
            break;
        };
        let inner = s_start + gt_rel + 1;
        let Some(end_rel) = xml[inner..].find("</si>") else {
            break;
        };
        let body = &xml[inner..inner + end_rel];
        buf.clear();
        let mut tpos = 0;
        while let Some(t_rel) = body[tpos..].find("<t") {
            let t_after = tpos + t_rel + 2;
            let nb = body.as_bytes().get(t_after).copied().unwrap_or(0);
            if nb != b'>' && nb != b' ' && nb != b'/' {
                tpos = t_after;
                continue;
            }
            let Some(tgt) = body[t_after..].find('>') else {
                break;
            };
            let t_inner = t_after + tgt + 1;
            if body.as_bytes().get(t_inner - 2) == Some(&b'/') {
                tpos = t_inner;
                continue;
            }
            let Some(tend) = body[t_inner..].find("</t>") else {
                break;
            };
            unescape_xml_into(&body[t_inner..t_inner + tend], &mut buf);
            tpos = t_inner + tend + 4;
        }
        strings.push(buf.clone());
        pos = inner + end_rel + 5;
    }
    strings
}

fn extract_tag_inner<'a>(body: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = body.find(open)?;
    let after = start + open.len();
    let gt = body[after..].find('>')?;
    let inner = after + gt + 1;
    let end = body[inner..].find(close)?;
    Some(&body[inner..inner + end])
}

fn extract_xlsx(zip_bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut entries = parse_zip_directory(zip_bytes)?;
    entries.sort_by(|a, b| a.name.cmp(b.name));
    let mut shared_strings = Vec::new();
    for e in &entries {
        if e.name == "xl/sharedStrings.xml" {
            if let Ok(raw) = read_zip_entry(zip_bytes, e) {
                if let Ok(xml) = std::str::from_utf8(&raw) {
                    shared_strings = parse_xlsx_shared_strings(xml);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut cell_buf = String::with_capacity(128);
    for e in &entries {
        if e.name.starts_with("xl/worksheets/sheet") && e.name.ends_with(".xml") {
            let Ok(raw) = read_zip_entry(zip_bytes, e) else {
                continue;
            };
            let Ok(xml) = std::str::from_utf8(&raw) else {
                continue;
            };
            let mut pos = 0;
            while let Some(c_rel) = xml[pos..].find("<c") {
                let c_after = pos + c_rel + 2;
                let nb = xml.as_bytes().get(c_after).copied().unwrap_or(0);
                if nb != b'>' && nb != b' ' && nb != b'/' {
                    pos = c_after;
                    continue;
                }
                let Some(gt_rel) = xml[c_after..].find('>') else {
                    break;
                };
                let attr_str = &xml[c_after..c_after + gt_rel];
                let inner_start = c_after + gt_rel + 1;
                if xml.as_bytes().get(inner_start - 2) == Some(&b'/') {
                    pos = inner_start;
                    continue;
                }
                let Some(end_rel) = xml[inner_start..].find("</c>") else {
                    break;
                };
                let body = &xml[inner_start..inner_start + end_rel];
                let is_shared = attr_str.contains("t=\"s\"") || attr_str.contains("t='s'");
                cell_buf.clear();

                if let Some(formula) = extract_tag_inner(body, "<f", "</f>") {
                    cell_buf.push('=');
                    unescape_xml_into(formula, &mut cell_buf);
                }
                if let Some(val) = extract_tag_inner(body, "<v", "</v>") {
                    if !cell_buf.is_empty() {
                        cell_buf.push(' ');
                    }
                    if is_shared {
                        if let Ok(idx) = val.trim().parse::<usize>() {
                            if let Some(s) = shared_strings.get(idx) {
                                cell_buf.push_str(s);
                            }
                        }
                    } else {
                        unescape_xml_into(val, &mut cell_buf);
                    }
                } else if let Some(inline_t) = extract_tag_inner(body, "<t", "</t>") {
                    if !cell_buf.is_empty() {
                        cell_buf.push(' ');
                    }
                    unescape_xml_into(inline_t, &mut cell_buf);
                }
                push_unit(&mut out, &cell_buf);
                pos = inner_start + end_rel + 4;
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Dual-Engine PDF Extractor (Fast In-Process + Automatic pdftotext Fallback)
// ---------------------------------------------------------------------------

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_pdf_text_stream(stream: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    let mut line = String::new();
    while i < stream.len() {
        // Look for literal strings `(...)` inside text blocks
        if stream[i] == b'(' {
            i += 1;
            let mut depth = 1_u32;
            let mut raw = Vec::new();
            while i < stream.len() && depth > 0 {
                let b = stream[i];
                if b == b'\\' && i + 1 < stream.len() {
                    i += 1;
                    match stream[i] {
                        b'n' => raw.push(b' '),
                        b'r' => raw.push(b' '),
                        b't' => raw.push(b' '),
                        b'(' => raw.push(b'('),
                        b')' => raw.push(b')'),
                        b'\\' => raw.push(b'\\'),
                        c if (b'0'..=b'7').contains(&c) => {
                            let mut oct = (c - b'0') as u32;
                            for _ in 0..2 {
                                if i + 1 < stream.len()
                                    && (b'0'..=b'7').contains(&stream[i + 1])
                                {
                                    i += 1;
                                    oct = (oct << 3) | ((stream[i] - b'0') as u32);
                                }
                            }
                            raw.push(oct as u8);
                        }
                        other => raw.push(other),
                    }
                    i += 1;
                } else if b == b'(' {
                    depth += 1;
                    raw.push(b);
                    i += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth > 0 {
                        raw.push(b);
                    }
                    i += 1;
                } else {
                    raw.push(b);
                    i += 1;
                }
            }
            // Check if followed shortly by Tj / TJ / ' / "
            let lookahead_end = (i + 16).min(stream.len());
            let tail = &stream[i..lookahead_end];
            if find_bytes(tail, b"Tj").is_some()
                || find_bytes(tail, b"TJ").is_some()
                || tail.contains(&b']')
                || tail.contains(&b'\'')
            {
                if raw.starts_with(&[0xFE, 0xFF]) && raw.len() >= 4 {
                    let u16s: Vec<u16> = raw[2..]
                        .chunks_exact(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    if let Ok(s) = String::from_utf16(&u16s) {
                        line.push_str(&s);
                    }
                } else if let Ok(s) = std::str::from_utf8(&raw) {
                    line.push_str(s);
                } else {
                    for &b in &raw {
                        if b.is_ascii_graphic() || b == b' ' {
                            line.push(b as char);
                        }
                    }
                }
            }
            continue;
        }
        // Flush logical unit on `ET` or `T*` or `Td`/`TD`
        if i + 2 <= stream.len()
            && (&stream[i..i + 2] == b"ET" || &stream[i..i + 2] == b"T*")
            && !line.is_empty()
        {
            push_unit(out, &line);
            line.clear();
            i += 2;
            continue;
        }
        i += 1;
    }
    if !line.is_empty() {
        push_unit(out, &line);
    }
}

fn extract_pdf_in_process(data: &[u8]) -> Option<Vec<u8>> {
    // If PDF contains ToUnicode CMap or encrypted dictionary, defer to pdftotext for full fidelity
    if find_bytes(data, b"/ToUnicode").is_some() || find_bytes(data, b"/Encrypt").is_some() {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(s_rel) = find_bytes(&data[pos..], b"stream") {
        let s_pos = pos + s_rel;
        let dict_start = s_pos.saturating_sub(512);
        let dict = &data[dict_start..s_pos];
        let is_flate = find_bytes(dict, b"/FlateDecode").is_some();
        let mut payload_start = s_pos + 6;
        if payload_start < data.len() && data[payload_start] == b'\r' {
            payload_start += 1;
        }
        if payload_start < data.len() && data[payload_start] == b'\n' {
            payload_start += 1;
        }
        let Some(end_rel) = find_bytes(&data[payload_start..], b"endstream") else {
            break;
        };
        let payload = &data[payload_start..payload_start + end_rel];
        if is_flate {
            if let Ok(decompressed) = inflate_zlib(payload) {
                parse_pdf_text_stream(&decompressed, &mut out);
            }
        } else {
            parse_pdf_text_stream(payload, &mut out);
        }
        pos = payload_start + end_rel + 9;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn extract_pdf(path: &Path) -> io::Result<Vec<u8>> {
    let mapped = MmapView::open(path)?;
    if let Some(fast) = extract_pdf_in_process(mapped.as_slice()) {
        return Ok(fast);
    }
    // Fallback to Poppler `pdftotext` for CMap/CIDFont/complex PDFs
    let cfg = ExtractorConfig::discover();
    let output = Command::new(&cfg.pdftotext)
        .arg("-enc")
        .arg("UTF-8")
        .arg("-nopgbrk")
        .arg(path)
        .arg("-")
        .output()?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out = Vec::with_capacity(text.len());
    for line in text.lines() {
        push_unit(&mut out, line);
    }
    Ok(out)
}
