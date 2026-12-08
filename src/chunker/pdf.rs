use std::panic::{AssertUnwindSafe, catch_unwind};

use lopdf::Document;

use crate::chunker::{ChunkOutcome, MAX_INLINE_BYTES, SkipReason, compute_chunk_hash};
use crate::config::MAX_PDF_PAGES_PER_CHUNK;
use crate::types::{ChunkDraft, ChunkPayload, FileKind, TokenEstimate};

const MAX_FTS_CHARS: usize = 16_000;

/// Splits a PDF into page-window chunks (default 1 page per chunk, max 6) and extracts best-effort FTS5 text.
pub fn chunk_pdf(
    bytes: &[u8],
    model: &str,
    dimensions: usize,
    pages_per_chunk: usize,
) -> ChunkOutcome {
    if bytes.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let doc = match Document::load_mem(bytes) {
        Ok(d) => d,
        Err(e) => {
            return ChunkOutcome::Skipped(SkipReason::ParseError(format!(
                "invalid PDF document: {e}"
            )));
        }
    };

    if doc.is_encrypted() {
        return ChunkOutcome::Skipped(SkipReason::EncryptedPdf);
    }

    let page_map = doc.get_pages();
    if page_map.is_empty() {
        return ChunkOutcome::Skipped(SkipReason::Empty);
    }

    let page_numbers: Vec<u32> = page_map.keys().copied().collect();
    let window_size = pages_per_chunk.clamp(1, MAX_PDF_PAGES_PER_CHUNK);

    let mut chunks = Vec::new();
    let mut warnings = Vec::new();

    for window in page_numbers.chunks(window_size) {
        let page_start = *window.first().unwrap_or(&1) as usize;
        let page_end = *window.last().unwrap_or(&1) as usize;
        let locator = if page_start == page_end {
            format!("p.{page_start}")
        } else {
            format!("p.{page_start}-{page_end}")
        };

        let pdf_bytes = if page_numbers.len() <= window_size && bytes.len() <= MAX_INLINE_BYTES {
            bytes.to_vec()
        } else {
            let mut sub_doc = doc.clone();
            let to_delete: Vec<u32> = page_numbers
                .iter()
                .copied()
                .filter(|p| !window.contains(p))
                .collect();
            sub_doc.delete_pages(&to_delete);
            sub_doc.prune_objects();
            sub_doc.compress();
            let mut out = Vec::new();
            if let Err(e) = sub_doc.save_to(&mut out) {
                warnings.push(format!("{locator}: failed to serialize split PDF: {e}"));
                continue;
            }
            out
        };

        if pdf_bytes.len() > MAX_INLINE_BYTES {
            warnings.push(format!(
                "{locator}: split PDF ({} bytes) exceeds 14 MB inline cap; skipped",
                pdf_bytes.len()
            ));
            continue;
        }

        let extracted = match catch_unwind(AssertUnwindSafe(|| doc.extract_text(window))) {
            Ok(Ok(txt)) => normalize_fts_text(&txt),
            Ok(Err(_)) | Err(_) => String::new(),
        };

        let fts_content = if extracted.is_empty() {
            format!("pdf {locator}")
        } else {
            extracted
        };

        let visual_tokens = (window.len() as u64) * 258;
        let text_tokens = (fts_content.chars().count() as u64).div_ceil(4);
        let estimated_tokens = visual_tokens + text_tokens;

        let payload = ChunkPayload::InlineData {
            mime_type: "application/pdf".to_string(),
            data: pdf_bytes,
        };
        let chunk_hash = compute_chunk_hash(model, dimensions, FileKind::Pdf, &payload);

        chunks.push(ChunkDraft {
            chunk_index: chunks.len(),
            chunk_hash,
            locator,
            line_start: None,
            line_end: None,
            page_start: Some(page_start),
            page_end: Some(page_end),
            time_start_secs: None,
            time_end_secs: None,
            fts_content,
            payload,
            estimated_tokens,
            token_estimate: TokenEstimate {
                text: text_tokens,
                image: visual_tokens,
                audio: 0,
                video: 0,
            },
        });
    }

    if chunks.is_empty() {
        let msg = if warnings.is_empty() {
            "no embeddable pages produced".to_string()
        } else {
            warnings.join("; ")
        };
        return ChunkOutcome::Skipped(SkipReason::TooLarge(msg));
    }

    ChunkOutcome::Chunks { chunks, warnings }
}

fn normalize_fts_text(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_FTS_CHARS {
        return collapsed;
    }
    let end_byte = collapsed
        .char_indices()
        .nth(MAX_FTS_CHARS)
        .map(|(b, _)| b)
        .unwrap_or(collapsed.len());
    collapsed[..end_byte].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};
    use lopdf::{Object, Stream, dictionary};

    fn make_synthetic_pdf(page_texts: &[&str]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });

        let mut kids = Vec::new();
        for text in page_texts {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![72.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::string_literal(*text)]),
                    Operation::new("ET", vec![]),
                ],
            };
            let content_id =
                doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => content_id,
                "Resources" => resources_id,
            });
            kids.push(page_id.into());
        }

        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_texts.len() as i64,
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut buf = Vec::new();
        doc.save_to(&mut buf).unwrap();
        buf
    }

    #[test]
    fn splits_three_page_pdf_into_single_and_two_page_valid_pdfs() {
        let pdf_bytes = make_synthetic_pdf(&[
            "Solar panels convert sunlight",
            "Hydrothermal ocean floor vents",
            "Quantum error correction codes",
        ]);

        let ChunkOutcome::Chunks { chunks, warnings } =
            chunk_pdf(&pdf_bytes, "gemini-embedding-2", 768, 1)
        else {
            panic!("expected chunks");
        };
        assert!(warnings.is_empty());
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].locator, "p.1");
        assert_eq!(chunks[1].locator, "p.2");
        assert_eq!(chunks[2].locator, "p.3");
        assert!(chunks[0].fts_content.contains("Solar"));
        assert!(chunks[1].fts_content.contains("Hydrothermal"));
        assert!(chunks[2].fts_content.contains("Quantum"));

        for chunk in &chunks {
            let ChunkPayload::InlineData { mime_type, data } = &chunk.payload else {
                panic!("expected inline PDF");
            };
            assert_eq!(mime_type, "application/pdf");
            let reloaded = Document::load_mem(data).unwrap();
            assert_eq!(reloaded.get_pages().len(), 1);
        }

        let ChunkOutcome::Chunks { chunks: chunks2, .. } =
            chunk_pdf(&pdf_bytes, "gemini-embedding-2", 768, 2)
        else {
            panic!("expected 2-page chunks");
        };
        assert_eq!(chunks2.len(), 2);
        assert_eq!(chunks2[0].locator, "p.1-2");
        assert_eq!(chunks2[1].locator, "p.3");
        if let ChunkPayload::InlineData { data, .. } = &chunks2[0].payload {
            let reloaded = Document::load_mem(data).unwrap();
            assert_eq!(reloaded.get_pages().len(), 2);
        }
    }

    #[test]
    fn handles_corrupt_pdf_gracefully() {
        let outcome = chunk_pdf(b"not a pdf at all", "gemini-embedding-2", 768, 1);
        assert!(matches!(
            outcome,
            ChunkOutcome::Skipped(SkipReason::ParseError(_))
        ));
    }
}
