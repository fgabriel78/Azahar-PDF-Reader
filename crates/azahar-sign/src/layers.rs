//! Optional content (layers): list OCGs and build a view-only copy with changed visibility.

use std::sync::Arc;

use azahar_engine::{Document, ObjRef, PdfObject};

use crate::annotations::{escape_pdf_name, serialize_pdf_obj};
use crate::{Result, SignError};

#[derive(Debug, Clone, PartialEq)]
pub struct PdfLayer {
    pub obj_ref: ObjRef,
    pub name: String,
    /// Visibility according to the document's default configuration (`/OCProperties /D`).
    pub default_visible: bool,
}

/// List the optional content groups declared in `/OCProperties /OCGs`.
pub fn list_layers(doc: &Document) -> Vec<PdfLayer> {
    const MAX_LAYERS: usize = 1000;
    let Some((ocgs, d)) = oc_properties(doc) else {
        return Vec::new();
    };
    let refs_in = |key: &str| -> Vec<ObjRef> {
        d.as_ref()
            .and_then(|d| d.dict_get(key))
            .and_then(|v| doc.resolve(v).ok())
            .and_then(|v| {
                v.as_array()
                    .map(|a| a.iter().filter_map(PdfObject::as_ref).collect())
            })
            .unwrap_or_default()
    };
    let base_on = d
        .as_ref()
        .and_then(|d| d.dict_get("BaseState"))
        .and_then(|v| v.as_name())
        != Some("OFF");
    let on = refs_in("ON");
    let off = refs_in("OFF");
    let mut out: Vec<PdfLayer> = Vec::new();
    for obj_ref in ocgs.into_iter().take(MAX_LAYERS) {
        if out.iter().any(|l| l.obj_ref == obj_ref) {
            continue;
        }
        let name = doc
            .get_object(obj_ref)
            .ok()
            .and_then(|ocg| ocg.dict_get("Name").and_then(|n| doc.resolve(n).ok()))
            .and_then(|n| n.as_text_string())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("{} {} R", obj_ref.num, obj_ref.gen));
        let default_visible = if off.contains(&obj_ref) {
            false
        } else if on.contains(&obj_ref) {
            true
        } else {
            base_on
        };
        out.push(PdfLayer {
            obj_ref,
            name,
            default_visible,
        });
    }
    out
}

fn oc_properties(doc: &Document) -> Option<(Vec<ObjRef>, Option<PdfObject>)> {
    let catalog = doc.catalog().ok()?;
    let props = doc.resolve(catalog.dict_get("OCProperties")?).ok()?;
    let ocgs = props
        .dict_get("OCGs")
        .and_then(|v| doc.resolve(v).ok())
        .and_then(|v| {
            v.as_array()
                .map(|a| a.iter().filter_map(PdfObject::as_ref).collect())
        })
        .unwrap_or_default();
    let d = props.dict_get("D").and_then(|v| doc.resolve(v).ok());
    Some((ocgs, d))
}

/// Return `pdf_bytes` plus an incremental update whose catalog sets the given layer
/// visibility in `/OCProperties /D`. Intended for on-screen viewing only.
pub fn apply_layer_visibility(
    pdf_bytes: &[u8],
    password: &[u8],
    visible: &[(ObjRef, bool)],
) -> Result<Vec<u8>> {
    let doc = Document::from_bytes_with_options(
        Arc::new(pdf_bytes.to_vec()),
        password,
        azahar_engine::Limits::default(),
    )?;
    let root_ref = doc
        .root_ref()
        .ok_or_else(|| SignError::InvalidPdf("missing trailer /Root".to_string()))?;
    let catalog = doc.catalog()?;
    let Some(catalog_dict) = catalog.as_dict() else {
        return Err(SignError::InvalidPdf(
            "catalog is not a dictionary".to_string(),
        ));
    };
    let Some(props_obj) = catalog_dict.get("OCProperties") else {
        return Ok(pdf_bytes.to_vec());
    };
    let mut props = match doc.resolve(props_obj)? {
        PdfObject::Dict(d) => d,
        _ => return Ok(pdf_bytes.to_vec()),
    };
    let mut d = props
        .get("D")
        .and_then(|v| doc.resolve(v).ok())
        .and_then(|v| v.as_dict().cloned())
        .unwrap_or_default();
    d.insert("BaseState".to_string(), PdfObject::Name("ON".to_string()));
    d.remove("AS");
    let on = visible
        .iter()
        .filter(|(_, v)| *v)
        .map(|(r, _)| PdfObject::Ref(*r))
        .collect();
    let off = visible
        .iter()
        .filter(|(_, v)| !*v)
        .map(|(r, _)| PdfObject::Ref(*r))
        .collect();
    d.insert("ON".to_string(), PdfObject::Array(on));
    d.insert("OFF".to_string(), PdfObject::Array(off));
    props.insert("D".to_string(), PdfObject::Dict(d));
    let mut new_catalog = catalog_dict.clone();
    new_catalog.insert("OCProperties".to_string(), PdfObject::Dict(props));

    let mut output = pdf_bytes.to_vec();
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    let offset = output.len();
    let mut body = format!("{} {} obj\n<<", root_ref.num, root_ref.gen);
    for (key, value) in &new_catalog {
        body.push_str(&format!(
            " /{} {}",
            escape_pdf_name(key),
            serialize_pdf_obj(value)
        ));
    }
    body.push_str(" >>\nendobj\n");
    output.extend_from_slice(body.as_bytes());
    crate::annotations::finish_incremental_update(
        &doc,
        root_ref,
        doc.max_obj_num().saturating_add(1),
        output,
        vec![(root_ref.num, offset)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pdf_with_layers() -> Vec<u8> {
        let mut pdf = Vec::new();
        let mut offsets = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n");
        let objects: [&[u8]; 6] = [
            b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [5 0 R 6 0 R] /D << /OFF [6 0 R] >> >> >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Properties << /L1 5 0 R /L2 6 0 R >> >> >>",
            b"<< /Length 88 >>\nstream\n/OC /L1 BDC 0 0 1 rg 10 10 80 80 re f EMC /OC /L2 BDC 1 0 0 rg 110 110 80 80 re f EMC\nendstream",
            b"<< /Type /OCG /Name (Azul) >>",
            b"<< /Type /OCG /Name (Rojo) >>",
        ];
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        pdf
    }

    #[test]
    fn lists_layers_and_toggles_visibility() {
        let pdf = pdf_with_layers();
        let doc = Document::from_bytes(Arc::new(pdf.clone())).unwrap();
        let layers = list_layers(&doc);
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].name, "Azul");
        assert!(layers[0].default_visible);
        assert!(!layers[1].default_visible);

        let toggled = apply_layer_visibility(
            &pdf,
            b"",
            &[(layers[0].obj_ref, false), (layers[1].obj_ref, true)],
        )
        .unwrap();
        assert!(toggled.starts_with(&pdf));
        let doc = Document::from_bytes(Arc::new(toggled)).unwrap();
        let layers = list_layers(&doc);
        assert!(!layers[0].default_visible);
        assert!(layers[1].default_visible);
    }
}
