use crate::document::Document;
use crate::links::normalize_pdf_rect;
use crate::object::{parse_rect, PdfObject};

#[derive(Debug, Clone, PartialEq)]
pub struct PageTextNote {
    pub rect: [f32; 4],
    pub contents: String,
    pub author: Option<String>,
}

/// Extract visible text-note annotations from a page for in-reader previews and popups.
pub fn extract_page_text_notes(doc: &Document, page_idx: usize) -> Vec<PageTextNote> {
    const MAX_ANNOTATIONS: usize = 500;

    let Ok(page) = doc.page_info(page_idx) else {
        return Vec::new();
    };
    let Some(annots_obj) = page.dict.get("Annots") else {
        return Vec::new();
    };
    let Ok(PdfObject::Array(annotations)) = doc.resolve(annots_obj) else {
        return Vec::new();
    };

    annotations
        .iter()
        .take(MAX_ANNOTATIONS)
        .filter_map(|annotation_ref| {
            let annotation = doc.resolve(annotation_ref).ok()?;
            let subtype = annotation.dict_get("Subtype")?;
            if doc.resolve(subtype).ok()?.as_name()? != "Text" {
                return None;
            }
            let flags = annotation
                .dict_get("F")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| value.as_int())
                .unwrap_or(0);
            if flags & 0x02 != 0 || flags & 0x20 != 0 {
                return None;
            }
            let raw_rect = annotation
                .dict_get("Rect")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| parse_rect(&value))?;
            // Some PDF writers store a zero-sized point rect for /Subtype /Text notes;
            // expand tiny rects to a standard 20x20 pt badge so they remain clickable.
            let expanded = if (raw_rect[2] - raw_rect[0]).abs() < 4.0
                || (raw_rect[3] - raw_rect[1]).abs() < 4.0
            {
                let x = raw_rect[0].min(raw_rect[2]);
                let y = raw_rect[1].max(raw_rect[3]);
                [x, (y - 20.0).max(0.0), x + 20.0, y.max(20.0)]
            } else {
                raw_rect
            };
            let rect = normalize_pdf_rect(&page, expanded)?;
            let contents = annotation
                .dict_get("Contents")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| value.as_text_string())
                .map(|text| text.replace("\r\n", "\n").replace('\r', "\n"))
                .filter(|text| !text.trim().is_empty())?;
            let author = annotation
                .dict_get("T")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| value.as_text_string())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Some(PageTextNote {
                rect,
                contents,
                author,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_simple_pdf;
    use std::sync::Arc;

    #[test]
    fn extracts_text_notes_including_author_and_zero_sized_rects() {
        let mut pdf = build_simple_pdf(400.0, 600.0, b"");
        let xref_start = pdf
            .windows(8)
            .rposition(|window| window == b"xref\n0 6")
            .unwrap();
        pdf.truncate(xref_start);
        let objects = [
            (
                6,
                b"<< /Type /Annot /Subtype /Text /Rect [100 400 120 420] /T (Gabriel) /Contents (Hola\\rSegunda linea) /F 4 >>".as_slice(),
            ),
            (
                7,
                b"<< /Type /Annot /Subtype /Text /Rect [200 300 200 300] /Contents (Nota puntual) /F 4 >>".as_slice(),
            ),
        ];
        let mut offsets = Vec::new();
        for (num, body) in objects {
            offsets.push((num, pdf.len()));
            pdf.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let page = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [6 0 R 7 0 R] >>\nendobj\n");
        offsets.push((3, page));
        let xref = pdf.len();
        offsets.sort_by_key(|(n, _)| *n);
        pdf.extend_from_slice(b"xref\n");
        for (n, off) in offsets {
            pdf.extend_from_slice(format!("{n} 1\n{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 8 /Root 1 0 R /Prev {xref_start} >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );

        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let notes = extract_page_text_notes(&doc, 0);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].author.as_deref(), Some("Gabriel"));
        assert_eq!(notes[0].contents, "Hola\nSegunda linea");
        assert_eq!(notes[1].author, None);
        assert_eq!(notes[1].contents, "Nota puntual");
    }
}
