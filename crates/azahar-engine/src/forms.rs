//! Extraction of standard AcroForm fields and their widget locations.

use std::collections::{HashMap, HashSet};

use crate::document::Document;
use crate::links::normalize_pdf_rect;
use crate::object::{ObjRef, PdfObject};

const MAX_FORM_FIELDS: usize = 4096;
const MAX_FORM_WIDGETS: usize = 16_384;
const MAX_FORM_NODES: usize = 32_768;
const MAX_FIELD_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormChoiceOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormFieldKind {
    Text {
        multiline: bool,
        password: bool,
        max_len: Option<usize>,
    },
    CheckBox,
    Radio {
        no_toggle_to_off: bool,
    },
    Choice {
        options: Vec<FormChoiceOption>,
        combo: bool,
        editable: bool,
        multi_select: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormFieldValue {
    Text(String),
    CheckBox(bool),
    Radio(Option<String>),
    Choice(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormWidget {
    pub page_idx: usize,
    /// Normalized `[x0, y0, x1, y1]` in top-left page coordinates.
    pub rect: [f32; 4],
    /// Widget `[width, height]` in PDF points.
    pub size_pt: [f32; 2],
    pub object_ref: Option<ObjRef>,
    /// The non-`Off` appearance state used by check boxes and radio buttons.
    pub export_value: String,
    /// Optional RGB background color (`0.0..=1.0`) from `/MK /BG`.
    pub bg_color: Option<[f32; 3]>,
    /// Optional RGB border color (`0.0..=1.0`) from `/MK /BC`.
    pub border_color: Option<[f32; 3]>,
    /// Border thickness in PDF points from `/BS /W`.
    pub border_width_pt: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    pub name: String,
    /// Human-readable label/tooltip from `/TU`, if present.
    pub tooltip: Option<String>,
    /// The field dictionary to update when saving values.
    pub object_ref: ObjRef,
    pub kind: FormFieldKind,
    pub value: FormFieldValue,
    pub initial_value: FormFieldValue,
    /// Default font size in PDF points from `/DA` (`None` means auto-size).
    pub font_size_pt: Option<f32>,
    /// Default RGB text color (`0.0..=1.0`) from `/DA`.
    pub text_color: Option<[f32; 3]>,
    /// Text alignment from `/Q`: `0` = left, `1` = center, `2` = right.
    pub alignment: u8,
    pub widgets: Vec<FormWidget>,
}

impl FormField {
    /// Human-friendly label (`/TU` if present, otherwise `/T`).
    pub fn display_label(&self) -> &str {
        self.tooltip
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
    }

    /// True if a `/Ch` widget should be presented as a scrollable list box rather than a
    /// single-line dropdown combo box. Honors ISO 32000 `Combo` flag (`!combo`) and also treats
    /// tall multi-option non-editable choice boxes as list boxes.
    pub fn widget_is_listbox(&self, widget: &FormWidget) -> bool {
        match &self.kind {
            FormFieldKind::Choice {
                options,
                combo,
                editable,
                ..
            } => {
                if !*combo {
                    return true;
                }
                if *editable || options.len() < 2 {
                    return false;
                }
                let fs = self.font_size_pt.unwrap_or(11.0).clamp(6.0, 24.0);
                widget.size_pt[1] >= (fs * 4.5).max(56.0)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Default)]
struct InheritedField {
    name: String,
    tooltip: Option<String>,
    field_ref: Option<ObjRef>,
    field_type: Option<String>,
    flags: i64,
    value: Option<PdfObject>,
    selected_indices: Vec<usize>,
    max_len: Option<usize>,
    options: Vec<FormChoiceOption>,
    default_appearance: Option<String>,
    alignment: u8,
}

/// Extract editable AcroForm fields. XFA and signature fields are not returned.
pub fn extract_form_fields(doc: &Document) -> Vec<FormField> {
    let Ok(catalog) = doc.catalog() else {
        return Vec::new();
    };
    let Some(acroform_obj) = catalog.dict_get("AcroForm") else {
        return Vec::new();
    };
    let Ok(acroform) = doc.resolve(acroform_obj) else {
        return Vec::new();
    };
    if acroform.dict_get("XFA").is_some() {
        return Vec::new();
    }
    let Some(fields_obj) = acroform.dict_get("Fields") else {
        return Vec::new();
    };
    let Ok(PdfObject::Array(root_fields)) = doc.resolve(fields_obj) else {
        return Vec::new();
    };

    let mut root_inherited = InheritedField::default();
    if let Some(da_obj) = acroform.dict_get("DA") {
        root_inherited.default_appearance = text_value(doc, da_obj);
    }
    if let Some(q) = acroform
        .dict_get("Q")
        .and_then(|v| doc.resolve(v).ok())
        .and_then(|v| v.as_int())
    {
        root_inherited.alignment = q.clamp(0, 2) as u8;
    }

    let mut page_refs = HashMap::new();
    let mut widget_pages = HashMap::new();
    for page_idx in 0..doc.page_count() {
        let Ok(page) = doc.page_info(page_idx) else {
            continue;
        };
        if let Some(page_ref) = page.obj_ref {
            page_refs.insert(page_ref, page_idx);
        }
        if let Some(annots_obj) = page.dict.get("Annots") {
            if let Ok(PdfObject::Array(annots)) = doc.resolve(annots_obj) {
                for annot in annots.iter().take(MAX_FORM_NODES) {
                    if let Some(widget_ref) = annot.as_ref() {
                        widget_pages.insert(widget_ref, page_idx);
                    }
                }
            }
        }
    }

    let mut fields = Vec::new();
    let mut field_indexes = HashMap::new();
    let mut visited = HashSet::new();
    let mut nodes_seen = 0;
    for field in root_fields.into_iter().take(MAX_FORM_NODES) {
        walk_field(
            doc,
            &field,
            root_inherited.clone(),
            &page_refs,
            &widget_pages,
            &mut fields,
            &mut field_indexes,
            &mut visited,
            &mut nodes_seen,
            0,
        );
    }
    fields.retain(|field| !field.widgets.is_empty());
    fields
}

#[allow(clippy::too_many_arguments)]
fn walk_field(
    doc: &Document,
    field_obj: &PdfObject,
    mut inherited: InheritedField,
    page_refs: &HashMap<ObjRef, usize>,
    widget_pages: &HashMap<ObjRef, usize>,
    fields: &mut Vec<FormField>,
    field_indexes: &mut HashMap<ObjRef, usize>,
    visited: &mut HashSet<ObjRef>,
    nodes_seen: &mut usize,
    depth: usize,
) {
    if depth >= MAX_FIELD_DEPTH || fields.len() >= MAX_FORM_FIELDS || *nodes_seen >= MAX_FORM_NODES
    {
        return;
    }
    *nodes_seen += 1;
    let node_ref = field_obj.as_ref();
    if node_ref.is_some_and(|reference| !visited.insert(reference)) {
        return;
    }
    let Ok(node) = doc.resolve(field_obj) else {
        return;
    };
    let Some(dict) = node.as_dict() else {
        return;
    };

    let is_widget = dict
        .get("Subtype")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.as_name().map(str::to_string))
        .as_deref()
        == Some("Widget");
    let has_own_name = dict.contains_key("T");
    if let Some(partial_name) = dict.get("T").and_then(|value| text_value(doc, value)) {
        if inherited.name.is_empty() {
            inherited.name = partial_name;
        } else {
            inherited.name.push('.');
            inherited.name.push_str(&partial_name);
        }
    }
    if let Some(tu) = dict.get("TU").and_then(|value| text_value(doc, value)) {
        if !tu.is_empty() {
            inherited.tooltip = Some(tu);
        }
    }
    if let Some(field_type) = dict
        .get("FT")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.as_name().map(str::to_string))
    {
        inherited.field_type = Some(field_type);
    }
    if let Some(flags) = dict
        .get("Ff")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.as_int())
    {
        inherited.flags = flags;
    }
    if let Some(value) = dict.get("V") {
        inherited.value = doc.resolve(value).ok();
    }
    if let Some(indices_obj) = dict.get("I") {
        if let Ok(PdfObject::Array(arr)) = doc.resolve(indices_obj) {
            inherited.selected_indices = arr
                .iter()
                .filter_map(|v| doc.resolve(v).ok())
                .filter_map(|v| v.as_int())
                .filter(|&i| i >= 0)
                .map(|i| i as usize)
                .collect();
        }
    }
    if let Some(max_len) = dict
        .get("MaxLen")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.as_int())
        .filter(|value| *value > 0)
    {
        inherited.max_len = Some(max_len as usize);
    }
    if let Some(options_obj) = dict.get("Opt") {
        inherited.options = parse_options(doc, options_obj);
    }
    if let Some(da_obj) = dict.get("DA") {
        if let Some(da) = text_value(doc, da_obj) {
            inherited.default_appearance = Some(da);
        }
    }
    if let Some(q) = dict
        .get("Q")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.as_int())
    {
        inherited.alignment = q.clamp(0, 2) as u8;
    }

    // Any node declaring its own `/T` (even a merged widget+field under a grouping parent)
    // owns its own field dictionary; otherwise inherit the parent field_ref.
    if has_own_name || (!is_widget && dict.contains_key("FT")) {
        inherited.field_ref = node_ref.or(inherited.field_ref);
    }
    if inherited.field_ref.is_none() {
        inherited.field_ref = node_ref;
    }

    let field_type = inherited.field_type.as_deref().unwrap_or("");
    let supported = inherited.flags & 1 == 0
        && match field_type {
            "Tx" | "Ch" => true,
            "Btn" => inherited.flags & (1 << 16) == 0,
            _ => false,
        };
    if supported && !inherited.name.is_empty() {
        if let Some(field_ref) = inherited.field_ref {
            let index = if let Some(index) = field_indexes.get(&field_ref) {
                *index
            } else {
                if fields.len() >= MAX_FORM_FIELDS {
                    return;
                }
                let kind = make_kind(
                    field_type,
                    inherited.flags,
                    inherited.max_len,
                    &inherited.options,
                );
                let as_fallback = dict
                    .get("AS")
                    .and_then(|v| doc.resolve(v).ok());
                let value = make_value(
                    doc,
                    &kind,
                    inherited.value.as_ref().or(as_fallback.as_ref()),
                    &inherited.selected_indices,
                );
                let (font_size_pt, text_color) = inherited
                    .default_appearance
                    .as_deref()
                    .map(parse_default_appearance)
                    .unwrap_or((None, None));
                let index = fields.len();
                fields.push(FormField {
                    name: inherited.name.clone(),
                    tooltip: inherited.tooltip.clone(),
                    object_ref: field_ref,
                    kind,
                    initial_value: value.clone(),
                    value,
                    font_size_pt,
                    text_color,
                    alignment: inherited.alignment,
                    widgets: Vec::new(),
                });
                field_indexes.insert(field_ref, index);
                index
            };

            if is_widget || dict.contains_key("Rect") {
                if fields[index].widgets.len() < MAX_FORM_WIDGETS {
                    // Check widget-level /AS fallback for radio buttons when parent lacked /V
                    if matches!(fields[index].kind, FormFieldKind::Radio { .. })
                        && matches!(fields[index].value, FormFieldValue::Radio(None))
                    {
                        if let Some(as_name) = dict
                            .get("AS")
                            .and_then(|v| doc.resolve(v).ok())
                            .and_then(|v| v.as_name().map(str::to_string))
                            .filter(|n| n != "Off")
                        {
                            fields[index].value = FormFieldValue::Radio(Some(as_name.clone()));
                            fields[index].initial_value = FormFieldValue::Radio(Some(as_name));
                        }
                    }

                    let page_idx = dict
                        .get("P")
                        .and_then(PdfObject::as_ref)
                        .and_then(|reference| page_refs.get(&reference).copied())
                        .or_else(|| {
                            node_ref.and_then(|reference| widget_pages.get(&reference).copied())
                        });
                    let raw_rect = dict
                        .get("Rect")
                        .and_then(|value| doc.resolve_rect(value));
                    let rect = raw_rect.and_then(|rect| {
                        let page_idx = page_idx?;
                        let page = doc.page_info(page_idx).ok()?;
                        normalize_pdf_rect(&page, rect)
                    });
                    if let (Some(page_idx), Some(rect), Some(raw_rect)) = (page_idx, rect, raw_rect)
                    {
                        let size_pt = [
                            (raw_rect[2] - raw_rect[0]).abs() as f32,
                            (raw_rect[3] - raw_rect[1]).abs() as f32,
                        ];
                        let (bg_color, border_color) = parse_mk_colors(doc, dict);
                        let border_width_pt = parse_border_width(doc, dict, border_color.is_some());
                        fields[index].widgets.push(FormWidget {
                            page_idx,
                            rect,
                            size_pt,
                            object_ref: node_ref,
                            export_value: widget_export_value(doc, dict),
                            bg_color,
                            border_color,
                            border_width_pt,
                        });
                    }
                }
            }
        }
    }

    if let Some(kids_obj) = dict.get("Kids") {
        if let Ok(PdfObject::Array(kids)) = doc.resolve(kids_obj) {
            for kid in kids {
                walk_field(
                    doc,
                    &kid,
                    inherited.clone(),
                    page_refs,
                    widget_pages,
                    fields,
                    field_indexes,
                    visited,
                    nodes_seen,
                    depth + 1,
                );
            }
        }
    }
}

fn make_kind(
    field_type: &str,
    flags: i64,
    max_len: Option<usize>,
    options: &[FormChoiceOption],
) -> FormFieldKind {
    match field_type {
        "Tx" => FormFieldKind::Text {
            multiline: flags & (1 << 12) != 0,
            password: flags & (1 << 13) != 0,
            max_len,
        },
        "Btn" if flags & (1 << 15) != 0 => FormFieldKind::Radio {
            no_toggle_to_off: flags & (1 << 14) != 0,
        },
        "Btn" => FormFieldKind::CheckBox,
        "Ch" => FormFieldKind::Choice {
            options: options.to_vec(),
            combo: flags & (1 << 17) != 0,
            editable: flags & (1 << 18) != 0,
            multi_select: flags & (1 << 21) != 0,
        },
        _ => unreachable!("only supported form field types are passed here"),
    }
}

fn make_value(
    doc: &Document,
    kind: &FormFieldKind,
    value: Option<&PdfObject>,
    selected_indices: &[usize],
) -> FormFieldValue {
    match kind {
        FormFieldKind::Text { .. } => {
            let raw = value
                .and_then(PdfObject::as_text_string)
                .unwrap_or_default();
            // PDF multiline text values frequently use CR (`\r`) or CRLF (`\r\n`) line breaks.
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            FormFieldValue::Text(normalized)
        }
        FormFieldKind::CheckBox => FormFieldValue::CheckBox(
            value
                .and_then(PdfObject::as_name)
                .is_some_and(|name| name != "Off"),
        ),
        FormFieldKind::Radio { .. } => FormFieldValue::Radio(
            value
                .and_then(PdfObject::as_name)
                .filter(|name| *name != "Off")
                .map(str::to_string),
        ),
        FormFieldKind::Choice { options, .. } => {
            let mut values = match value {
                Some(PdfObject::Array(values)) => values
                    .iter()
                    .take(MAX_FORM_WIDGETS)
                    .filter_map(|value| doc.resolve(value).ok())
                    .filter_map(|value| choice_value(&value))
                    .collect::<Vec<_>>(),
                Some(value) => choice_value(value).into_iter().collect(),
                None => Vec::new(),
            };
            if values.is_empty() && !selected_indices.is_empty() {
                for &idx in selected_indices {
                    if let Some(opt) = options.get(idx) {
                        values.push(opt.value.clone());
                    }
                }
            }
            FormFieldValue::Choice(values)
        }
    }
}

fn parse_default_appearance(da: &str) -> (Option<f32>, Option<[f32; 3]>) {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    let mut font_size = None;
    let mut color = None;
    for (i, &tok) in tokens.iter().enumerate() {
        match tok {
            "Tf" if i >= 1 => {
                if let Ok(sz) = tokens[i - 1].parse::<f32>() {
                    if sz.is_finite() && sz > 0.0 {
                        font_size = Some(sz.clamp(4.0, 72.0));
                    }
                }
            }
            "g" if i >= 1 => {
                if let Ok(g) = tokens[i - 1].parse::<f32>() {
                    let g = g.clamp(0.0, 1.0);
                    color = Some([g, g, g]);
                }
            }
            "rg" if i >= 3 => {
                if let (Ok(r), Ok(g), Ok(b)) = (
                    tokens[i - 3].parse::<f32>(),
                    tokens[i - 2].parse::<f32>(),
                    tokens[i - 1].parse::<f32>(),
                ) {
                    color = Some([r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]);
                }
            }
            "k" if i >= 4 => {
                if let (Ok(c), Ok(m), Ok(y), Ok(k)) = (
                    tokens[i - 4].parse::<f32>(),
                    tokens[i - 3].parse::<f32>(),
                    tokens[i - 2].parse::<f32>(),
                    tokens[i - 1].parse::<f32>(),
                ) {
                    let c = c.clamp(0.0, 1.0);
                    let m = m.clamp(0.0, 1.0);
                    let y = y.clamp(0.0, 1.0);
                    let k = k.clamp(0.0, 1.0);
                    color = Some([(1.0 - c) * (1.0 - k), (1.0 - m) * (1.0 - k), (1.0 - y) * (1.0 - k)]);
                }
            }
            _ => {}
        }
    }
    (font_size, color)
}

fn parse_mk_colors(
    doc: &Document,
    dict: &crate::object::Dict,
) -> (Option<[f32; 3]>, Option<[f32; 3]>) {
    let Some(mk_obj) = dict.get("MK") else {
        return (None, None);
    };
    let Ok(mk) = doc.resolve(mk_obj) else {
        return (None, None);
    };
    let parse_color = |key: &str| -> Option<[f32; 3]> {
        let arr_obj = mk.dict_get(key)?;
        let PdfObject::Array(arr) = doc.resolve(arr_obj).ok()? else {
            return None;
        };
        let nums: Vec<f32> = arr
            .iter()
            .filter_map(|v| doc.resolve(v).ok())
            .filter_map(|v| v.as_f64())
            .map(|v| (v as f32).clamp(0.0, 1.0))
            .collect();
        match nums.as_slice() {
            [g] => Some([*g, *g, *g]),
            [r, g, b] => Some([*r, *g, *b]),
            [c, m, y, k] => Some([
                (1.0 - *c) * (1.0 - *k),
                (1.0 - *m) * (1.0 - *k),
                (1.0 - *y) * (1.0 - *k),
            ]),
            _ => None,
        }
    };
    (parse_color("BG"), parse_color("BC"))
}

fn parse_border_width(doc: &Document, dict: &crate::object::Dict, has_bc: bool) -> f32 {
    if let Some(bs_obj) = dict.get("BS") {
        if let Ok(bs) = doc.resolve(bs_obj) {
            if let Some(w) = bs
                .dict_get("W")
                .and_then(|v| doc.resolve(v).ok())
                .and_then(|v| v.as_f64())
            {
                return (w as f32).clamp(0.0, 12.0);
            }
        }
    }
    if has_bc {
        1.0
    } else {
        0.0
    }
}

fn widget_export_value(doc: &Document, dict: &crate::object::Dict) -> String {
    let appearance = dict
        .get("AP")
        .and_then(|value| doc.resolve(value).ok())
        .and_then(|value| value.dict_get("N").cloned())
        .and_then(|value| doc.resolve(&value).ok());
    if let Some(states) = appearance.as_ref().and_then(PdfObject::as_dict) {
        if let Some((name, _)) = states.iter().find(|(name, _)| name.as_str() != "Off") {
            return name.clone();
        }
    }
    dict.get("AS")
        .and_then(PdfObject::as_name)
        .filter(|name| *name != "Off")
        .unwrap_or("Yes")
        .to_string()
}

fn parse_options(doc: &Document, options_obj: &PdfObject) -> Vec<FormChoiceOption> {
    let Ok(options) = doc.resolve(options_obj) else {
        return Vec::new();
    };
    let Some(options) = options.as_array() else {
        return Vec::new();
    };
    options
        .iter()
        .filter_map(|option| {
            let option = doc.resolve(option).ok()?;
            if let Some(pair) = option.as_array() {
                let value = pair.first().and_then(|value| text_value(doc, value))?;
                let label = pair
                    .get(1)
                    .and_then(|value| text_value(doc, value))
                    .unwrap_or_else(|| value.clone());
                Some(FormChoiceOption { value, label })
            } else {
                let value = text_value(doc, &option)?;
                Some(FormChoiceOption {
                    label: value.clone(),
                    value,
                })
            }
        })
        .collect()
}

fn text_value(doc: &Document, value: &PdfObject) -> Option<String> {
    let resolved = doc.resolve(value).ok()?;
    resolved
        .as_text_string()
        .or_else(|| resolved.as_name().map(str::to_string))
}

fn choice_value(value: &PdfObject) -> Option<String> {
    value
        .as_text_string()
        .or_else(|| value.as_name().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_simple_pdf, Document};
    use std::sync::Arc;

    fn form_pdf() -> Vec<u8> {
        let mut pdf = build_simple_pdf(400.0, 600.0, b"");
        let xref_start = pdf
            .windows(8)
            .rposition(|window| window == b"xref\n0 6")
            .unwrap();
        pdf.truncate(xref_start);

        let objects = [
            (
                6,
                b"<< /FT /Tx /T (Personal) /V (Ana) /Kids [7 0 R] >>".as_slice(),
            ),
            (
                7,
                b"<< /Type /Annot /Subtype /Widget /Parent 6 0 R /P 3 0 R /Rect [20 520 180 548] >>".as_slice(),
            ),
            (
                8,
                b"<< /FT /Btn /T (Accept) /V /Yes /Rect [20 480 34 494] /Subtype /Widget /P 3 0 R /AP << /N << /Yes 9 0 R /Off 10 0 R >> >> >>".as_slice(),
            ),
            (
                11,
                b"<< /FT /Btn /T (Plan) /Ff 32768 /V /Pro /Kids [12 0 R 13 0 R] >>".as_slice(),
            ),
            (
                12,
                b"<< /Type /Annot /Subtype /Widget /Parent 11 0 R /P 3 0 R /Rect [20 440 34 454] /AP << /N << /Pro 14 0 R /Off 15 0 R >> >> >>".as_slice(),
            ),
            (
                13,
                b"<< /Type /Annot /Subtype /Widget /Parent 11 0 R /P 3 0 R /Rect [20 420 34 434] /AP << /N << /Basic 16 0 R /Off 17 0 R >> >> >>".as_slice(),
            ),
            (
                18,
                b"<< /FT /Ch /T (Color) /Ff 131072 /V (blue) /Opt [(red) (blue)] /Rect [20 380 160 408] /Subtype /Widget /P 3 0 R >>".as_slice(),
            ),
        ];
        let mut offsets = Vec::new();
        for (number, body) in objects {
            offsets.push((number, pdf.len()));
            pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let fields = pdf.len();
        pdf.extend_from_slice(b"19 0 obj\n<< /Fields [6 0 R 8 0 R 11 0 R 18 0 R] >>\nendobj\n");
        offsets.push((19, fields));
        let page = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [7 0 R 8 0 R 12 0 R 13 0 R 18 0 R] >>\nendobj\n");
        offsets.push((3, page));
        let catalog = pdf.len();
        pdf.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm 19 0 R >>\nendobj\n",
        );
        offsets.push((1, catalog));

        let xref = pdf.len();
        offsets.sort_by_key(|(number, _)| *number);
        pdf.extend_from_slice(b"xref\n");
        for (number, offset) in offsets {
            pdf.extend_from_slice(format!("{number} 1\n{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 20 /Root 1 0 R /Prev {xref_start} >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn extracts_inherited_text_checkbox_radio_and_choice_fields() {
        let doc = Document::from_bytes(Arc::new(form_pdf())).unwrap();
        let fields = extract_form_fields(&doc);
        assert_eq!(fields.len(), 4);

        let text = fields
            .iter()
            .find(|field| field.name == "Personal")
            .unwrap();
        assert_eq!(text.value, FormFieldValue::Text("Ana".to_string()));
        assert_eq!(text.widgets.len(), 1);
        assert!(matches!(text.kind, FormFieldKind::Text { .. }));

        let checkbox = fields.iter().find(|field| field.name == "Accept").unwrap();
        assert_eq!(checkbox.value, FormFieldValue::CheckBox(true));
        assert_eq!(checkbox.widgets[0].export_value, "Yes");

        let radio = fields.iter().find(|field| field.name == "Plan").unwrap();
        assert_eq!(radio.value, FormFieldValue::Radio(Some("Pro".to_string())));
        assert_eq!(radio.widgets.len(), 2);

        let choice = fields.iter().find(|field| field.name == "Color").unwrap();
        assert_eq!(
            choice.value,
            FormFieldValue::Choice(vec!["blue".to_string()])
        );
        assert!(matches!(
            &choice.kind,
            FormFieldKind::Choice {
                options,
                combo: true,
                ..
            } if options.len() == 2 && options[1].label == "blue"
        ));
        assert!(!choice.widget_is_listbox(&choice.widgets[0]));
    }

    #[test]
    fn parses_da_mk_listbox_and_distinct_sibling_named_widgets() {
        let (fs, col) = parse_default_appearance("/Helv 11 Tf .09 .2 .3 rg");
        assert_eq!(fs, Some(11.0));
        assert_eq!(col, Some([0.09, 0.2, 0.3]));

        let mut pdf = build_simple_pdf(400.0, 600.0, b"");
        let xref_start = pdf
            .windows(8)
            .rposition(|window| window == b"xref\n0 6")
            .unwrap();
        pdf.truncate(xref_start);
        let objects = [
            (
                6,
                b"<< /T (User) /FT /Tx /Kids [7 0 R 8 0 R] >>".as_slice(),
            ),
            (
                7,
                b"<< /Type /Annot /Subtype /Widget /Parent 6 0 R /T (First) /TU (First Name) /V (Line1\\rLine2) /DA (/Helv 10 Tf 0 0 0 rg) /MK << /BG [1 1 1] /BC [0.5 0.6 0.7] >> /BS << /W 0.8 >> /P 3 0 R /Rect [20 500 220 526] >>".as_slice(),
            ),
            (
                8,
                b"<< /Type /Annot /Subtype /Widget /Parent 6 0 R /T (Last) /V (Doe) /P 3 0 R /Rect [20 460 220 486] >>".as_slice(),
            ),
            (
                9,
                b"<< /Type /Annot /Subtype /Widget /FT /Ch /T (Area) /Ff 131072 /DA (/Helv 11 Tf 0 g) /Opt [(A) (B) (C)] /I [1] /P 3 0 R /Rect [20 200 220 320] >>".as_slice(),
            ),
        ];
        let mut offsets = Vec::new();
        for (number, body) in objects {
            offsets.push((number, pdf.len()));
            pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let form = pdf.len();
        pdf.extend_from_slice(b"10 0 obj\n<< /Fields [6 0 R 9 0 R] >>\nendobj\n");
        offsets.push((10, form));
        let page = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [7 0 R 8 0 R 9 0 R] >>\nendobj\n");
        offsets.push((3, page));
        let catalog = pdf.len();
        pdf.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm 10 0 R >>\nendobj\n",
        );
        offsets.push((1, catalog));
        let xref = pdf.len();
        offsets.sort_by_key(|(number, _)| *number);
        pdf.extend_from_slice(b"xref\n");
        for (number, offset) in offsets {
            pdf.extend_from_slice(format!("{number} 1\n{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 11 /Root 1 0 R /Prev {xref_start} >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );

        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let fields = extract_form_fields(&doc);
        assert_eq!(fields.len(), 3);
        let first = fields.iter().find(|f| f.name == "User.First").unwrap();
        let last = fields.iter().find(|f| f.name == "User.Last").unwrap();
        assert_ne!(first.object_ref, last.object_ref);
        assert_eq!(first.display_label(), "First Name");
        assert_eq!(first.value, FormFieldValue::Text("Line1\nLine2".to_string()));
        assert_eq!(first.font_size_pt, Some(10.0));
        assert_eq!(first.widgets[0].bg_color, Some([1.0, 1.0, 1.0]));
        assert_eq!(first.widgets[0].border_color, Some([0.5, 0.6, 0.7]));

        let area = fields.iter().find(|f| f.name == "Area").unwrap();
        assert_eq!(area.value, FormFieldValue::Choice(vec!["B".to_string()]));
        assert!(area.widget_is_listbox(&area.widgets[0]));
    }
}
