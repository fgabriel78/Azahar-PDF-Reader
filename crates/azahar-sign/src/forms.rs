//! Incremental updates for standard AcroForm field values and widget appearances.

use std::collections::BTreeMap;
use std::sync::Arc;

use azahar_engine::{
    Document, FormChoiceOption, FormField, FormFieldKind, FormFieldValue, FormWidget, ObjRef,
    PdfObject,
};

use crate::annotations::serialize_pdf_obj;
use crate::{Result, SignError};

/// Write modified AcroForm values (plus regenerated `/AP /N` appearance streams for modified
/// text and choice widgets) while preserving the original PDF bytes.
pub fn fill_form_fields(pdf_bytes: &[u8], fields: &[FormField]) -> Result<Vec<u8>> {
    let modified = fields
        .iter()
        .filter(|field| field.value != field.initial_value)
        .collect::<Vec<_>>();
    if modified.is_empty() {
        return Ok(pdf_bytes.to_vec());
    }

    let doc = Document::from_bytes(Arc::new(pdf_bytes.to_vec()))?;
    if doc.xref.trailer.contains_key("Encrypt") {
        return Err(SignError::InvalidPdf(
            "cannot fill forms in an encrypted PDF".to_string(),
        ));
    }
    let root_ref = doc
        .root_ref()
        .ok_or_else(|| SignError::InvalidPdf("missing trailer /Root".to_string()))?;

    let mut next_obj_num = doc.max_obj_num().saturating_add(1);
    let mut updates = BTreeMap::<ObjRef, azahar_engine::Dict>::new();
    let mut new_raw_objects = Vec::<(ObjRef, Vec<u8>)>::new();
    let mut helv_font_ref: Option<ObjRef> = None;

    let mut ensure_helv_font =
        |next_num: &mut u32, raw_objs: &mut Vec<(ObjRef, Vec<u8>)>| -> ObjRef {
            if let Some(r) = helv_font_ref {
                return r;
            }
            let r = ObjRef {
                num: *next_num,
                gen: 0,
            };
            *next_num = next_num.saturating_add(1);
            let font_dict = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec();
            raw_objs.push((r, font_dict));
            helv_font_ref = Some(r);
            r
        };

    for field in modified {
        {
            let dict = updated_dict(&doc, &mut updates, field.object_ref)?;
            dict.insert("V".to_string(), value_object(field)?);
            if let (FormFieldKind::Choice { options, .. }, FormFieldValue::Choice(selected)) =
                (&field.kind, &field.value)
            {
                let mut indices: Vec<PdfObject> = selected
                    .iter()
                    .filter_map(|val| {
                        options
                            .iter()
                            .position(|opt| &opt.value == val)
                            .map(|idx| PdfObject::Int(idx as i64))
                    })
                    .collect();
                if indices.is_empty() {
                    dict.remove("I");
                } else {
                    indices.sort_by_key(|o| o.as_int().unwrap_or(0));
                    indices.dedup_by_key(|o| o.as_int().unwrap_or(0));
                    dict.insert("I".to_string(), PdfObject::Array(indices));
                }
            }
        }

        for widget in &field.widgets {
            let Some(widget_ref) = widget.object_ref else {
                continue;
            };
            match &field.kind {
                FormFieldKind::CheckBox | FormFieldKind::Radio { .. } => {
                    let selected = match &field.value {
                        FormFieldValue::CheckBox(checked) => *checked,
                        FormFieldValue::Radio(value) => {
                            value.as_deref() == Some(&widget.export_value)
                        }
                        _ => false,
                    };
                    let state = if selected {
                        widget.export_value.as_str()
                    } else {
                        "Off"
                    };
                    updated_dict(&doc, &mut updates, widget_ref)?
                        .insert("AS".to_string(), PdfObject::Name(state.to_string()));
                }
                FormFieldKind::Text { .. } | FormFieldKind::Choice { .. } => {
                    let font_ref = ensure_helv_font(&mut next_obj_num, &mut new_raw_objects);
                    let stream_bytes = build_widget_appearance_stream(field, widget);
                    let ap_ref = ObjRef {
                        num: next_obj_num,
                        gen: 0,
                    };
                    next_obj_num = next_obj_num.saturating_add(1);
                    let w = widget.size_pt[0].max(1.0);
                    let h = widget.size_pt[1].max(1.0);
                    let mut ap_obj = format!(
                        "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 {w:.3} {h:.3}] \
                         /Resources << /ProcSet [/PDF /Text] /Font << /Helv {} {} R >> >> \
                         /Length {} >>\nstream\n",
                        font_ref.num,
                        font_ref.gen,
                        stream_bytes.len()
                    )
                    .into_bytes();
                    ap_obj.extend_from_slice(&stream_bytes);
                    ap_obj.extend_from_slice(b"\nendstream");
                    new_raw_objects.push((ap_ref, ap_obj));

                    let wdict = updated_dict(&doc, &mut updates, widget_ref)?;
                    let mut ap_dict = BTreeMap::new();
                    ap_dict.insert("N".to_string(), PdfObject::Ref(ap_ref));
                    wdict.insert("AP".to_string(), PdfObject::Dict(ap_dict));
                }
            }
        }
    }

    let mut catalog = doc
        .catalog()?
        .as_dict()
        .cloned()
        .ok_or_else(|| SignError::InvalidPdf("catalog is not a dictionary".to_string()))?;
    let acroform_obj = catalog
        .get("AcroForm")
        .cloned()
        .ok_or_else(|| SignError::InvalidPdf("missing /AcroForm dictionary".to_string()))?;
    match acroform_obj {
        PdfObject::Ref(acroform_ref) => {
            updated_dict(&doc, &mut updates, acroform_ref)?
                .insert("NeedAppearances".to_string(), PdfObject::Bool(true));
        }
        PdfObject::Dict(mut acroform) => {
            acroform.insert("NeedAppearances".to_string(), PdfObject::Bool(true));
            catalog.insert("AcroForm".to_string(), PdfObject::Dict(acroform));
            updates.insert(root_ref, catalog);
        }
        _ => {
            return Err(SignError::InvalidPdf(
                "/AcroForm is not a dictionary".to_string(),
            ));
        }
    }

    let size = next_obj_num;
    let mut output = pdf_bytes.to_vec();
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    let mut xref_entries = Vec::with_capacity(updates.len() + new_raw_objects.len());
    for (reference, dict) in updates {
        let offset = output.len();
        output.extend_from_slice(format!("{} {} obj\n", reference.num, reference.gen).as_bytes());
        output.extend_from_slice(serialize_pdf_obj(&PdfObject::Dict(dict)).as_bytes());
        output.extend_from_slice(b"\nendobj\n");
        xref_entries.push((reference, offset));
    }
    for (reference, body) in new_raw_objects {
        let offset = output.len();
        output.extend_from_slice(format!("{} {} obj\n", reference.num, reference.gen).as_bytes());
        output.extend_from_slice(&body);
        output.extend_from_slice(b"\nendobj\n");
        xref_entries.push((reference, offset));
    }
    xref_entries.sort_by_key(|(reference, _)| reference.num);

    let xref_offset = output.len();
    output.extend_from_slice(b"xref\n");
    for (reference, offset) in xref_entries {
        output.extend_from_slice(
            format!(
                "{} 1\n{offset:010} {:05} n \n",
                reference.num, reference.gen
            )
            .as_bytes(),
        );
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
            "trailer\n<< /Size {size} /Root {} {} R /Prev {}{trailer_extra} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            root_ref.num, root_ref.gen, doc.xref.last_startxref
        )
        .as_bytes(),
    );
    Ok(output)
}

fn updated_dict<'a>(
    doc: &Document,
    updates: &'a mut BTreeMap<ObjRef, azahar_engine::Dict>,
    reference: ObjRef,
) -> Result<&'a mut azahar_engine::Dict> {
    if !updates.contains_key(&reference) {
        let resolved = doc.resolve(&PdfObject::Ref(reference))?;
        let dict = resolved
            .as_dict()
            .cloned()
            .ok_or_else(|| SignError::InvalidPdf("form object is not a dictionary".to_string()))?;
        updates.insert(reference, dict);
    }
    Ok(updates
        .get_mut(&reference)
        .expect("inserted form dictionary"))
}

fn value_object(field: &FormField) -> Result<PdfObject> {
    match (&field.kind, &field.value) {
        (FormFieldKind::Text { .. }, FormFieldValue::Text(value)) => {
            Ok(PdfObject::Str(utf16be(value)))
        }
        (FormFieldKind::CheckBox, FormFieldValue::CheckBox(checked)) => {
            let value = if *checked {
                field
                    .widgets
                    .first()
                    .map(|widget| widget.export_value.as_str())
                    .filter(|value| !value.is_empty() && *value != "Off")
                    .unwrap_or("Yes")
            } else {
                "Off"
            };
            Ok(PdfObject::Name(value.to_string()))
        }
        (FormFieldKind::Radio { .. }, FormFieldValue::Radio(value)) => Ok(PdfObject::Name(
            value.clone().unwrap_or_else(|| "Off".to_string()),
        )),
        (FormFieldKind::Choice { multi_select, .. }, FormFieldValue::Choice(values)) => {
            if *multi_select {
                Ok(PdfObject::Array(
                    values
                        .iter()
                        .map(|value| PdfObject::Str(utf16be(value)))
                        .collect(),
                ))
            } else {
                Ok(PdfObject::Str(
                    values
                        .first()
                        .map_or_else(|| utf16be(""), |value| utf16be(value)),
                ))
            }
        }
        _ => Err(SignError::InvalidPdf(
            "form field value does not match its field type".to_string(),
        )),
    }
}

fn utf16be(value: &str) -> Vec<u8> {
    let mut bytes = vec![0xFE, 0xFF];
    for unit in value.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    bytes
}

fn build_widget_appearance_stream(field: &FormField, widget: &FormWidget) -> Vec<u8> {
    let w = widget.size_pt[0].max(1.0);
    let h = widget.size_pt[1].max(1.0);
    let bw = widget.border_width_pt.max(0.0);
    let mut s = String::new();

    if let Some([r, g, b]) = widget.bg_color {
        s.push_str(&format!("{r:.4} {g:.4} {b:.4} rg\n0 0 {w:.3} {h:.3} re f\n"));
    }
    if let Some([r, g, b]) = widget.border_color {
        if bw > 0.0 && w > bw && h > bw {
            let half = bw * 0.5;
            s.push_str(&format!(
                "{r:.4} {g:.4} {b:.4} RG\n{bw:.3} w\n{half:.3} {half:.3} {:.3} {:.3} re S\n",
                w - bw,
                h - bw
            ));
        }
    }

    let pad = (bw + 2.0).max(2.0);
    let inner_w = (w - pad * 2.0).max(1.0);
    let inner_h = (h - pad * 2.0).max(1.0);
    let [tr, tg, tb] = field.text_color.unwrap_or([0.09, 0.14, 0.21]);

    s.push_str("/Tx BMC\nq\n");
    s.push_str(&format!(
        "{pad:.3} {pad:.3} {inner_w:.3} {inner_h:.3} re W n\n"
    ));

    match (&field.kind, &field.value) {
        (
            FormFieldKind::Text {
                multiline,
                password,
                ..
            },
            FormFieldValue::Text(text),
        ) => {
            let display = if *password {
                "*".repeat(text.chars().count())
            } else {
                text.clone()
            };
            let fs = field
                .font_size_pt
                .unwrap_or_else(|| if *multiline { 10.0 } else { (inner_h * 0.62).clamp(7.0, 14.0) });
            if !display.is_empty() {
                if *multiline {
                    let lines = wrap_lines(&display, inner_w, fs);
                    let line_h = fs * 1.25;
                    let mut y = h - pad - fs * 0.95;
                    s.push_str(&format!("BT\n/Helv {fs:.2} Tf\n{tr:.4} {tg:.4} {tb:.4} rg\n"));
                    for line in lines {
                        if y < -line_h {
                            break;
                        }
                        let x = aligned_x(pad, inner_w, approx_text_width(&line, fs), field.alignment);
                        s.push_str(&format!(
                            "1 0 0 1 {x:.3} {y:.3} Tm\n({}) Tj\n",
                            encode_winansi_literal(&line)
                        ));
                        y -= line_h;
                    }
                    s.push_str("ET\n");
                } else {
                    let single = display.replace('\n', " ");
                    let x = aligned_x(pad, inner_w, approx_text_width(&single, fs), field.alignment);
                    let y = ((h - fs * 0.72) * 0.5).max(pad);
                    s.push_str(&format!(
                        "BT\n/Helv {fs:.2} Tf\n{tr:.4} {tg:.4} {tb:.4} rg\n\
                         1 0 0 1 {x:.3} {y:.3} Tm\n({}) Tj\nET\n",
                        encode_winansi_literal(&single)
                    ));
                }
            }
        }
        (FormFieldKind::Choice { options, .. }, FormFieldValue::Choice(selected)) => {
            let fs = field
                .font_size_pt
                .unwrap_or_else(|| (inner_h * 0.62).clamp(8.0, 12.0));
            if field.widget_is_listbox(widget) && !options.is_empty() {
                render_listbox_ap(&mut s, options, selected, w, h, pad, inner_w, fs, [tr, tg, tb]);
            } else {
                let display = selected
                    .iter()
                    .map(|val| {
                        options
                            .iter()
                            .find(|opt| &opt.value == val)
                            .map(|opt| opt.label.as_str())
                            .unwrap_or(val.as_str())
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if !display.is_empty() {
                    let x = aligned_x(pad, inner_w, approx_text_width(&display, fs), field.alignment);
                    let y = ((h - fs * 0.72) * 0.5).max(pad);
                    s.push_str(&format!(
                        "BT\n/Helv {fs:.2} Tf\n{tr:.4} {tg:.4} {tb:.4} rg\n\
                         1 0 0 1 {x:.3} {y:.3} Tm\n({}) Tj\nET\n",
                        encode_winansi_literal(&display)
                    ));
                }
            }
        }
        _ => {}
    }

    s.push_str("Q\nEMC\n");
    s.into_bytes()
}

#[allow(clippy::too_many_arguments)]
fn render_listbox_ap(
    s: &mut String,
    options: &[FormChoiceOption],
    selected: &[String],
    w: f32,
    h: f32,
    pad: f32,
    inner_w: f32,
    fs: f32,
    text_rgb: [f32; 3],
) {
    let row_h = (fs * 1.45).max(14.0);
    let visible_rows = (((h - pad * 2.0) / row_h).floor() as usize).max(1);
    let first_sel = options
        .iter()
        .position(|opt| selected.contains(&opt.value))
        .unwrap_or(0);
    let start_idx = if first_sel >= visible_rows {
        first_sel + 1 - visible_rows
    } else {
        0
    };
    let [tr, tg, tb] = text_rgb;
    for (vis_i, opt) in options.iter().skip(start_idx).take(visible_rows).enumerate() {
        let row_top = h - pad - (vis_i as f32) * row_h;
        let row_bot = row_top - row_h;
        let is_sel = selected.contains(&opt.value);
        if is_sel {
            s.push_str(&format!(
                "0.85 0.93 0.94 rg\n{pad:.3} {row_bot:.3} {inner_w:.3} {row_h:.3} re f\n"
            ));
        }
        let baseline = row_bot + (row_h - fs * 0.72) * 0.5;
        let tx = (pad + 2.0).min(w);
        s.push_str(&format!(
            "BT\n/Helv {fs:.2} Tf\n{tr:.4} {tg:.4} {tb:.4} rg\n\
             1 0 0 1 {tx:.3} {baseline:.3} Tm\n({}) Tj\nET\n",
            encode_winansi_literal(&opt.label)
        ));
    }
}

pub(crate) fn approx_text_width(text: &str, fs: f32) -> f32 {
    let mut units = 0.0_f32;
    for ch in text.chars() {
        let w = match ch {
            'i' | 'l' | 'I' | '!' | '.' | ',' | ':' | ';' | '\'' | '|' => 0.28,
            'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '-' => 0.34,
            ' ' => 0.28,
            'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.82,
            c if c.is_ascii_uppercase() => 0.66,
            _ => 0.54,
        };
        units += w;
    }
    units * fs
}

fn aligned_x(pad: f32, inner_w: f32, text_w: f32, alignment: u8) -> f32 {
    match alignment {
        1 => pad + ((inner_w - text_w) * 0.5).max(0.0),
        2 => pad + (inner_w - text_w).max(0.0),
        _ => pad + 1.0,
    }
}

pub(crate) fn wrap_lines(text: &str, max_w: f32, fs: f32) -> Vec<String> {
    let mut out = Vec::new();
    let max_w = max_w.max(fs);
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw_line.split_inclusive(' ') {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current}{word}")
            };
            if !current.is_empty() && approx_text_width(candidate.trim_end(), fs) > max_w {
                out.push(current.trim_end().to_string());
                current = word.trim_start().to_string();
            } else {
                current = candidate;
            }
        }
        out.push(current.trim_end().to_string());
    }
    out
}

fn char_to_winansi(ch: char) -> u8 {
    let u = ch as u32;
    if (0x20..=0x7E).contains(&u) || (0xA0..=0xFF).contains(&u) {
        return u as u8;
    }
    match ch {
        '\u{20AC}' => 0x80,
        '\u{201A}' => 0x82,
        '\u{0192}' => 0x83,
        '\u{201E}' => 0x84,
        '\u{2026}' => 0x85,
        '\u{2020}' => 0x86,
        '\u{2021}' => 0x87,
        '\u{02C6}' => 0x88,
        '\u{2030}' => 0x89,
        '\u{0160}' => 0x8A,
        '\u{2039}' => 0x8B,
        '\u{0152}' => 0x8C,
        '\u{017D}' => 0x8E,
        '\u{2018}' => 0x91,
        '\u{2019}' => 0x92,
        '\u{201C}' => 0x93,
        '\u{201D}' => 0x94,
        '\u{2022}' => 0x95,
        '\u{2013}' => 0x96,
        '\u{2014}' => 0x97,
        '\u{02DC}' => 0x98,
        '\u{2122}' => 0x99,
        '\u{0161}' => 0x9A,
        '\u{203A}' => 0x9B,
        '\u{0153}' => 0x9C,
        '\u{017E}' => 0x9E,
        '\u{0178}' => 0x9F,
        _ => b'?',
    }
}

pub(crate) fn encode_winansi_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let b = char_to_winansi(ch);
        match b {
            b'(' => out.push_str("\\("),
            b')' => out.push_str("\\)"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7E => out.push(b as char),
            other => out.push_str(&format!("\\{other:03o}")),
        }
    }
    out
}

/// Field properties not exposed by the engine's `FormField`.
#[derive(Debug, Clone, PartialEq)]
pub struct FormFieldMeta {
    /// `/Ff` bit 2 (`Required`), inherited through `/Parent`.
    pub required: bool,
    /// Value that "reset form" should restore: `/DV` (inherited) or an empty value.
    pub default_value: FormFieldValue,
}

/// Read the required flag and default value for each field (same order as `fields`).
pub fn form_field_meta(doc: &Document, fields: &[FormField]) -> Vec<FormFieldMeta> {
    fields
        .iter()
        .map(|field| {
            let mut flags: Option<i64> = None;
            let mut dv: Option<PdfObject> = None;
            let mut current = doc.get_object(field.object_ref).ok();
            for _ in 0..16 {
                let Some(node) = current.take() else { break };
                if flags.is_none() {
                    flags = node
                        .dict_get("Ff")
                        .and_then(|v| doc.resolve(v).ok())
                        .and_then(|v| v.as_int());
                }
                if dv.is_none() {
                    dv = node.dict_get("DV").and_then(|v| doc.resolve(v).ok());
                }
                if flags.is_some() && dv.is_some() {
                    break;
                }
                current = node.dict_get("Parent").and_then(|p| doc.resolve(p).ok());
            }
            FormFieldMeta {
                required: flags.unwrap_or(0) & 0x2 != 0,
                default_value: default_from_dv(&field.value, dv.as_ref()),
            }
        })
        .collect()
}

fn default_from_dv(current: &FormFieldValue, dv: Option<&PdfObject>) -> FormFieldValue {
    let text = |obj: &PdfObject| -> Option<String> {
        obj.as_text_string()
            .or_else(|| obj.as_name().map(str::to_owned))
    };
    match current {
        FormFieldValue::Text(_) => {
            FormFieldValue::Text(dv.and_then(text).unwrap_or_default())
        }
        FormFieldValue::CheckBox(_) => FormFieldValue::CheckBox(
            dv.and_then(|v| v.as_name()).is_some_and(|n| n != "Off"),
        ),
        FormFieldValue::Radio(_) => FormFieldValue::Radio(
            dv.and_then(|v| v.as_name())
                .filter(|n| *n != "Off")
                .map(str::to_owned),
        ),
        FormFieldValue::Choice(_) => FormFieldValue::Choice(match dv {
            Some(PdfObject::Array(items)) => items.iter().filter_map(text).collect(),
            Some(other) => text(other).into_iter().collect(),
            None => Vec::new(),
        }),
    }
}

/// True if a value counts as "filled" for required-field validation.
pub fn form_value_is_empty(value: &FormFieldValue) -> bool {
    match value {
        FormFieldValue::Text(s) => s.trim().is_empty(),
        FormFieldValue::CheckBox(checked) => !checked,
        FormFieldValue::Radio(choice) => choice.is_none(),
        FormFieldValue::Choice(items) => items.iter().all(|s| s.trim().is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use azahar_engine::{extract_form_fields, PdfObject};

    fn form_pdf() -> Vec<u8> {
        let mut pdf = azahar_engine::build_simple_pdf(400.0, 600.0, b"");
        let previous_xref = pdf
            .windows(8)
            .rposition(|window| window == b"xref\n0 6")
            .unwrap();
        pdf.truncate(previous_xref);
        let objects = [
            (
                6,
                b"<< /FT /Tx /T (Name) /V (Old) /Rect [20 520 180 548] /Subtype /Widget /P 3 0 R >>".as_slice(),
            ),
            (
                7,
                b"<< /FT /Btn /T (Agree) /V /Off /Rect [20 480 34 494] /Subtype /Widget /P 3 0 R /AP << /N << /Yes 8 0 R /Off 9 0 R >> >> >>".as_slice(),
            ),
            (
                11,
                b"<< /FT /Btn /T (Plan) /Ff 32768 /V /Basic /Kids [12 0 R 13 0 R] >>".as_slice(),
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
            (
                19,
                b"<< /FT /Tx /T (Secret) /Ff 8192 /V () /Rect [20 330 160 358] /Subtype /Widget /P 3 0 R >>".as_slice(),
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
        pdf.extend_from_slice(
            b"10 0 obj\n<< /Fields [6 0 R 7 0 R 11 0 R 18 0 R 19 0 R] >>\nendobj\n",
        );
        offsets.push((10, form));
        let page = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [6 0 R 7 0 R 12 0 R 13 0 R 18 0 R 19 0 R] >>\nendobj\n");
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
                "trailer\n<< /Size 20 /Root 1 0 R /Prev {previous_xref} >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn writes_text_and_button_values_incrementally_with_appearances() {
        let pdf = form_pdf();
        let doc = Document::from_bytes(Arc::new(pdf.clone())).unwrap();
        let mut fields = extract_form_fields(&doc);
        let text = fields
            .iter_mut()
            .find(|field| field.name == "Name")
            .unwrap();
        text.value = FormFieldValue::Text("José".to_string());
        let checkbox = fields
            .iter_mut()
            .find(|field| field.name == "Agree")
            .unwrap();
        checkbox.value = FormFieldValue::CheckBox(true);
        let radio = fields
            .iter_mut()
            .find(|field| field.name == "Plan")
            .unwrap();
        radio.value = FormFieldValue::Radio(Some("Pro".to_string()));
        let choice = fields
            .iter_mut()
            .find(|field| field.name == "Color")
            .unwrap();
        choice.value = FormFieldValue::Choice(vec!["red".to_string()]);
        let secret = fields
            .iter_mut()
            .find(|field| field.name == "Secret")
            .unwrap();
        secret.value = FormFieldValue::Text("hunter2".to_string());

        let output = fill_form_fields(&pdf, &fields).unwrap();
        assert!(output.starts_with(&pdf));
        let saved = Document::from_bytes(Arc::new(output)).unwrap();
        let saved_fields = extract_form_fields(&saved);
        assert_eq!(
            saved_fields
                .iter()
                .find(|field| field.name == "Name")
                .unwrap()
                .value,
            FormFieldValue::Text("José".to_string())
        );

        // Verify updated /AP /N stream on Text, Choice, and masked Password fields.
        let name_widget = saved.resolve(&PdfObject::Ref(ObjRef { num: 6, gen: 0 })).unwrap();
        let name_ap_n = name_widget
            .dict_get("AP")
            .and_then(|ap| saved.resolve(ap).ok())
            .and_then(|ap| ap.dict_get("N").cloned())
            .unwrap();
        let name_ap_stm = saved.resolve(&name_ap_n).unwrap();
        let name_bytes = saved
            .decode_stream(name_ap_stm.as_stream().unwrap(), name_ap_n.as_ref())
            .unwrap();
        let name_ap_str = String::from_utf8_lossy(&name_bytes);
        assert!(name_ap_str.contains("Jos\\351"));

        let secret_widget = saved.resolve(&PdfObject::Ref(ObjRef { num: 19, gen: 0 })).unwrap();
        let secret_ap_n = secret_widget
            .dict_get("AP")
            .and_then(|ap| saved.resolve(ap).ok())
            .and_then(|ap| ap.dict_get("N").cloned())
            .unwrap();
        let secret_ap_stm = saved.resolve(&secret_ap_n).unwrap();
        let secret_bytes = saved
            .decode_stream(secret_ap_stm.as_stream().unwrap(), secret_ap_n.as_ref())
            .unwrap();
        let secret_ap_str = String::from_utf8_lossy(&secret_bytes);
        assert!(secret_ap_str.contains("(*******)"));
        assert!(!secret_ap_str.contains("hunter2"));

        let choice_widget = saved.resolve(&PdfObject::Ref(ObjRef { num: 18, gen: 0 })).unwrap();
        assert_eq!(
            choice_widget
                .dict_get("I")
                .and_then(PdfObject::as_array)
                .and_then(|a| a.first())
                .and_then(PdfObject::as_int),
            Some(0)
        );

        let saved_checkbox = saved_fields
            .iter()
            .find(|field| field.name == "Agree")
            .unwrap();
        assert_eq!(saved_checkbox.value, FormFieldValue::CheckBox(true));
        let widget = saved
            .resolve(&PdfObject::Ref(
                saved_checkbox.widgets[0].object_ref.unwrap(),
            ))
            .unwrap();
        assert_eq!(
            widget.dict_get("AS").and_then(PdfObject::as_name),
            Some("Yes")
        );
        let saved_radio = saved_fields
            .iter()
            .find(|field| field.name == "Plan")
            .unwrap();
        assert_eq!(
            saved_radio.value,
            FormFieldValue::Radio(Some("Pro".to_string()))
        );
        let selected_radio_widget = saved
            .resolve(&PdfObject::Ref(
                saved_radio
                    .widgets
                    .iter()
                    .find(|widget| widget.export_value == "Pro")
                    .unwrap()
                    .object_ref
                    .unwrap(),
            ))
            .unwrap();
        assert_eq!(
            selected_radio_widget
                .dict_get("AS")
                .and_then(PdfObject::as_name),
            Some("Pro")
        );
        assert_eq!(
            saved_fields
                .iter()
                .find(|field| field.name == "Color")
                .unwrap()
                .value,
            FormFieldValue::Choice(vec!["red".to_string()])
        );
        let acroform = saved
            .catalog()
            .unwrap()
            .dict_get("AcroForm")
            .cloned()
            .unwrap();
        let acroform = saved.resolve(&acroform).unwrap();
        assert_eq!(
            acroform
                .dict_get("NeedAppearances")
                .and_then(PdfObject::as_bool),
            Some(true)
        );
    }

    #[test]
    fn returns_original_bytes_when_values_are_unchanged() {
        let pdf = form_pdf();
        let doc = Document::from_bytes(Arc::new(pdf.clone())).unwrap();
        let fields = extract_form_fields(&doc);
        assert_eq!(fill_form_fields(&pdf, &fields).unwrap(), pdf);
    }
}
