//! Incremental updates for standard AcroForm field values.

use std::collections::BTreeMap;
use std::sync::Arc;

use azahar_engine::{Document, FormField, FormFieldKind, FormFieldValue, ObjRef, PdfObject};

use crate::annotations::serialize_pdf_obj;
use crate::{Result, SignError};

/// Write modified AcroForm values while preserving the original PDF bytes.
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
    let mut updates = BTreeMap::<ObjRef, azahar_engine::Dict>::new();

    for field in modified {
        {
            let dict = updated_dict(&doc, &mut updates, field.object_ref)?;
            dict.insert("V".to_string(), value_object(field)?);
        }

        for widget in &field.widgets {
            let Some(widget_ref) = widget.object_ref else {
                continue;
            };
            if !matches!(field.kind, FormFieldKind::CheckBox | FormFieldKind::Radio) {
                continue;
            }
            let selected = match &field.value {
                FormFieldValue::CheckBox(checked) => *checked,
                FormFieldValue::Radio(value) => value.as_deref() == Some(&widget.export_value),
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

    let size = doc.max_obj_num().saturating_add(1);
    let mut output = pdf_bytes.to_vec();
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    let mut xref_entries = Vec::with_capacity(updates.len());
    for (reference, dict) in updates {
        let offset = output.len();
        output.extend_from_slice(format!("{} {} obj\n", reference.num, reference.gen).as_bytes());
        output.extend_from_slice(serialize_pdf_obj(&PdfObject::Dict(dict)).as_bytes());
        output.extend_from_slice(b"\nendobj\n");
        xref_entries.push((reference, offset));
    }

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
    output.extend_from_slice(
        format!(
            "trailer\n<< /Size {size} /Root {} {} R /Prev {} >>\nstartxref\n{xref_offset}\n%%EOF\n",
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
        (FormFieldKind::Radio, FormFieldValue::Radio(value)) => Ok(PdfObject::Name(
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
        ];
        let mut offsets = Vec::new();
        for (number, body) in objects {
            offsets.push((number, pdf.len()));
            pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let form = pdf.len();
        pdf.extend_from_slice(b"10 0 obj\n<< /Fields [6 0 R 7 0 R 11 0 R 18 0 R] >>\nendobj\n");
        offsets.push((10, form));
        let page = pdf.len();
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /Annots [6 0 R 7 0 R 12 0 R 13 0 R 18 0 R] >>\nendobj\n");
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
                "trailer\n<< /Size 19 /Root 1 0 R /Prev {previous_xref} >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn writes_text_and_button_values_incrementally() {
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
