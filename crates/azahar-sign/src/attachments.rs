//! Embedded files: `/Names /EmbeddedFiles` and `/FileAttachment` annotations.

use azahar_engine::{Document, PdfObject};

use crate::{Result, SignError};

#[derive(Debug, Clone)]
pub struct PdfAttachment {
    pub name: String,
    pub description: Option<String>,
    /// Uncompressed size from `/Params /Size`, when declared.
    pub size: Option<u64>,
    /// Page of the `/FileAttachment` annotation; `None` for document-level attachments.
    pub page_index: Option<usize>,
    stream: PdfObject,
}

const MAX_ATTACHMENTS: usize = 2000;
const MAX_DEPTH: usize = 32;

/// List document-level and page-level (annotation) embedded files.
pub fn list_attachments(doc: &Document) -> Vec<PdfAttachment> {
    let mut out = Vec::new();
    if let Some(tree) = doc
        .catalog()
        .ok()
        .and_then(|c| c.dict_get("Names").and_then(|n| doc.resolve(n).ok()))
        .and_then(|n| {
            n.dict_get("EmbeddedFiles")
                .and_then(|e| doc.resolve(e).ok())
        })
    {
        walk_name_tree(doc, &tree, 0, &mut out);
    }
    for page_index in 0..doc.page_count() {
        if out.len() >= MAX_ATTACHMENTS {
            break;
        }
        let Ok(page) = doc.page_info(page_index) else {
            continue;
        };
        let Some(PdfObject::Array(annots)) =
            page.dict.get("Annots").and_then(|a| doc.resolve(a).ok())
        else {
            continue;
        };
        for annot in annots {
            let Ok(annot) = doc.resolve(&annot) else {
                continue;
            };
            if annot.dict_get("Subtype").and_then(|s| s.as_name()) != Some("FileAttachment") {
                continue;
            }
            let Some(fs) = annot.dict_get("FS").and_then(|f| doc.resolve(f).ok()) else {
                continue;
            };
            if let Some(mut item) = attachment_from_filespec(doc, &fs, None) {
                item.page_index = Some(page_index);
                if item.description.is_none() {
                    item.description = annot
                        .dict_get("Contents")
                        .and_then(|c| doc.resolve(c).ok())
                        .and_then(|c| c.as_text_string())
                        .filter(|c| !c.trim().is_empty());
                }
                out.push(item);
            }
        }
    }
    out
}

/// Decode the embedded file's bytes.
pub fn read_attachment(doc: &Document, attachment: &PdfAttachment) -> Result<Vec<u8>> {
    let stream_ref = attachment.stream.as_ref();
    let resolved = doc.resolve(&attachment.stream)?;
    let stream = resolved
        .as_stream()
        .ok_or_else(|| SignError::InvalidPdf("embedded file is not a stream".to_string()))?;
    Ok(doc.decode_stream(stream, stream_ref)?)
}

fn walk_name_tree(doc: &Document, node: &PdfObject, depth: usize, out: &mut Vec<PdfAttachment>) {
    if depth > MAX_DEPTH || out.len() >= MAX_ATTACHMENTS {
        return;
    }
    if let Some(PdfObject::Array(names)) = node.dict_get("Names").and_then(|n| doc.resolve(n).ok())
    {
        for pair in names.chunks_exact(2) {
            if out.len() >= MAX_ATTACHMENTS {
                return;
            }
            let key = doc.resolve(&pair[0]).ok().and_then(|k| k.as_text_string());
            if let Ok(fs) = doc.resolve(&pair[1]) {
                if let Some(item) = attachment_from_filespec(doc, &fs, key) {
                    out.push(item);
                }
            }
        }
    }
    if let Some(PdfObject::Array(kids)) = node.dict_get("Kids").and_then(|k| doc.resolve(k).ok()) {
        for kid in kids {
            if let Ok(kid) = doc.resolve(&kid) {
                walk_name_tree(doc, &kid, depth + 1, out);
            }
        }
    }
}

fn attachment_from_filespec(
    doc: &Document,
    fs: &PdfObject,
    fallback_name: Option<String>,
) -> Option<PdfAttachment> {
    let text = |key: &str| {
        fs.dict_get(key)
            .and_then(|v| doc.resolve(v).ok())
            .and_then(|v| v.as_text_string())
            .filter(|s| !s.trim().is_empty())
    };
    let ef = fs.dict_get("EF").and_then(|e| doc.resolve(e).ok())?;
    let stream = ef.dict_get("UF").or_else(|| ef.dict_get("F")).cloned()?;
    let name = text("UF")
        .or_else(|| text("F"))
        .or(fallback_name)
        .unwrap_or_else(|| "attachment".to_string());
    let name = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_string();
    let size = doc
        .resolve(&stream)
        .ok()
        .and_then(|s| s.as_stream().map(|s| s.dict.clone()))
        .and_then(|d| d.get("Params").and_then(|p| doc.resolve(p).ok()))
        .and_then(|p| p.dict_get("Size").and_then(|s| doc.resolve(s).ok()))
        .and_then(|s| s.as_int())
        .and_then(|s| u64::try_from(s).ok());
    Some(PdfAttachment {
        name,
        description: text("Desc"),
        size,
        page_index: None,
        stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lists_and_reads_document_level_attachments() {
        let mut pdf = Vec::new();
        let mut offsets = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n");
        let objects: [&[u8]; 5] = [
            b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [(datos.csv) 4 0 R] >> >> >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>",
            b"<< /Type /Filespec /F (datos.csv) /UF (datos.csv) /Desc (Tabla) /EF << /F 5 0 R >> >>",
            b"<< /Type /EmbeddedFile /Length 7 /Params << /Size 7 >> >>\nstream\na,b\n1,2\nendstream",
        ];
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let list = list_attachments(&doc);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "datos.csv");
        assert_eq!(list[0].description.as_deref(), Some("Tabla"));
        assert_eq!(list[0].size, Some(7));
        assert_eq!(read_attachment(&doc, &list[0]).unwrap(), b"a,b\n1,2");
    }
}
