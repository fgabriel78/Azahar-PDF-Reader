use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use azahar_engine::{normalize_pdf_rect, Document, ObjRef, PdfObject};

use crate::forms::{approx_text_width, encode_winansi_literal, wrap_lines};
use crate::verify::format_pdf_date;
use crate::{Result, SignError};

#[derive(Debug, Clone, PartialEq)]
pub enum PdfAnnotationKind {
    Highlight {
        quads: Vec<[f64; 8]>,
    },
    Underline {
        quads: Vec<[f64; 8]>,
    },
    StrikeOut {
        quads: Vec<[f64; 8]>,
    },
    Ink {
        points: Vec<[f64; 2]>,
    },
    TextNote {
        rect: [f64; 4],
        contents: String,
    },
    /// Rectangle outline (`/Square`).
    Square {
        rect: [f64; 4],
        width: f64,
    },
    /// Straight line ending in an open arrowhead (`/Line` with `/LE [/None /OpenArrow]`).
    Arrow {
        start: [f64; 2],
        end: [f64; 2],
        width: f64,
    },
    /// Typewriter-style text box (`/FreeText`) drawn with Helvetica.
    FreeText {
        rect: [f64; 4],
        text: String,
        font_size: f64,
    },
    /// Rubber stamp (`/Stamp`) with a bold label and an optional second line.
    Stamp {
        rect: [f64; 4],
        name: String,
        label: String,
        subtitle: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfAnnotation {
    pub page_index: usize,
    pub kind: PdfAnnotationKind,
    /// RGB colour in `0..=1`; each kind has its own default when `None`.
    pub color: Option<[f64; 3]>,
    /// Author written to `/T`.
    pub author: Option<String>,
}

impl PdfAnnotation {
    pub fn new(page_index: usize, kind: PdfAnnotationKind) -> Self {
        Self {
            page_index,
            kind,
            color: None,
            author: None,
        }
    }
}

/// An annotation already stored in the PDF, as shown in the comments list.
#[derive(Debug, Clone, PartialEq)]
pub struct ExistingAnnotation {
    pub page_index: usize,
    /// `None` for direct (inline) annotation dictionaries, which cannot be removed individually.
    pub obj_ref: Option<ObjRef>,
    pub subtype: String,
    pub author: Option<String>,
    pub contents: Option<String>,
    pub modified: Option<String>,
    /// Normalized `[x0, y0, x1, y1]` rectangle in unrotated page space (`[0..1]`).
    pub rect: Option<[f32; 4]>,
}

struct WrittenAnnotation {
    object_num: u32,
    appearance_num: u32,
    rect: [f64; 4],
    body: String,
    appearance: String,
    resources: String,
}

const HELV_RESOURCES: &str =
    "/Font << /Helv << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> /HeBo << /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >> >>";
const DEFAULT_RESOURCES: &str = "/ExtGState << /GS1 << /Type /ExtGState /ca 0.4 >> >>";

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

    let now = pdf_date_now();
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

        let written = write_annotation(annotation, object_num, appearance_num, page_ref, &now)?;
        by_page
            .entry(annotation.page_index)
            .or_default()
            .push(written);
    }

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
                "{} 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 {width:.3} {height:.3}] /Resources << {} >> /Length {} >>\nstream\n",
                written.appearance_num,
                written.resources,
                stream.len()
            )
            .as_bytes(),
        );
        output.extend_from_slice(stream);
        output.extend_from_slice(b"\nendstream\nendobj\n");
        offsets.push((written.appearance_num, offset));
    }

    let mut page_annots: Vec<(usize, Vec<PdfObject>)> = Vec::new();
    for (page_index, written) in &by_page {
        let page = doc.page_info(*page_index)?;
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
        page_annots.push((*page_index, annots));
    }
    write_page_annots(&doc, &mut output, &mut offsets, &page_annots)?;
    finish_incremental_update(&doc, root_ref, next_num, output, offsets)
}

/// Remove annotations (by page and object reference) from their pages' `/Annots`
/// arrays through an incremental update; the annotation objects themselves stay in the
/// file's history but are no longer displayed.
pub fn remove_annotations(pdf_bytes: &[u8], targets: &[(usize, ObjRef)]) -> Result<Vec<u8>> {
    if targets.is_empty() {
        return Ok(pdf_bytes.to_vec());
    }
    let doc = Document::from_bytes(Arc::new(pdf_bytes.to_vec()))?;
    if doc.xref.trailer.contains_key("Encrypt") {
        return Err(SignError::InvalidPdf(
            "cannot remove annotations from an encrypted PDF".to_string(),
        ));
    }
    let root_ref = doc
        .root_ref()
        .ok_or_else(|| SignError::InvalidPdf("missing trailer /Root".to_string()))?;

    let mut by_page: BTreeMap<usize, HashSet<ObjRef>> = BTreeMap::new();
    for (page_index, obj_ref) in targets {
        by_page.entry(*page_index).or_default().insert(*obj_ref);
    }
    let mut page_annots = Vec::new();
    for (page_index, refs) in &by_page {
        let page = doc.page_info(*page_index)?;
        let Some(annots_obj) = page.dict.get("Annots") else {
            continue;
        };
        let Ok(PdfObject::Array(existing)) = doc.resolve(annots_obj) else {
            continue;
        };
        let kept: Vec<PdfObject> = existing
            .into_iter()
            .filter(|item| item.as_ref().is_none_or(|r| !refs.contains(&r)))
            .collect();
        page_annots.push((*page_index, kept));
    }

    let mut output = pdf_bytes.to_vec();
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    let mut offsets = Vec::new();
    write_page_annots(&doc, &mut output, &mut offsets, &page_annots)?;
    if offsets.is_empty() {
        return Ok(pdf_bytes.to_vec());
    }
    let size = doc.max_obj_num().saturating_add(1);
    finish_incremental_update(&doc, root_ref, size, output, offsets)
}

/// List the user-visible annotations of every page (links, form widgets and popups excluded).
pub fn list_annotations(doc: &Document) -> Vec<ExistingAnnotation> {
    const MAX_TOTAL: usize = 5000;
    let mut out = Vec::new();
    for page_index in 0..doc.page_count() {
        let Ok(page) = doc.page_info(page_index) else {
            continue;
        };
        let Some(annots_obj) = page.dict.get("Annots") else {
            continue;
        };
        let Ok(PdfObject::Array(items)) = doc.resolve(annots_obj) else {
            continue;
        };
        for item in items {
            if out.len() >= MAX_TOTAL {
                return out;
            }
            let Ok(annot) = doc.resolve(&item) else {
                continue;
            };
            let name = |key: &str| {
                annot
                    .dict_get(key)
                    .and_then(|v| doc.resolve(v).ok())
                    .and_then(|v| v.as_name().map(str::to_owned))
            };
            let text = |key: &str| {
                annot
                    .dict_get(key)
                    .and_then(|v| doc.resolve(v).ok())
                    .and_then(|v| v.as_text_string())
                    .map(|s| {
                        s.replace("\r\n", "\n")
                            .replace('\r', "\n")
                            .trim()
                            .to_string()
                    })
                    .filter(|s| !s.is_empty())
            };
            let Some(subtype) = name("Subtype") else {
                continue;
            };
            if matches!(
                subtype.as_str(),
                "Link" | "Widget" | "Popup" | "PrinterMark" | "TrapNet"
            ) {
                continue;
            }
            let flags = annot
                .dict_get("F")
                .and_then(|v| doc.resolve(v).ok())
                .and_then(|v| v.as_int())
                .unwrap_or(0);
            if flags & 0x02 != 0 {
                continue;
            }
            let rect = annot
                .dict_get("Rect")
                .and_then(|v| doc.resolve_rect(v))
                .and_then(|r| normalize_pdf_rect(&page, r));
            out.push(ExistingAnnotation {
                page_index,
                obj_ref: item.as_ref(),
                subtype,
                author: text("T"),
                contents: text("Contents").or_else(|| text("RC")),
                modified: text("M").map(format_pdf_date),
                rect,
            });
        }
    }
    out
}

fn write_page_annots(
    doc: &Document,
    output: &mut Vec<u8>,
    offsets: &mut Vec<(u32, usize)>,
    page_annots: &[(usize, Vec<PdfObject>)],
) -> Result<()> {
    for (page_index, annots) in page_annots {
        let page = doc.page_info(*page_index)?;
        let page_ref = page.obj_ref.ok_or_else(|| {
            SignError::InvalidPdf("target page is not an indirect object".to_string())
        })?;
        let mut updated_page = page.dict.clone();
        updated_page.insert("Annots".to_string(), PdfObject::Array(annots.clone()));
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
    Ok(())
}

pub(crate) fn finish_incremental_update(
    doc: &Document,
    root_ref: ObjRef,
    new_size: u32,
    mut output: Vec<u8>,
    mut offsets: Vec<(u32, usize)>,
) -> Result<Vec<u8>> {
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
    if let Some(encrypt) = doc.xref.trailer.get("Encrypt") {
        trailer_extra.push_str(&format!(" /Encrypt {}", serialize_pdf_obj(encrypt)));
    }
    let size = new_size.max(doc.max_obj_num().saturating_add(1));
    output.extend_from_slice(
        format!(
            "trailer\n<< /Size {size} /Root {} {} R /Prev {}{trailer_extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            root_ref.num, root_ref.gen, doc.xref.last_startxref
        )
        .as_bytes(),
    );
    Ok(output)
}

fn pdf_date_now() -> String {
    let now = chrono::Local::now();
    let offset = now.format("%z").to_string();
    let (sign_hh, mm) = offset.split_at(offset.len().saturating_sub(2));
    format!("D:{}{sign_hh}'{mm}'", now.format("%Y%m%d%H%M%S"))
}

fn write_annotation(
    annotation: &PdfAnnotation,
    object_num: u32,
    appearance_num: u32,
    page_ref: ObjRef,
    now: &str,
) -> Result<WrittenAnnotation> {
    let color = annotation.color;
    let mut resources = DEFAULT_RESOURCES.to_string();
    let (rect, appearance, extra) = match &annotation.kind {
        PdfAnnotationKind::Highlight { quads } => markup_annotation("Highlight", quads, color)?,
        PdfAnnotationKind::Underline { quads } => markup_annotation("Underline", quads, color)?,
        PdfAnnotationKind::StrikeOut { quads } => markup_annotation("StrikeOut", quads, color)?,
        PdfAnnotationKind::Ink { points } => ink_annotation(points, color)?,
        PdfAnnotationKind::TextNote { rect, contents } => text_note_annotation(rect, contents)?,
        PdfAnnotationKind::Square { rect, width } => square_annotation(rect, *width, color)?,
        PdfAnnotationKind::Arrow { start, end, width } => {
            arrow_annotation(*start, *end, *width, color)?
        }
        PdfAnnotationKind::FreeText {
            rect,
            text,
            font_size,
        } => {
            resources = HELV_RESOURCES.to_string();
            free_text_annotation(rect, text, *font_size, color)?
        }
        PdfAnnotationKind::Stamp {
            rect,
            name,
            label,
            subtitle,
        } => {
            resources = HELV_RESOURCES.to_string();
            stamp_annotation(rect, name, label, subtitle.as_deref(), color)?
        }
    };
    let author = annotation
        .author
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| format!(" /T {}", pdf_utf16_hex(a)))
        .unwrap_or_default();
    let body = format!(
        "{object_num} 0 obj\n<< /Type /Annot {extra}{author} /M ({now}) /CreationDate ({now}) /P {} {} R /AP << /N {appearance_num} 0 R >> >>\nendobj\n",
        page_ref.num, page_ref.gen
    );
    Ok(WrittenAnnotation {
        object_num,
        appearance_num,
        rect,
        body,
        appearance,
        resources,
    })
}

fn color_str(color: [f64; 3]) -> String {
    format!(
        "{:.3} {:.3} {:.3}",
        color[0].clamp(0.0, 1.0),
        color[1].clamp(0.0, 1.0),
        color[2].clamp(0.0, 1.0)
    )
}

fn check_rect(rect: &[f64; 4], what: &str) -> Result<()> {
    if rect.iter().any(|value| !value.is_finite()) || rect[2] <= rect[0] || rect[3] <= rect[1] {
        return Err(SignError::InvalidPdf(format!(
            "{what} requires a finite non-empty rectangle"
        )));
    }
    Ok(())
}

fn rect_str(rect: &[f64; 4]) -> String {
    format!(
        "[{:.3} {:.3} {:.3} {:.3}]",
        rect[0], rect[1], rect[2], rect[3]
    )
}

fn markup_annotation(
    subtype: &str,
    quads: &[[f64; 8]],
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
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

    let default_color = match subtype {
        "Highlight" => [1.0, 0.88, 0.0],
        "Underline" => [0.05, 0.3, 0.9],
        _ => [0.85, 0.12, 0.12],
    };
    let color = color_str(color.unwrap_or(default_color));
    let color_operator = if subtype == "Highlight" { "rg" } else { "RG" };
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
    let extra = format!(
        "/Subtype /{subtype} /Rect {} /QuadPoints [{quad_values}] /C [{color}] /CA {opacity:.2} /F 4",
        rect_str(&bounds)
    );
    let appearance = format!(
        "q\n1 0 0 1 {:.3} {:.3} cm\n{drawing}Q",
        -bounds[0], -bounds[1]
    );
    Ok((bounds, appearance, extra))
}

fn ink_annotation(
    points: &[[f64; 2]],
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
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
    let color = color_str(color.unwrap_or([0.05, 0.3, 0.9]));
    let mut drawing = format!("{color} RG\n2 w\n1 J\n1 j\n");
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
    let extra = format!(
        "/Subtype /Ink /Rect {} /InkList [[{point_list}]] /C [{color}] /BS << /W 2 /S /S >> /F 4",
        rect_str(&bounds)
    );
    Ok((bounds, drawing, extra))
}

fn text_note_annotation(rect: &[f64; 4], contents: &str) -> Result<([f64; 4], String, String)> {
    check_rect(rect, "text note")?;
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
        "/Subtype /Text /Rect {} /Contents {} /Name /Comment /C [1 0.90 0.38] /Open false /F 4",
        rect_str(rect),
        pdf_utf16_hex(contents)
    );
    Ok((*rect, drawing, extra))
}

fn square_annotation(
    rect: &[f64; 4],
    width: f64,
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
    check_rect(rect, "rectangle annotation")?;
    let w = if width.is_finite() {
        width.clamp(0.5, 12.0)
    } else {
        2.0
    };
    let color = color_str(color.unwrap_or([0.85, 0.12, 0.12]));
    let bw = rect[2] - rect[0];
    let bh = rect[3] - rect[1];
    let half = w / 2.0;
    let drawing = format!(
        "{color} RG\n{w:.3} w\n0 j\n{half:.3} {half:.3} {:.3} {:.3} re S\n",
        (bw - w).max(0.0),
        (bh - w).max(0.0)
    );
    let extra = format!(
        "/Subtype /Square /Rect {} /C [{color}] /BS << /W {w:.3} /S /S >> /F 4",
        rect_str(rect)
    );
    Ok((*rect, drawing, extra))
}

fn arrow_annotation(
    start: [f64; 2],
    end: [f64; 2],
    width: f64,
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
    if start.iter().chain(end.iter()).any(|v| !v.is_finite()) {
        return Err(SignError::InvalidPdf(
            "arrow requires finite end points".to_string(),
        ));
    }
    let (dx, dy) = (end[0] - start[0], end[1] - start[1]);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        return Err(SignError::InvalidPdf("arrow is too short".to_string()));
    }
    let w = if width.is_finite() {
        width.clamp(0.5, 12.0)
    } else {
        2.0
    };
    let head = (w * 4.0 + 6.0).min(len * 0.6);
    let (ux, uy) = (dx / len, dy / len);
    let (px, py) = (-uy, ux);
    let back = [end[0] - ux * head, end[1] - uy * head];
    let wing = head * 0.5;
    let left = [back[0] + px * wing, back[1] + py * wing];
    let right = [back[0] - px * wing, back[1] - py * wing];

    let pad = w + 1.0;
    let xs = [start[0], end[0], left[0], right[0]];
    let ys = [start[1], end[1], left[1], right[1]];
    let bounds = [
        xs.iter().copied().fold(f64::INFINITY, f64::min) - pad,
        ys.iter().copied().fold(f64::INFINITY, f64::min) - pad,
        xs.iter().copied().fold(f64::NEG_INFINITY, f64::max) + pad,
        ys.iter().copied().fold(f64::NEG_INFINITY, f64::max) + pad,
    ];
    let color = color_str(color.unwrap_or([0.85, 0.12, 0.12]));
    let p = |pt: [f64; 2]| format!("{:.3} {:.3}", pt[0] - bounds[0], pt[1] - bounds[1]);
    let drawing = format!(
        "{color} RG\n{w:.3} w\n1 J\n1 j\n{} m {} l S\n{} m {} l {} l S\n",
        p(start),
        p(end),
        p(left),
        p(end),
        p(right)
    );
    let extra = format!(
        "/Subtype /Line /Rect {} /L [{:.3} {:.3} {:.3} {:.3}] /LE [/None /OpenArrow] /C [{color}] /BS << /W {w:.3} /S /S >> /F 4",
        rect_str(&bounds),
        start[0],
        start[1],
        end[0],
        end[1]
    );
    Ok((bounds, drawing, extra))
}

fn free_text_annotation(
    rect: &[f64; 4],
    text: &str,
    font_size: f64,
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
    check_rect(rect, "text box")?;
    if text.trim().is_empty() {
        return Err(SignError::InvalidPdf("text box is empty".to_string()));
    }
    let fs = if font_size.is_finite() {
        font_size.clamp(6.0, 72.0)
    } else {
        12.0
    };
    let color = color_str(color.unwrap_or([0.0, 0.0, 0.0]));
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    let pad = 2.0;
    let lines = wrap_lines(text, (width - pad * 2.0) as f32, fs as f32);
    let leading = fs * 1.2;
    let mut drawing = format!("BT\n/Helv {fs:.2} Tf\n{color} rg\n");
    let mut y = height - pad - fs;
    for (i, line) in lines.iter().enumerate() {
        if y < -fs * 0.2 {
            break;
        }
        if i == 0 {
            drawing.push_str(&format!("{pad:.3} {y:.3} Td\n"));
        } else {
            drawing.push_str(&format!("0 {:.3} Td\n", -leading));
        }
        drawing.push_str(&format!("({}) Tj\n", encode_winansi_literal(line)));
        y -= leading;
    }
    drawing.push_str("ET\n");
    let extra = format!(
        "/Subtype /FreeText /Rect {} /Contents {} /DA (/Helv {fs:.2} Tf {color} rg) /Q 0 /BS << /W 0 >> /F 4",
        rect_str(rect),
        pdf_utf16_hex(text)
    );
    Ok((*rect, drawing, extra))
}

fn stamp_annotation(
    rect: &[f64; 4],
    name: &str,
    label: &str,
    subtitle: Option<&str>,
    color: Option<[f64; 3]>,
) -> Result<([f64; 4], String, String)> {
    check_rect(rect, "stamp")?;
    let c = color.unwrap_or([0.1, 0.55, 0.25]);
    let color = color_str(c);
    let width = rect[2] - rect[0];
    let height = rect[3] - rect[1];
    let border = (height * 0.06).clamp(1.0, 4.0);
    let radius = (height * 0.18).min(width * 0.2);
    let inset = border / 2.0 + 0.5;
    let (x0, y0, x1, y1) = (inset, inset, width - inset, height - inset);
    let k = radius * 0.5523;
    let mut drawing = format!("{color} RG\n{color} rg\n{border:.3} w\n");
    drawing.push_str(&format!(
        "{:.3} {y0:.3} m {:.3} {y0:.3} l {:.3} {y0:.3} {x1:.3} {:.3} {x1:.3} {:.3} c \
         {x1:.3} {:.3} l {x1:.3} {:.3} {:.3} {y1:.3} {:.3} {y1:.3} c \
         {:.3} {y1:.3} l {:.3} {y1:.3} {x0:.3} {:.3} {x0:.3} {:.3} c \
         {x0:.3} {:.3} l {x0:.3} {:.3} {:.3} {y0:.3} {:.3} {y0:.3} c h S\n",
        x0 + radius,
        x1 - radius,
        x1 - radius + k,
        y0 + radius - k,
        y0 + radius,
        y1 - radius,
        y1 - radius + k,
        x1 - radius + k,
        x1 - radius,
        x0 + radius,
        x0 + radius - k,
        y1 - radius + k,
        y1 - radius,
        y0 + radius,
        y0 + radius - k,
        x0 + radius - k,
        x0 + radius,
    ));
    let label = label.trim();
    let inner_w = (width - border * 2.0 - 8.0).max(4.0) as f32;
    let has_sub = subtitle.is_some_and(|s| !s.trim().is_empty());
    let label_max_h = if has_sub { height * 0.5 } else { height * 0.62 };
    let mut fs = label_max_h as f32;
    let label_w = approx_text_width(label, 1.0) * 1.08;
    if label_w > 0.0 {
        fs = fs.min(inner_w / label_w);
    }
    let fs = fs.max(4.0) as f64;
    let label_tw = approx_text_width(label, fs as f32) as f64 * 1.08;
    let label_y = if has_sub {
        height * 0.5
    } else {
        (height - fs * 0.72) / 2.0
    };
    drawing.push_str(&format!(
        "BT\n/HeBo {fs:.2} Tf\n{:.3} {label_y:.3} Td\n({}) Tj\nET\n",
        ((width - label_tw) / 2.0).max(border + 2.0),
        encode_winansi_literal(label)
    ));
    if let Some(sub) = subtitle.map(str::trim).filter(|s| !s.is_empty()) {
        let mut sfs = (height * 0.2) as f32;
        let sw = approx_text_width(sub, 1.0);
        if sw > 0.0 {
            sfs = sfs.min(inner_w / sw);
        }
        let sfs = sfs.max(3.0) as f64;
        let sub_tw = approx_text_width(sub, sfs as f32) as f64;
        drawing.push_str(&format!(
            "BT\n/Helv {sfs:.2} Tf\n{:.3} {:.3} Td\n({}) Tj\nET\n",
            ((width - sub_tw) / 2.0).max(border + 2.0),
            height * 0.2,
            encode_winansi_literal(sub)
        ));
    }
    let extra = format!(
        "/Subtype /Stamp /Rect {} /Name /{} /C [{color}] /Contents {} /F 4",
        rect_str(rect),
        escape_pdf_name(name),
        pdf_utf16_hex(label)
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

pub(crate) fn escape_pdf_name(value: &str) -> String {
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
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::Highlight {
                        quads: vec![[40.0, 500.0, 120.0, 500.0, 40.0, 480.0, 120.0, 480.0]],
                    },
                ),
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::Underline {
                        quads: vec![[40.0, 470.0, 120.0, 470.0, 40.0, 450.0, 120.0, 450.0]],
                    },
                ),
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::StrikeOut {
                        quads: vec![[40.0, 440.0, 120.0, 440.0, 40.0, 420.0, 120.0, 420.0]],
                    },
                ),
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::Ink {
                        points: vec![[50.0, 450.0], [75.0, 430.0]],
                    },
                ),
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::TextNote {
                        rect: [90.0, 400.0, 110.0, 420.0],
                        contents: "Nota útil".to_string(),
                    },
                ),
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
        let invalid = PdfAnnotation::new(
            0,
            PdfAnnotationKind::Ink {
                points: vec![[f64::NAN, 1.0], [2.0, 3.0]],
            },
        );
        assert!(add_annotations(&pdf, &[invalid]).is_err());
    }

    #[test]
    fn preserves_previous_annotations_across_incremental_saves() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let first = add_annotations(
            &pdf,
            &[PdfAnnotation::new(
                0,
                PdfAnnotationKind::TextNote {
                    rect: [20.0, 20.0, 40.0, 40.0],
                    contents: "Primera".to_string(),
                },
            )],
        )
        .unwrap();
        let second = add_annotations(
            &first,
            &[PdfAnnotation::new(
                0,
                PdfAnnotationKind::TextNote {
                    rect: [50.0, 20.0, 70.0, 40.0],
                    contents: "Segunda".to_string(),
                },
            )],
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

    #[test]
    fn writes_shapes_text_boxes_and_stamps_with_author_and_color() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let mut square = PdfAnnotation::new(
            0,
            PdfAnnotationKind::Square {
                rect: [20.0, 20.0, 120.0, 80.0],
                width: 2.0,
            },
        );
        square.color = Some([0.0, 0.0, 1.0]);
        square.author = Some("Ana Pérez".to_string());
        let annotations = [
            square,
            PdfAnnotation::new(
                0,
                PdfAnnotationKind::Arrow {
                    start: [150.0, 100.0],
                    end: [250.0, 200.0],
                    width: 2.0,
                },
            ),
            PdfAnnotation::new(
                0,
                PdfAnnotationKind::FreeText {
                    rect: [20.0, 300.0, 200.0, 360.0],
                    text: "Revisar cifra".to_string(),
                    font_size: 12.0,
                },
            ),
            PdfAnnotation::new(
                0,
                PdfAnnotationKind::Stamp {
                    rect: [200.0, 450.0, 360.0, 510.0],
                    name: "Approved".to_string(),
                    label: "APROBADO".to_string(),
                    subtitle: Some("Ana · 2024-01-01".to_string()),
                },
            ),
        ];
        let output = add_annotations(&pdf, &annotations).unwrap();
        let doc = Document::from_bytes(Arc::new(output)).unwrap();
        let listed = list_annotations(&doc);
        let subtypes: Vec<_> = listed.iter().map(|a| a.subtype.as_str()).collect();
        assert_eq!(subtypes, ["Square", "Line", "FreeText", "Stamp"]);
        assert_eq!(listed[0].author.as_deref(), Some("Ana Pérez"));
        assert!(listed[0].modified.is_some());
        assert_eq!(listed[2].contents.as_deref(), Some("Revisar cifra"));
        assert!(listed
            .iter()
            .all(|a| a.obj_ref.is_some() && a.rect.is_some()));
        let pixmap = doc.render_page_size(0, 400, 600, 0).unwrap();
        assert!(pixmap
            .data
            .chunks_exact(4)
            .any(|pixel| pixel != [255, 255, 255, 255]));
    }

    #[test]
    fn removes_selected_annotations_incrementally() {
        let pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let with_notes = add_annotations(
            &pdf,
            &[
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::TextNote {
                        rect: [20.0, 20.0, 40.0, 40.0],
                        contents: "Borrar".to_string(),
                    },
                ),
                PdfAnnotation::new(
                    0,
                    PdfAnnotationKind::TextNote {
                        rect: [60.0, 20.0, 80.0, 40.0],
                        contents: "Mantener".to_string(),
                    },
                ),
            ],
        )
        .unwrap();
        let doc = Document::from_bytes(Arc::new(with_notes.clone())).unwrap();
        let listed = list_annotations(&doc);
        let target = listed
            .iter()
            .find(|a| a.contents.as_deref() == Some("Borrar"))
            .unwrap();
        let output = remove_annotations(&with_notes, &[(0, target.obj_ref.unwrap())]).unwrap();
        assert!(output.starts_with(&with_notes));
        let doc = Document::from_bytes(Arc::new(output)).unwrap();
        let remaining = list_annotations(&doc);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].contents.as_deref(), Some("Mantener"));
    }
}
