use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use calamine::{Data, Reader as _, open_workbook_auto_from_rs};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;
use zip::ZipArchive;

use crate::chunker::pdf::chunk_pdf;
use crate::chunker::text::{chunk_named_sections, chunk_plain_text, strip_html_to_text};
use crate::chunker::{ChunkOutcome, ChunkerConfig, SkipReason, TempDirGuard};
use crate::config::find_in_path;
use crate::types::FileKind;

const SOFFICE_TIMEOUT_SECS: u64 = 60;
const MAX_ZIP_XML_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IWORK_PDF_BYTES: u64 = 64 * 1024 * 1024;

/// Extracts and chunks rich office, presentation, spreadsheet, ebook, and RTF documents.
pub fn chunk_doc(path: &Path, ext: &str, cfg: &ChunkerConfig) -> ChunkOutcome {
    if cfg.visual_docs
        && !cfg.model.starts_with("gemini-embedding-001")
        && matches!(
            ext,
            "pptx"
                | "pptm"
                | "ppsx"
                | "potx"
                | "ppt"
                | "pps"
                | "pot"
                | "odp"
                | "otp"
                | "docx"
                | "doc"
                | "odt"
        )
        && let Some(pdf_bytes) = convert_with_soffice(path, "pdf")
    {
        return chunk_pdf(
            &pdf_bytes,
            &cfg.model,
            cfg.dimensions,
            cfg.pdf_pages_per_chunk,
        );
    }

    match ext {
        "pptx" | "pptm" | "ppsx" | "potx" => read_and(path, |b| chunk_pptx_bytes(b, cfg)),
        "docx" | "docm" | "dotx" => read_and(path, |b| chunk_docx_bytes(b, cfg)),
        "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "ots" | "xla" | "xlam" => {
            read_and(path, |b| chunk_spreadsheet_bytes(b, cfg))
        }
        "odt" | "ott" => read_and(path, |b| chunk_odt_bytes(b, cfg)),
        "odp" | "otp" => read_and(path, |b| chunk_odp_bytes(b, cfg)),
        "rtf" => read_and(path, |b| chunk_rtf_bytes(b, cfg)),
        "epub" => read_and(path, |b| chunk_epub_bytes(b, cfg)),
        "fb2" => read_and(path, |b| chunk_fb2_bytes(b, cfg)),
        "ppt" | "pps" | "pot" => chunk_legacy_ppt(path, cfg),
        "doc" | "dot" => chunk_legacy_doc(path, cfg),
        "pages" | "key" | "numbers" => read_and(path, |b| chunk_iwork_bytes(b, cfg)),
        _ => ChunkOutcome::Skipped(SkipReason::ParseError(format!(
            "unsupported document extension `.{ext}`"
        ))),
    }
}

fn read_and<F>(path: &Path, f: F) -> ChunkOutcome
where
    F: FnOnce(&[u8]) -> ChunkOutcome,
{
    match fs::read(path) {
        Ok(bytes) if bytes.is_empty() => ChunkOutcome::Skipped(SkipReason::Empty),
        Ok(bytes) => f(&bytes),
        Err(e) => ChunkOutcome::Skipped(SkipReason::ParseError(format!("read failed: {e}"))),
    }
}

/// Extracts slides (numerically ordered) + speaker notes from OOXML PowerPoint bytes.
pub fn chunk_pptx_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!("invalid pptx: {e}")));
        }
    };

    let mut slide_entries: Vec<(u32, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i)
            && let Ok(name_cow) = entry.name()
        {
            let name = name_cow.into_owned();
            if let Some(num) = parse_numbered_xml(&name, "ppt/slides/slide", ".xml") {
                slide_entries.push((num, name));
            }
        }
    }
    slide_entries.sort_by_key(|(n, _)| *n);

    if slide_entries.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let mut sections: Vec<(String, String)> = Vec::new();
    for (num, slide_path) in slide_entries {
        let slide_xml = read_zip_string(&mut archive, &slide_path).unwrap_or_default();
        let mut text = extract_ooxml_drawing_text(&slide_xml);

        let notes_path = format!("ppt/notesSlides/notesSlide{num}.xml");
        if let Some(notes_xml) = read_zip_string(&mut archive, &notes_path) {
            let notes_text = extract_ooxml_drawing_text(&notes_xml);
            if !notes_text.trim().is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\nNotes:\n");
                }
                text.push_str(notes_text.trim());
            }
        }

        if !text.trim().is_empty() {
            sections.push((format!("slide {num}"), text));
        }
    }

    chunk_named_sections(FileKind::Doc, &sections, &cfg.model, cfg.dimensions)
}

/// Extracts paragraphs, headers/footers, footnotes, and table cells from OOXML Word bytes.
pub fn chunk_docx_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!("invalid docx: {e}")));
        }
    };

    let mut parts = Vec::new();
    if let Some(doc_xml) = read_zip_string(&mut archive, "word/document.xml") {
        let main = extract_docx_xml_text(&doc_xml);
        if !main.trim().is_empty() {
            parts.push(main);
        }
    }

    let mut extra_names: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i)
            && let Ok(name_cow) = entry.name()
        {
            let name = name_cow.into_owned();
            if name == "word/footnotes.xml"
                || name == "word/endnotes.xml"
                || (name.starts_with("word/header") && name.ends_with(".xml"))
                || (name.starts_with("word/footer") && name.ends_with(".xml"))
            {
                extra_names.push(name);
            }
        }
    }
    extra_names.sort();
    for name in extra_names {
        if let Some(xml) = read_zip_string(&mut archive, &name) {
            let txt = extract_docx_xml_text(&xml);
            if !txt.trim().is_empty() {
                parts.push(txt);
            }
        }
    }

    let combined = parts.join("\n\n");
    chunk_plain_text(FileKind::Doc, &combined, &cfg.model, cfg.dimensions)
}

/// Extracts all sheets and non-empty rows from `.xlsx`, `.xlsm`, `.xlsb`, `.xls`, and `.ods`.
pub fn chunk_spreadsheet_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut workbook = match open_workbook_auto_from_rs(Cursor::new(bytes)) {
        Ok(w) => w,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                "invalid spreadsheet: {e}"
            )));
        }
    };

    let sheet_names = workbook.sheet_names();
    let mut sections: Vec<(String, String)> = Vec::new();

    for name in sheet_names {
        let Ok(range) = workbook.worksheet_range(&name) else {
            continue;
        };
        let mut row_lines: Vec<(usize, String)> = Vec::new();
        for (idx, row) in range.rows().enumerate() {
            let cells: Vec<String> = row
                .iter()
                .map(|c| match c {
                    Data::Empty => String::new(),
                    other => other.to_string().trim().to_string(),
                })
                .collect();
            if cells.iter().all(|s| s.is_empty()) {
                continue;
            }
            // Trim trailing empty cells
            let last_non_empty = cells.iter().rposition(|s| !s.is_empty()).unwrap_or(0);
            let line = cells[..=last_non_empty].join(" | ");
            row_lines.push((idx + 1, line));
        }

        if row_lines.is_empty() {
            continue;
        }

        // Group rows into ~2000-char sections with sheet + row-range locators
        let mut cur = format!("# Sheet: {name}");
        let mut r_start = row_lines[0].0;
        let mut r_end = row_lines[0].0;
        let mut has_rows = false;

        for (r_no, line) in row_lines {
            if has_rows && cur.chars().count() + line.chars().count() + 1 > 2_000 {
                sections.push((format!("{name} R{r_start}-R{r_end}"), cur));
                cur = format!("# Sheet: {name}");
                r_start = r_no;
            }
            cur.push('\n');
            cur.push_str(&line);
            r_end = r_no;
            has_rows = true;
        }
        if has_rows {
            sections.push((format!("{name} R{r_start}-R{r_end}"), cur));
        }
    }

    chunk_named_sections(FileKind::Doc, &sections, &cfg.model, cfg.dimensions)
}

/// Extracts OpenDocument Text (`.odt`/`.ott`) paragraphs from `content.xml`.
pub fn chunk_odt_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!("invalid odt: {e}")));
        }
    };
    let Some(xml) = read_zip_string(&mut archive, "content.xml") else {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    };
    let text = extract_odf_text(&xml);
    chunk_plain_text(FileKind::Doc, &text, &cfg.model, cfg.dimensions)
}

/// Extracts OpenDocument Presentation (`.odp`/`.otp`) slides split by `<draw:page>`.
pub fn chunk_odp_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!("invalid odp: {e}")));
        }
    };
    let Some(xml) = read_zip_string(&mut archive, "content.xml") else {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    };
    let slides = extract_odp_slides(&xml);
    if slides.is_empty() {
        let fallback = extract_odf_text(&xml);
        return chunk_plain_text(FileKind::Doc, &fallback, &cfg.model, cfg.dimensions);
    }
    chunk_named_sections(FileKind::Doc, &slides, &cfg.model, cfg.dimensions)
}

/// Extracts readable text from Rich Text Format (`.rtf`) in pure Rust.
pub fn chunk_rtf_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let text = parse_rtf_to_text(bytes);
    chunk_plain_text(FileKind::Doc, &text, &cfg.model, cfg.dimensions)
}

/// Extracts chapters in spine reading order from `.epub` archives in pure Rust.
pub fn chunk_epub_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!("invalid epub: {e}")));
        }
    };

    let spine_paths = resolve_epub_spine(&mut archive);
    let chapter_paths: Vec<String> = if !spine_paths.is_empty() {
        spine_paths
    } else {
        let mut fallback = Vec::new();
        for i in 0..archive.len() {
            if let Ok(entry) = archive.by_index(i)
                && let Ok(name_cow) = entry.name()
            {
                let name = name_cow.into_owned();
                let low = name.to_ascii_lowercase();
                if low.ends_with(".xhtml") || low.ends_with(".html") || low.ends_with(".htm") {
                    fallback.push(name);
                }
            }
        }
        fallback.sort();
        fallback
    };

    let mut sections = Vec::new();
    for (idx, path) in chapter_paths.into_iter().enumerate() {
        if let Some(html) = read_zip_string(&mut archive, &path) {
            let txt = strip_html_to_text(&html);
            if !txt.trim().is_empty() {
                sections.push((format!("ch {}", idx + 1), txt));
            }
        }
    }

    chunk_named_sections(FileKind::Doc, &sections, &cfg.model, cfg.dimensions)
}

/// Extracts FictionBook (`.fb2`) text while skipping `<binary>` base64 cover blocks.
pub fn chunk_fb2_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let xml = String::from_utf8_lossy(bytes);
    let mut reader = XmlReader::from_str(&xml);
    let mut out = String::new();
    let mut in_binary = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                if name.as_ref() == "binary" {
                    in_binary = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                if name.as_ref() == "binary" {
                    in_binary = false;
                } else if !in_binary
                    && matches!(
                        name.as_ref(),
                        "p" | "v" | "subtitle" | "title" | "section" | "annotation"
                    )
                    && !out.ends_with('\n')
                {
                    out.push('\n');
                }
            }
            Ok(Event::Text(e)) if !in_binary => {
                if let Some(txt) = decode_xml_text(&e) {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    chunk_plain_text(FileKind::Doc, &out, &cfg.model, cfg.dimensions)
}

/// Handles legacy binary PowerPoint (`.ppt`, `.pps`, `.pot`): LibreOffice if available, else pure-Rust CFB.
fn chunk_legacy_ppt(path: &Path, cfg: &ChunkerConfig) -> ChunkOutcome {
    if let Some(pptx_bytes) = convert_with_soffice(path, "pptx") {
        let res = chunk_pptx_bytes(&pptx_bytes, cfg);
        if matches!(res, ChunkOutcome::Chunks { .. }) {
            return res;
        }
    }
    read_and(path, |b| chunk_legacy_ppt_cfb_bytes(b, cfg))
}

/// Pure-Rust OLE2 CFB extractor for MS-PPT `PowerPoint Document` stream (`TextCharsAtom` / `TextBytesAtom`).
pub fn chunk_legacy_ppt_cfb_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    let mut comp = match cfb::CompoundFile::open(Cursor::new(bytes)) {
        Ok(c) => c,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                "invalid legacy ppt container: {e}"
            )));
        }
    };

    let mut stream_bytes = Vec::new();
    let stream_res = comp
        .open_stream("/PowerPoint Document")
        .or_else(|_| comp.open_stream("PowerPoint Document"));
    let Ok(mut stream) = stream_res else {
        return ChunkOutcome::Skipped(SkipReason::ParseError(
            "missing PowerPoint Document stream in .ppt".to_string(),
        ));
    };
    if let Err(e) = stream.read_to_end(&mut stream_bytes) {
        return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
            "failed reading PowerPoint Document stream: {e}"
        )));
    }

    let extracted = extract_ppt_records_text(&stream_bytes);
    chunk_plain_text(FileKind::Doc, &extracted, &cfg.model, cfg.dimensions)
}

fn extract_ppt_records_text(data: &[u8]) -> String {
    let mut texts = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let ver_inst = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let rec_type = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let rec_len =
            u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize;
        pos += 8;

        // Version 0x0F marks a container record whose payload holds nested child records.
        if (ver_inst & 0x000F) == 0x000F {
            continue;
        }

        let end = pos.saturating_add(rec_len).min(data.len());
        let payload = &data[pos..end];
        match rec_type {
            // TextCharsAtom (UTF-16LE)
            0x0FA0 => {
                let (decoded, _, _) = encoding_rs::UTF_16LE.decode(payload);
                let cleaned = decoded.replace('\r', "\n");
                if !cleaned.trim().is_empty() {
                    texts.push(cleaned.trim().to_string());
                }
            }
            // TextBytesAtom (Windows-1252)
            0x0FA8 => {
                let (decoded, _, _) = encoding_rs::WINDOWS_1252.decode(payload);
                let cleaned = decoded.replace('\r', "\n");
                if !cleaned.trim().is_empty() {
                    texts.push(cleaned.trim().to_string());
                }
            }
            _ => {}
        }
        pos = end;
    }
    texts.join("\n\n")
}

/// Handles legacy binary Word (`.doc`, `.dot`): LibreOffice if available, else pure-Rust CFB fallback.
fn chunk_legacy_doc(path: &Path, cfg: &ChunkerConfig) -> ChunkOutcome {
    if let Some(docx_bytes) = convert_with_soffice(path, "docx") {
        let res = chunk_docx_bytes(&docx_bytes, cfg);
        if matches!(res, ChunkOutcome::Chunks { .. }) {
            return res;
        }
    }
    read_and(path, |b| {
        let mut comp = match cfb::CompoundFile::open(Cursor::new(b)) {
            Ok(c) => c,
            Err(e) => {
                return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                    "invalid legacy doc container (install LibreOffice `soffice` for full support): {e}"
                )));
            }
        };
        let stream_res = comp
            .open_stream("/WordDocument")
            .or_else(|_| comp.open_stream("WordDocument"));
        let Ok(mut stream) = stream_res else {
            return ChunkOutcome::Skipped(SkipReason::ParseError(
                "missing WordDocument stream in .doc".to_string(),
            ));
        };
        let mut buf = Vec::new();
        if stream.read_to_end(&mut buf).is_err() {
            return ChunkOutcome::Skipped(SkipReason::ParseError(
                "failed reading WordDocument stream".to_string(),
            ));
        }
        let extracted = extract_printable_runs(&buf);
        chunk_plain_text(FileKind::Doc, &extracted, &cfg.model, cfg.dimensions)
    })
}

fn chunk_iwork_bytes(bytes: &[u8], cfg: &ChunkerConfig) -> ChunkOutcome {
    if let Ok(mut archive) = ZipArchive::new(Cursor::new(bytes)) {
        for candidate in ["QuickLook/Preview.pdf", "preview.pdf"] {
            if let Ok(entry) = archive.by_name(candidate) {
                let mut pdf_bytes = Vec::new();
                if entry
                    .take(MAX_IWORK_PDF_BYTES + 1)
                    .read_to_end(&mut pdf_bytes)
                    .is_ok()
                    && !pdf_bytes.is_empty()
                    && (pdf_bytes.len() as u64) <= MAX_IWORK_PDF_BYTES
                {
                    if cfg.model.starts_with("gemini-embedding-001") {
                        return ChunkOutcome::Skipped(SkipReason::UnsupportedModel(
                            "iWork PDF preview requires gemini-embedding-2".to_string(),
                        ));
                    }
                    return chunk_pdf(
                        &pdf_bytes,
                        &cfg.model,
                        cfg.dimensions,
                        cfg.pdf_pages_per_chunk,
                    );
                }
            }
        }
    }
    ChunkOutcome::Skipped(SkipReason::ParseError(
        "Apple iWork file without embedded QuickLook/Preview.pdf".to_string(),
    ))
}

fn convert_with_soffice(path: &Path, target_ext: &str) -> Option<Vec<u8>> {
    let soffice = find_in_path("soffice")?;
    let tmp = TempDirGuard::new("gemseek-lo").ok()?;
    let profile_dir = tmp.path().join("profile");
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&profile_dir).ok()?;
    fs::create_dir_all(&out_dir).ok()?;

    let user_install = format!("-env:UserInstallation=file://{}", profile_dir.display());
    let mut child = Command::new(soffice)
        .arg("--headless")
        .arg("--norestore")
        .arg(&user_install)
        .arg("--convert-to")
        .arg(target_ext)
        .arg("--outdir")
        .arg(&out_dir)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let start = Instant::now();
    let timeout = Duration::from_secs(SOFFICE_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }

    let suffix = format!(".{target_ext}");
    let entries = fs::read_dir(&out_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(&suffix))
        {
            return fs::read(p).ok();
        }
    }
    None
}

fn read_zip_string(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Option<String> {
    let entry = archive.by_name(name).ok()?;
    let mut out = String::new();
    entry
        .take(MAX_ZIP_XML_BYTES + 1)
        .read_to_string(&mut out)
        .ok()?;
    if out.len() as u64 > MAX_ZIP_XML_BYTES {
        return None;
    }
    Some(out)
}

fn parse_numbered_xml(name: &str, prefix: &str, suffix: &str) -> Option<u32> {
    let mid = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    mid.parse::<u32>().ok()
}

fn decode_xml_text(e: &quick_xml::events::BytesText<'_>) -> Option<String> {
    let raw = e.as_ref();
    Some(
        quick_xml::escape::unescape(raw)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw.to_string()),
    )
}

fn extract_ooxml_drawing_text(xml: &str) -> String {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::new();
    let mut in_t = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == "t" {
                    in_t = true;
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "t" => in_t = false,
                "p" if !out.ends_with('\n') => out.push('\n'),
                "tc" => out.push('\t'),
                _ => {}
            },
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "br" {
                    out.push('\n');
                }
            }
            Ok(Event::Text(e)) if in_t => {
                if let Some(txt) = decode_xml_text(&e) {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    clean_paragraph_lines(&out)
}

fn extract_docx_xml_text(xml: &str) -> String {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::new();
    let mut in_t = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == "t" {
                    in_t = true;
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "t" => in_t = false,
                "p" | "tr" if !out.ends_with('\n') => out.push('\n'),
                "tc" => out.push('\t'),
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "tab" => out.push('\t'),
                "br" | "cr" => out.push('\n'),
                _ => {}
            },
            Ok(Event::Text(e)) if in_t => {
                if let Some(txt) = decode_xml_text(&e) {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    clean_paragraph_lines(&out)
}

fn extract_odf_text(xml: &str) -> String {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::new();
    let mut in_text_container = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if matches!(e.local_name().as_ref(), "p" | "h") {
                    in_text_container += 1;
                }
            }
            Ok(Event::End(e)) => {
                if matches!(e.local_name().as_ref(), "p" | "h") {
                    in_text_container = in_text_container.saturating_sub(1);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
            Ok(Event::Empty(e)) if in_text_container > 0 => match e.local_name().as_ref() {
                "tab" => out.push('\t'),
                "line-break" => out.push('\n'),
                "s" => out.push(' '),
                _ => {}
            },
            Ok(Event::Text(e)) if in_text_container > 0 => {
                if let Some(txt) = decode_xml_text(&e) {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    clean_paragraph_lines(&out)
}

fn extract_odp_slides(xml: &str) -> Vec<(String, String)> {
    let mut reader = XmlReader::from_str(xml);
    let mut slides = Vec::new();
    let mut in_page = false;
    let mut page_num = 0usize;
    let mut in_text = 0usize;
    let mut cur = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "page" => {
                    in_page = true;
                    page_num += 1;
                    cur.clear();
                }
                "p" | "h" if in_page => in_text += 1,
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "page" if in_page => {
                    in_page = false;
                    let cleaned = clean_paragraph_lines(&cur);
                    if !cleaned.is_empty() {
                        slides.push((format!("slide {page_num}"), cleaned));
                    }
                    cur.clear();
                }
                "p" | "h" if in_page => {
                    in_text = in_text.saturating_sub(1);
                    if !cur.ends_with('\n') {
                        cur.push('\n');
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(e)) if in_page && in_text > 0 => match e.local_name().as_ref() {
                "tab" => cur.push('\t'),
                "line-break" => cur.push('\n'),
                "s" => cur.push(' '),
                _ => {}
            },
            Ok(Event::Text(e)) if in_page && in_text > 0 => {
                if let Some(txt) = decode_xml_text(&e) {
                    cur.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    slides
}

fn resolve_epub_spine(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Vec<String> {
    let Some(container_xml) = read_zip_string(archive, "META-INF/container.xml") else {
        return Vec::new();
    };
    let Some(opf_path) = find_attr_in_xml(&container_xml, "rootfile", "full-path") else {
        return Vec::new();
    };
    let Some(opf_xml) = read_zip_string(archive, &opf_path) else {
        return Vec::new();
    };

    let base_dir = opf_path
        .rsplit_once('/')
        .map(|(dir, _)| format!("{dir}/"))
        .unwrap_or_default();

    let mut manifest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut spine_ids: Vec<String> = Vec::new();
    let mut reader = XmlReader::from_str(&opf_xml);

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name();
                if name.as_ref() == "item" {
                    let mut id = None;
                    let mut href = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.local_name().as_ref() {
                            "id" => id = Some(attr.value.into_owned()),
                            "href" => href = Some(attr.value.into_owned()),
                            _ => {}
                        }
                    }
                    if let (Some(i), Some(h)) = (id, href) {
                        manifest.insert(i, format!("{base_dir}{h}"));
                    }
                } else if name.as_ref() == "itemref" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == "idref" {
                            spine_ids.push(attr.value.into_owned());
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    spine_ids
        .into_iter()
        .filter_map(|id| manifest.get(&id).cloned())
        .collect()
}

fn find_attr_in_xml(xml: &str, tag: &str, attr_name: &str) -> Option<String> {
    let mut reader = XmlReader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == tag {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == attr_name {
                            return Some(attr.value.into_owned());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// Pure-Rust RTF parser stripping metadata/font/image destinations and decoding escapes.
fn parse_rtf_to_text(bytes: &[u8]) -> String {
    const SKIP_DESTINATIONS: &[&str] = &[
        "fonttbl",
        "colortbl",
        "stylesheet",
        "info",
        "pict",
        "object",
        "fldinst",
        "header",
        "footer",
        "headerl",
        "headerr",
        "headerf",
        "footerl",
        "footerr",
        "footerf",
        "listtable",
        "listoverridetable",
        "revtbl",
        "rsidtbl",
        "generator",
        "xmlnstbl",
    ];

    struct GroupState {
        skip: bool,
        uc_skip: usize,
    }

    let mut stack: Vec<GroupState> = vec![GroupState {
        skip: false,
        uc_skip: 1,
    }];
    let mut out = String::new();
    let mut i = 0usize;
    let mut pending_skip_chars = 0usize;
    let mut just_opened_brace = false;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'{' => {
                let top = stack.last().unwrap();
                stack.push(GroupState {
                    skip: top.skip,
                    uc_skip: top.uc_skip,
                });
                just_opened_brace = true;
                i += 1;
            }
            b'}' => {
                if stack.len() > 1 {
                    stack.pop();
                }
                just_opened_brace = false;
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let next = bytes[i];
                if next == b'*' && just_opened_brace {
                    if let Some(top) = stack.last_mut() {
                        top.skip = true;
                    }
                    just_opened_brace = false;
                    i += 1;
                    continue;
                }
                just_opened_brace = false;
                match next {
                    b'\\' | b'{' | b'}' => {
                        if pending_skip_chars > 0 {
                            pending_skip_chars -= 1;
                        } else if !stack.last().unwrap().skip {
                            out.push(next as char);
                        }
                        i += 1;
                    }
                    b'~' => {
                        if !stack.last().unwrap().skip {
                            out.push(' ');
                        }
                        i += 1;
                    }
                    b'_' => {
                        if !stack.last().unwrap().skip {
                            out.push('-');
                        }
                        i += 1;
                    }
                    b'\n' | b'\r' => {
                        if !stack.last().unwrap().skip {
                            out.push('\n');
                        }
                        i += 1;
                    }
                    b'\'' => {
                        if i + 2 < bytes.len()
                            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                            && let Ok(val) = u8::from_str_radix(hex, 16)
                        {
                            if pending_skip_chars > 0 {
                                pending_skip_chars -= 1;
                            } else if !stack.last().unwrap().skip {
                                let byte = [val];
                                let (decoded, _, _) = encoding_rs::WINDOWS_1252.decode(&byte);
                                out.push_str(&decoded);
                            }
                            i += 3;
                        } else {
                            i += 1;
                        }
                    }
                    c if c.is_ascii_alphabetic() => {
                        let word_start = i;
                        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = std::str::from_utf8(&bytes[word_start..i]).unwrap_or_default();
                        let num_start = i;
                        if i < bytes.len() && bytes[i] == b'-' {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        let param: Option<i32> = if i > num_start {
                            std::str::from_utf8(&bytes[num_start..i])
                                .ok()
                                .and_then(|s| s.parse().ok())
                        } else {
                            None
                        };
                        if i < bytes.len() && bytes[i] == b' ' {
                            i += 1;
                        }

                        if SKIP_DESTINATIONS.contains(&word) {
                            if let Some(top) = stack.last_mut() {
                                top.skip = true;
                            }
                            continue;
                        }

                        let state = stack.last_mut().unwrap();
                        if state.skip {
                            continue;
                        }
                        match word {
                            "par" | "line" => out.push('\n'),
                            "tab" => out.push('\t'),
                            "uc" => {
                                if let Some(n) = param {
                                    state.uc_skip = n.max(0) as usize;
                                }
                            }
                            "u" => {
                                if let Some(n) = param {
                                    let cp = if n < 0 { (n + 65536) as u32 } else { n as u32 };
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                    pending_skip_chars = state.uc_skip;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            b'\r' | b'\n' => {
                i += 1;
            }
            _ => {
                just_opened_brace = false;
                if pending_skip_chars > 0 {
                    pending_skip_chars -= 1;
                } else if !stack.last().unwrap().skip {
                    out.push(b as char);
                }
                i += 1;
            }
        }
    }

    clean_paragraph_lines(&out)
}

fn extract_printable_runs(bytes: &[u8]) -> String {
    let mut runs = Vec::new();
    let mut cur = String::new();
    for &b in bytes {
        if (0x20..=0x7E).contains(&b) || b == b'\t' {
            cur.push(b as char);
        } else {
            if cur.trim().len() >= 12 {
                runs.push(cur.trim().to_string());
            }
            cur.clear();
        }
    }
    if cur.trim().len() >= 12 {
        runs.push(cur.trim().to_string());
    }
    runs.join("\n")
}

fn clean_paragraph_lines(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            for (name, data) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn extracts_pptx_slides_in_numeric_order_with_notes() {
        let s1 = br#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:p><a:r><a:t>Title Slide</a:t></a:r></a:p></p:sld>"#;
        let s2 = br#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:p><a:r><a:t>Second Slide</a:t></a:r></a:p></p:sld>"#;
        let s10 = br#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:p><a:r><a:t>Tenth Slide</a:t></a:r></a:p></p:sld>"#;
        let n1 = br#"<p:notes xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:p><a:r><a:t>Speaker note for intro</a:t></a:r></a:p></p:notes>"#;

        let zip_bytes = make_zip(&[
            ("ppt/slides/slide10.xml", s10),
            ("ppt/slides/slide2.xml", s2),
            ("ppt/slides/slide1.xml", s1),
            ("ppt/notesSlides/notesSlide1.xml", n1),
        ]);

        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);
        let ChunkOutcome::Chunks { chunks, .. } = chunk_pptx_bytes(&zip_bytes, &cfg) else {
            panic!("expected pptx chunks");
        };
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].locator, "slide 1");
        assert!(chunks[0].fts_content.contains("Title Slide"));
        assert!(chunks[0].fts_content.contains("Speaker note for intro"));
        assert_eq!(chunks[1].locator, "slide 2");
        assert_eq!(chunks[2].locator, "slide 10");
    }

    #[test]
    fn extracts_docx_odt_odp_epub_fb2_and_rtf() {
        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);

        let docx = make_zip(&[(
            "word/document.xml",
            br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Executive Summary</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Revenue</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>10M</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
        )]);
        let ChunkOutcome::Chunks { chunks, .. } = chunk_docx_bytes(&docx, &cfg) else {
            panic!("expected docx");
        };
        assert!(chunks[0].fts_content.contains("Executive Summary"));
        assert!(chunks[0].fts_content.contains("Revenue"));

        let odt = make_zip(&[(
            "content.xml",
            br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:text><text:h>Heading</text:h><text:p>Body paragraph</text:p></office:text></office:body></office:document-content>"#,
        )]);
        let ChunkOutcome::Chunks { chunks: odt_c, .. } = chunk_odt_bytes(&odt, &cfg) else {
            panic!("expected odt");
        };
        assert!(odt_c[0].fts_content.contains("Body paragraph"));

        let odp = make_zip(&[(
            "content.xml",
            br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:presentation><draw:page><text:p>First Deck Slide</text:p></draw:page><draw:page><text:p>Second Deck Slide</text:p></draw:page></office:presentation></office:body></office:document-content>"#,
        )]);
        let ChunkOutcome::Chunks { chunks: odp_c, .. } = chunk_odp_bytes(&odp, &cfg) else {
            panic!("expected odp");
        };
        assert_eq!(odp_c.len(), 2);
        assert_eq!(odp_c[1].locator, "slide 2");

        let epub = make_zip(&[
            (
                "META-INF/container.xml",
                br#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#,
            ),
            (
                "OEBPS/content.opf",
                br#"<package><manifest><item id="c1" href="ch1.xhtml"/></manifest><spine><itemref idref="c1"/></spine></package>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                br#"<html><body><h1>Chapter One</h1><p>Deep sea ecosystems.</p></body></html>"#,
            ),
        ]);
        let ChunkOutcome::Chunks { chunks: epub_c, .. } = chunk_epub_bytes(&epub, &cfg) else {
            panic!("expected epub");
        };
        assert_eq!(epub_c[0].locator, "ch 1");
        assert!(epub_c[0].fts_content.contains("Deep sea ecosystems."));

        let fb2 = br#"<FictionBook><body><section><title><p>Novel</p></title><p>Hello world</p></section></body><binary id="cover.jpg">AAAA</binary></FictionBook>"#;
        let ChunkOutcome::Chunks { chunks: fb2_c, .. } = chunk_fb2_bytes(fb2, &cfg) else {
            panic!("expected fb2");
        };
        assert!(fb2_c[0].fts_content.contains("Hello world"));
        assert!(!fb2_c[0].fts_content.contains("AAAA"));

        let rtf = br#"{\rtf1\ansi{\fonttbl{\f0 Arial;}}Caf\'e9\par Em dash \u8212?end}"#;
        let ChunkOutcome::Chunks { chunks: rtf_c, .. } = chunk_rtf_bytes(rtf, &cfg) else {
            panic!("expected rtf");
        };
        assert!(rtf_c[0].fts_content.contains("Café"));
        assert!(rtf_c[0].fts_content.contains("Em dash —end"));
        assert!(!rtf_c[0].fts_content.contains("Arial"));
    }

    #[test]
    fn extracts_legacy_binary_ppt_via_pure_rust_cfb() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut comp = cfb::CompoundFile::create(&mut cursor).unwrap();
            let mut stream = comp.create_stream("/PowerPoint Document").unwrap();

            // TextCharsAtom (0x0FA0) UTF-16LE: "Slide Alpha"
            let utf16: Vec<u8> = "Slide Alpha"
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let mut rec1 = Vec::new();
            rec1.extend_from_slice(&0x0000u16.to_le_bytes());
            rec1.extend_from_slice(&0x0FA0u16.to_le_bytes());
            rec1.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
            rec1.extend_from_slice(&utf16);

            // TextBytesAtom (0x0FA8) Windows-1252: "Legacy Bullet"
            let bytes_txt = b"Legacy Bullet";
            let mut rec2 = Vec::new();
            rec2.extend_from_slice(&0x0000u16.to_le_bytes());
            rec2.extend_from_slice(&0x0FA8u16.to_le_bytes());
            rec2.extend_from_slice(&(bytes_txt.len() as u32).to_le_bytes());
            rec2.extend_from_slice(bytes_txt);

            // Wrap both inside a container record (ver=0x0F)
            let total_len = (rec1.len() + rec2.len()) as u32;
            stream.write_all(&0x000Fu16.to_le_bytes()).unwrap();
            stream.write_all(&0x03EEu16.to_le_bytes()).unwrap();
            stream.write_all(&total_len.to_le_bytes()).unwrap();
            stream.write_all(&rec1).unwrap();
            stream.write_all(&rec2).unwrap();
        }

        let cfg = ChunkerConfig::new("gemini-embedding-2", 768);
        let ChunkOutcome::Chunks { chunks, .. } =
            chunk_legacy_ppt_cfb_bytes(&cursor.into_inner(), &cfg)
        else {
            panic!("expected legacy ppt chunks");
        };
        assert!(chunks[0].fts_content.contains("Slide Alpha"));
        assert!(chunks[0].fts_content.contains("Legacy Bullet"));
    }
}
