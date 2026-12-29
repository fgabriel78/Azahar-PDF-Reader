use crate::document::Document;
use crate::links::normalize_pdf_rect;
use crate::object::{parse_rect, PdfObject};

#[derive(Debug, Clone, PartialEq)]
pub struct PageTextNote {
    pub rect: [f32; 4],
    pub contents: String,
}

/// Extract visible text-note annotations from a page for in-reader previews.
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
            let rect = annotation
                .dict_get("Rect")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| parse_rect(&value))
                .and_then(|rect| normalize_pdf_rect(&page, rect))?;
            let contents = annotation
                .dict_get("Contents")
                .and_then(|value| doc.resolve(value).ok())
                .and_then(|value| value.as_text_string())
                .filter(|text| !text.trim().is_empty())?;
            Some(PageTextNote { rect, contents })
        })
        .collect()
}
