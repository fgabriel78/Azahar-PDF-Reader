use std::collections::BTreeMap;
use std::sync::Arc;

use azahar_engine::{Document, ObjRef, PdfObject};

use crate::{Result, SignError};

#[derive(Debug, Clone, PartialEq)]
pub enum PdfAnnotationKind {
    Highlight { quads: Vec<[f64; 8]> },
    Underline { quads: Vec<[f64; 8]> },
    StrikeOut { quads: Vec<[f64; 8]> },
    Ink { points: Vec<[f64; 2]> },
    TextNote { rect: [f64; 4], contents: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfAnnotation {
    pub page_index: usize,
    pub kind: PdfAnnotationKind,
}

struct WrittenAnnotation {
    object_num: u32,
    appearance_num: u32,
    rect: [f64; 4],
    body: String,
    appearance: String,
}

/// Append standard PDF annotations without changing the existing document bytes.
pub fn add_annotations(pdf_bytes: &[u8], annotations: &[PdfAnnotation]) -> Result<Vec<u8>> {
    if annotations.is_empty() {
        return Ok(pdf_bytes.to_vec());
    }

    let doc = Document::from_bytes(Arc::new(pdf_bytes.to_vec()))?;
    if doc.xref.trailer.contains_key("Encrypt") {
        return Err(SignError::InvalidPdf(
            "cannot add annotations to an encrypted PDF".to_string(),
        ));
    }
    let root_ref = doc
        .root_ref()
        .ok_or_else(|| SignError::InvalidPdf("missing trailer /Root".to_string()))?;

    let mut next_num = doc.max_obj_num().saturating_add(1);
    let mut by_page: BTreeMap<usize, Vec<WrittenAnnotation>> = BTreeMap::new();
    for annotation in annotations {
        let page = doc.page_info(annotation.page_index)?;
        let page_ref = page.obj_ref.ok_or_else(|| {
            SignError::InvalidPdf("target page is not an indirect object".to_string())
        })?;
        let object_num = next_num;
        let appearance_num = next_num.saturating_add(1);
        next_num = appearance_num.saturating_add(1);

        let written = write_annotation(annotation, object_num, appearance_num, page_ref)?;
        by_page
            .entry(annotation.page_index)
            .or_default()
            .push(written);
    }

    let new_size = next_num;
    let mut output = pdf_bytes.to_vec();
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    let mut offsets = Vec::new();

    for written in by_page.values().flatten() {
        let offset = output.len();
        output.extend_from_slice(written.body.as_bytes());
        offsets.push((written.object_num, offset));

        let offset = output.len();
        let stream = written.appearance.as_bytes();
        let width = written.rect[2] - written.rect[0];
        let height = written.rect[3] - written.rect[1];
        output.extend_from_slice(
            format!(
                "{} 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 {width:.3} {height:.3}] /Resources << /ExtGState << /GS1 << /Type /ExtGState /ca 0.4 >> >> >> /Length {} >>\nstream\n",
                written.appearance_num,
                stream.len()
            )
            .as_bytes(),
        );
        output.extend_from_slice(stream);
        output.extend_from_slice(b"\nendstream\nendobj\n");
        offsets.push((written.appearance_num, offset));
    }

    for (page_index, written) in &by_page {
        let page = doc.page_info(*page_index)?;
        let page_ref = page.obj_ref.ok_or_else(|| {
            SignError::InvalidPdf("target page is not an indirect object".to_string())
        })?;
        let mut annots = Vec::new();
        if let Some(annots_obj) = page.dict.get("Annots") {
            if let Ok(PdfObject::Array(existing)) = doc.resolve(annots_obj) {
                annots.extend(existing);
            }
        }
        annots.extend(
            written
                .iter()
                .map(|item| PdfObject::Ref(ObjRef::new(item.object_num, 0))),
        );

        let mut updated_page = page.dict.clone();
        updated_page.insert("Annots".to_string(), PdfObject::Array(annots));
        let offset = output.len();
        let mut page_body = format!("{} {} obj\n<<", page_ref.num, page_ref.gen);
        for (key, value) in &updated_page {
            page_body.push_str(&format!(
                " /{} {}",
                escape_pdf_name(key),
                serialize_pdf_obj(value)
            ));
        }
        page_body.push_str(" >>\nendobj\n");
        output.extend_from_slice(page_body.as_bytes());
        offsets.push((page_ref.num, offset));
    }

    let xref_offset = output.len();
    offsets.sort_by_key(|(num, _)| *num);
    output.extend_from_slice(b"xref\n");
    for (num, offset) in offsets {
        output.extend_from_slice(format!("{num} 1\n{offset:010} 00000 n \n").as_bytes());
    }
    let mut trailer_extra = String::new();
    if let Some(info) = doc.xref.trailer.get("Info") {
        trailer_extra.push_str(&format!(" /Info {}", serialize_pdf_obj(info)));
    }
    if let Some(id) = doc.xref.trailer.get("ID") {
        trailer_extra.push_str(&format!(" /ID {}", serialize_pdf_obj(id)));
    }
    output.extend_from_slice(
        format!(
            "trailer\n<< /Size {new_size} /Root {} {} R /Prev {}{trailer_extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            root_ref.num, root_ref.gen, doc.xref.last_startxref
        )
        .as_bytes(),
    );
    Ok(output)
}

fn write_annotation(
    annotation: &PdfAnnotation,
    object_num: u32,
    appearance_num: u32,
    page_ref: ObjRef,
) -> Result<WrittenAnnotation> {
    let (rect, appearance, extra) = match &annotation.kind {
        PdfAnnotationKind::Highlight { quads } => markup_annotation("Highlight", quads)?,
        PdfAnnotationKind::Underline { quads } => markup_annotation("Underline", quads)?,
        PdfAnnotationKind::StrikeOut { quads } => markup_annotation("StrikeOut", quads)?,
        PdfAnnotationKind::Ink { points } => ink_annotation(points)?,
        PdfAnnotationKind::TextNote { rect, contents } => text_note_annotation(rect, contents)?,
    };
    let body = format!(
        "{object_num} 0 obj\n<< /Type /Annot {extra} /P {} {} R /AP << /N {appearance_num} 0 R >> >>\nendobj\n",
        page_ref.num, page_ref.gen
    );
    Ok(WrittenAnnotation {
        object_num,
        appearance_num,
        rect,
        body,
        appearance,
    })
}

fn markup_annotation(subtype: &str, quads: &[[f64; 8]]) -> Result<([f64; 4], String, String)> {
    if quads.is_empty() || quads.iter().flatten().any(|value| !value.is_finite()) {
        return Err(SignError::InvalidPdf(
            "text markup requires finite quadrilateral coordinates".to_string(),
        ));
    }
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for quad in quads {
        for pair in quad.chunks_exact(2) {
            bounds[0] = bounds[0].min(pair[0]);
            bounds[1] = bounds[1].min(pair[1]);
            bounds[2] = bounds[2].max(pair[0]);
            bounds[3] = bounds[3].max(pair[1]);
        }
    }
    bounds = [
        bounds[0] - 1.5,
        bounds[1] - 1.5,
        bounds[2] + 1.5,
        bounds[3] + 1.5,
    ];
    let width = bounds[2] - bounds[0];
    let height = bounds[3] - bounds[1];
    if width <= 0.0 || height <= 0.0 {
        return Err(SignError::InvalidPdf(
            "text markup has an empty rectangle".to_string(),
        ));
    }

    let (color, color_operator) = match subtype {
        "Highlight" => ("1 0.88 0", "rg"),
        "Underline" => ("0.05 0.3 0.9", "RG"),
        _ => ("0.85 0.12 0.12", "RG"),
    };
    let mut drawing = String::new();
    if subtype == "Highlight" {
        drawing.push_str("/GS1 gs\n");
    }
    drawing.push_str(&format!("{color} {color_operator}\n1.5 w\n"));
    for quad in quads {
        let x0 = quad[0] - bounds[0];
        let y0 = quad[1] - bounds[1];
        let x1 = quad[2] - bounds[0];
        let y1 = quad[3] - bounds[1];
        let x2 = quad[4] - bounds[0];
        let y2 = quad[5] - bounds[1];
        let x3 = quad[6] - bounds[0];
        let y3 = quad[7] - bounds[1];
        match subtype {
            "Highlight" => drawing.push_str(&format!(
                "{x0:.3} {y0:.3} m {x1:.3} {y1:.3} l {x3:.3} {y3:.3} l {x2:.3} {y2:.3} l h f\n"
            )),
            "Underline" => drawing.push_str(&format!("{x2:.3} {y2:.3} m {x3:.3} {y3:.3} l S\n")),
            _ => {
                let center_y = ((y0 + y2) / 2.0 + (y1 + y3) / 2.0) / 2.0;
                drawing.push_str(&format!(
                    "{x2:.3} {center_y:.3} m {x3:.3} {center_y:.3} l S\n"
                ));
            }
        }
    }
    let quad_values = quads
        .iter()
        .map(|q| {
            q.iter()
                .map(|v| format!("{v:.3}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let opacity = if subtype == "Highlight" { 0.4 } else { 1.0 };
    let rect = format!(
        "[{:.3} {:.3} {:.3} {:.3}]",
        bounds[0], bounds[1], bounds[2], bounds[3]
    );
    let extra = format!(
        "/Subtype /{subtype} /Rect {rect} /QuadPoints [{quad_values}] /C [{color}] /CA {opacity:.2} /F 4"
    );
    let appearance = format!(
        "q\n1 0 0 1 {:.3} {:.3} cm\n{drawing}Q",
        -bounds[0], -bounds[1]
    );
    Ok((bounds, appearance, extra))
}

fn ink_annotation(points: &[[f64; 2]]) -> Result<([f64; 4], String, String)> {
    if points.len() < 2 || points.iter().flatten().any(|value| !value.is_finite()) {
        return Err(SignError::InvalidPdf(
            "ink annotation requires at least two finite points".to_string(),
        ));
    }
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for [x, y] in points {
        bounds[0] = bounds[0].min(*x);
        bounds[1] = bounds[1].min(*y);
        bounds[2] = bounds[2].max(*x);
        bounds[3] = bounds[3].max(*y);
    }
    const PAD: f64 = 2.0;
    bounds = [
        bounds[0] - PAD,
        bounds[1] - PAD,
        bounds[2] + PAD,
        bounds[3] + PAD,
    ];
    let mut drawing = String::from("0.05 0.3 0.9 RG\n2 w\n1 J\n1 j\n");
    for (index, [x, y]) in points.iter().enumerate() {
        let op = if index == 0 { "m" } else { "l" };
        drawing.push_str(&format!("{:.3} {:.3} {op}\n", x - bounds[0], y - bounds[1]));
    }
    drawing.push_str("S\n");
    let point_list = points
        .iter()
        .map(|[x, y]| format!("{x:.3} {y:.3}"))
        .collect::<Vec<_>>()
        .join(" ");
    let rect = format!(
        "[{:.3} {:.3} {:.3} {:.3}]",
        bounds[0], bounds[1], bounds[2], bounds[3]
    );
    let extra = format!(
        "/Subtype /Ink /Rect {rect} /InkList [[{point_list}]] /C [0.05 0.3 0.9] /BS << /W 2 /S /S >> /F 4"
    );
    Ok((bounds, drawing, extra))
}

fn text_note_annotation(rect: &[f64; 4], contents: &str) -> Result<([f64; 4], String, String)> {
    if rect.iter().any(|value| !value.is_finite()) || rect[2] <= rect[0] || rect[3] <= rect[1] {
        return Err(SignError::InvalidPdf(
            "text note requires a finite non-empty rectangle".to_string(),
        ));
    }
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    let pad_x = width * 0.20;
    let line_x1 = width * 0.80;
    let line_x1_short = width * 0.62;
    let fold = (width.min(height) * 0.26).clamp(3.0, 6.0);
    let y1 = height * 0.68;
    let y2 = height * 0.48;
    let y3 = height * 0.28;
    let drawing = format!(
        "1 0.90 0.38 rg\n\
         0.5 0.5 {:.3} {:.3} re f\n\
         0.93 0.78 0.20 rg\n\
         {:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l h f\n\
         0.62 0.44 0.08 RG\n\
         0.9 w\n\
         0.5 0.5 {:.3} {:.3} re S\n\
         1 J\n\
         {pad_x:.3} {y1:.3} m {line_x1:.3} {y1:.3} l S\n\
         {pad_x:.3} {y2:.3} m {line_x1:.3} {y2:.3} l S\n\
         {pad_x:.3} {y3:.3} m {line_x1_short:.3} {y3:.3} l S\n",
        width - 1.0,
        height - 1.0,
        width - 0.5 - fold,
        0.5,
        width - 0.5,
        0.5 + fold,
        width - 0.5 - fold,
        0.5 + fold,
        width - 1.0,
        height - 1.0,
    );
    let extra = format!(
        "/Subtype /Text /Rect [{}] /Contents {} /Name /Comment /C [1 0.90 0.38] /Open false /F 4",
        rect.iter()
            .map(|value| format!("{value:.3}"))
            .collect::<Vec<_>>()
            .join(" "),
        pdf_utf16_hex(contents)
    );
    Ok((*rect, drawing, extra))
}

fn pdf_utf16_hex(value: &str) -> String {
    let mut out = String::from("<FEFF");
    for unit in value.encode_utf16() {
        out.push_str(&format!("{unit:04X}"));
    }
    out.push('>');
    out
}

pub(crate) fn serialize_pdf_obj(obj: &PdfObject) -> String {
    match obj {
        PdfObject::Null => "null".to_string(),
        PdfObject::Bool(value) => value.to_string(),
        PdfObject::Int(value) => value.to_string(),
        PdfObject::Real(value) if value.fract() == 0.0 => format!("{value:.1}"),
        PdfObject::Real(value) => format!("{value}"),
        PdfObject::Name(value) => format!("/{}", escape_pdf_name(value)),
        PdfObject::Str(bytes) => {
            let mut out = String::from("<");
            for byte in bytes {
                out.push_str(&format!("{byte:02X}"));
            }
            out.push('>');
            out
        }
        PdfObject::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(serialize_pdf_obj)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        PdfObject::Dict(values) => {
            let mut out = String::from("<<");
            for (key, value) in values {
                out.push_str(&format!(
                    " /{} {}",
                    escape_pdf_name(key),
                    serialize_pdf_obj(value)
                ));
            }
            out.push_str(" >>");
            out
        }
        PdfObject::Ref(reference) => {
            format!("{} {} R", reference.num, reference.gen)
        }
        PdfObject::Stream(_) => "null".to_string(),
    }
}

fn escape_pdf_name(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if (33..=126).contains(&byte)
            && !matches!(
                byte,
                b'#' | b'%' | b'(' | b')' | b'/' | b'<' | b'>' | b'[' | b']' | b'{' | b'}'
            )
        {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("#{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_markup_ink_and_utf16_text_note_annotations() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let output = add_annotations(
            &pdf,
            &[
                PdfAnnotation {
                    page_index: 0,
                    kind: PdfAnnotationKind::Highlight {
                        quads: vec![[40.0, 500.0, 120.0, 500.0, 40.0, 480.0, 120.0, 480.0]],
                    },
                },
                PdfAnnotation {
                    page_index: 0,
                    kind: PdfAnnotationKind::Underline {
                        quads: vec![[40.0, 470.0, 120.0, 470.0, 40.0, 450.0, 120.0, 450.0]],
                    },
                },
                PdfAnnotation {
                    page_index: 0,
                    kind: PdfAnnotationKind::StrikeOut {
                        quads: vec![[40.0, 440.0, 120.0, 440.0, 40.0, 420.0, 120.0, 420.0]],
                    },
                },
                PdfAnnotation {
                    page_index: 0,
                    kind: PdfAnnotationKind::Ink {
                        points: vec![[50.0, 450.0], [75.0, 430.0]],
                    },
                },
                PdfAnnotation {
                    page_index: 0,
                    kind: PdfAnnotationKind::TextNote {
                        rect: [90.0, 400.0, 110.0, 420.0],
                        contents: "Nota útil".to_string(),
                    },
                },
            ],
        )
        .unwrap();
        assert!(output.starts_with(&pdf));
        let doc = Document::from_bytes(Arc::new(output)).unwrap();
        let page = doc.page_info(0).unwrap();
        let annots = doc.resolve(page.dict.get("Annots").unwrap()).unwrap();
        let PdfObject::Array(annots) = annots else {
            panic!("expected page annotations array");
        };
        assert_eq!(annots.len(), 5);
        let subtypes = annots
            .iter()
            .map(|reference| {
                doc.resolve(reference)
                    .unwrap()
                    .dict_get("Subtype")
                    .unwrap()
                    .as_name()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            subtypes,
            ["Highlight", "Underline", "StrikeOut", "Ink", "Text"]
        );
        let note = doc.resolve(&annots[4]).unwrap();
        assert_eq!(
            note.dict_get("Contents")
                .unwrap()
                .as_text_string()
                .as_deref(),
            Some("Nota útil")
        );
        let notes = azahar_engine::extract_page_text_notes(&doc, 0);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].contents, "Nota útil");
        let pixmap = doc.render_page_size(0, 400, 600, 0).unwrap();
        assert!(pixmap
            .data
            .chunks_exact(4)
            .any(|pixel| pixel != [255, 255, 255, 255]));
    }

    #[test]
    fn rejects_empty_or_non_finite_annotation_geometry() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let invalid = PdfAnnotation {
            page_index: 0,
            kind: PdfAnnotationKind::Ink {
                points: vec![[f64::NAN, 1.0], [2.0, 3.0]],
            },
        };
        assert!(add_annotations(&pdf, &[invalid]).is_err());
    }

    #[test]
    fn preserves_previous_annotations_across_incremental_saves() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let first = add_annotations(
            &pdf,
            &[PdfAnnotation {
                page_index: 0,
                kind: PdfAnnotationKind::TextNote {
                    rect: [20.0, 20.0, 40.0, 40.0],
                    contents: "Primera".to_string(),
                },
            }],
        )
        .unwrap();
        let second = add_annotations(
            &first,
            &[PdfAnnotation {
                page_index: 0,
                kind: PdfAnnotationKind::TextNote {
                    rect: [50.0, 20.0, 70.0, 40.0],
                    contents: "Segunda".to_string(),
                },
            }],
        )
        .unwrap();
        assert!(second.starts_with(&first));
        let doc = Document::from_bytes(Arc::new(second)).unwrap();
        let page = doc.page_info(0).unwrap();
        let PdfObject::Array(annots) = doc.resolve(page.dict.get("Annots").unwrap()).unwrap()
        else {
            panic!("expected page annotations array");
        };
        assert_eq!(annots.len(), 2);
    }

    #[test]
    fn leaves_original_pdf_unchanged_when_there_are_no_annotations() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        assert_eq!(add_annotations(&pdf, &[]).unwrap(), pdf);
    }
}
