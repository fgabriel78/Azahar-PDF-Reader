//! Pure-Rust PDF link annotation extraction and normalized page coordinate conversion.

use std::collections::{HashMap, HashSet};

use crate::document::{Document, PageEntry};
use crate::object::{mat_mul, mat_transform_point, ObjRef, PdfObject, IDENTITY_MAT};

const MAX_LINKS_PER_PAGE: usize = 2000;
const MAX_ANNOTS_SCAN: usize = 16_384;
const MAX_NAME_TREE_DEPTH: usize = 16;
const MAX_DEST_ENTRIES: usize = 4096;
const MAX_DEST_RESOLVE_DEPTH: usize = 8;

/// Resolved target of a PDF `/Link` annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// Zero-based destination page index within the document.
    Page(usize),
    /// External URI target (e.g. `https://...`, `mailto:...`).
    Uri(String),
}

/// An extracted clickable link annotation on a PDF page.
#[derive(Debug, Clone)]
pub struct PageLink {
    /// Normalized `[x0, y0, x1, y1]` in `[0..1]` top-left unrotated page space.
    pub rect: [f32; 4],
    pub target: LinkTarget,
}

/// Compute the 2D affine matrix mapping PDF user space `(x, y)` to normalized
/// `[0..1]` top-left unrotated page coordinates.
fn pdf_to_norm_ctm(page: &PageEntry) -> [f64; 6] {
    let vb = page.view_box();
    let vw = (vb[2] - vb[0]).abs().max(1e-6);
    let vh = (vb[3] - vb[1]).abs().max(1e-6);
    let rot = ((page.rotate % 360) + 360) % 360;
    let t_origin = [1.0, 0.0, 0.0, 1.0, -vb[0], -vb[1]];
    let (r_mat, rw, rh) = match rot {
        90 => ([0.0, -1.0, 1.0, 0.0, 0.0, vw], vh, vw),
        180 => ([-1.0, 0.0, 0.0, -1.0, vw, vh], vw, vh),
        270 => ([0.0, 1.0, -1.0, 0.0, vh, 0.0], vh, vw),
        _ => (IDENTITY_MAT, vw, vh),
    };
    let scale_flip = [1.0 / rw.max(1e-6), 0.0, 0.0, -1.0 / rh.max(1e-6), 0.0, 1.0];
    mat_mul(mat_mul(t_origin, r_mat), scale_flip)
}

/// Compute the exact inverse 2D affine matrix mapping normalized `[0..1]`
/// top-left unrotated page coordinates back to PDF user space `(x, y)`.
fn norm_to_pdf_ctm(page: &PageEntry) -> [f64; 6] {
    let vb = page.view_box();
    let vw = (vb[2] - vb[0]).abs().max(1e-6);
    let vh = (vb[3] - vb[1]).abs().max(1e-6);
    let rot = ((page.rotate % 360) + 360) % 360;
    let (inv_r_mat, rw, rh) = match rot {
        90 => ([0.0, 1.0, -1.0, 0.0, vw, 0.0], vh, vw),
        180 => ([-1.0, 0.0, 0.0, -1.0, vw, vh], vw, vh),
        270 => ([0.0, -1.0, 1.0, 0.0, 0.0, vh], vh, vw),
        _ => (IDENTITY_MAT, vw, vh),
    };
    let inv_scale_flip = [rw, 0.0, 0.0, -rh, 0.0, rh];
    let inv_t_origin = [1.0, 0.0, 0.0, 1.0, vb[0], vb[1]];
    mat_mul(mat_mul(inv_scale_flip, inv_r_mat), inv_t_origin)
}

/// Convert a PDF annotation `/Rect` into normalized `[0..1]` top-left unrotated page coordinates.
pub fn normalize_pdf_rect(page: &PageEntry, raw: [f64; 4]) -> Option<[f32; 4]> {
    let rx0 = raw[0].min(raw[2]);
    let ry0 = raw[1].min(raw[3]);
    let rx1 = raw[0].max(raw[2]);
    let ry1 = raw[1].max(raw[3]);
    if !rx0.is_finite() || !ry0.is_finite() || !rx1.is_finite() || !ry1.is_finite() {
        return None;
    }
    if (rx1 - rx0) < 1.0 || (ry1 - ry0) < 1.0 {
        return None;
    }
    let ctm = pdf_to_norm_ctm(page);
    let corners = [
        mat_transform_point(ctm, rx0, ry0),
        mat_transform_point(ctm, rx1, ry0),
        mat_transform_point(ctm, rx1, ry1),
        mat_transform_point(ctm, rx0, ry1),
    ];
    let x0 = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::INFINITY, f64::min)
        .clamp(0.0, 1.0) as f32;
    let y0 = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::INFINITY, f64::min)
        .clamp(0.0, 1.0) as f32;
    let x1 = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max)
        .clamp(0.0, 1.0) as f32;
    let y1 = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max)
        .clamp(0.0, 1.0) as f32;
    if (x1 - x0) > 0.002 && (y1 - y0) > 0.002 {
        Some([x0, y0, x1, y1])
    } else {
        None
    }
}

/// Convert a normalized `[x0, y0, x1, y1]` top-left unrotated page rectangle (`[0..1]`)
/// back to PDF user-space `[x0, y0, x1, y1]` with `x0 <= x1` and `y0 <= y1`.
pub fn pdf_rect_from_norm(page: &PageEntry, norm: [f32; 4]) -> [f64; 4] {
    let clamp01 = |v: f32| {
        if v.is_finite() {
            (v as f64).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let a = clamp01(norm[0]);
    let b = clamp01(norm[1]);
    let c = clamp01(norm[2]);
    let d = clamp01(norm[3]);
    let nx0 = a.min(c);
    let ny0 = b.min(d);
    let nx1 = a.max(c);
    let ny1 = b.max(d);

    let inv_ctm = norm_to_pdf_ctm(page);
    let corners = [
        mat_transform_point(inv_ctm, nx0, ny0),
        mat_transform_point(inv_ctm, nx1, ny0),
        mat_transform_point(inv_ctm, nx1, ny1),
        mat_transform_point(inv_ctm, nx0, ny1),
    ];
    let x0 = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let y0 = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let x1 = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let y1 = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    [x0, y0, x1, y1]
}

/// Extract all valid `/Link` annotations from `page_idx`.
pub fn extract_page_links(doc: &Document, page_idx: usize) -> Vec<PageLink> {
    let Ok(page) = doc.page_info(page_idx) else {
        return Vec::new();
    };
    let Some(annots_obj) = page.dict.get("Annots") else {
        return Vec::new();
    };
    let Ok(PdfObject::Array(annots)) = doc.resolve(annots_obj) else {
        return Vec::new();
    };

    let mut page_refs: Option<HashMap<ObjRef, usize>> = None;
    let mut named_dests: Option<HashMap<Vec<u8>, PdfObject>> = None;
    let mut links = Vec::new();

    for annot_obj in annots.iter().take(MAX_ANNOTS_SCAN) {
        if links.len() >= MAX_LINKS_PER_PAGE {
            break;
        }
        let Ok(annot) = doc.resolve(annot_obj) else {
            continue;
        };
        let Some(subtype_obj) = annot.dict_get("Subtype") else {
            continue;
        };
        let subtype_ok = match subtype_obj {
            PdfObject::Name(n) => n == "Link",
            other => doc.resolve(other).ok().and_then(|o| o.as_name().map(|n| n == "Link")).unwrap_or(false),
        };
        if !subtype_ok {
            continue;
        }

        let Some(rect_obj) = annot.dict_get("Rect") else {
            continue;
        };
        let Some(raw_rect) = doc.resolve_rect(rect_obj) else {
            continue;
        };
        let Some(rect) = normalize_pdf_rect(&page, raw_rect) else {
            continue;
        };

        let target = resolve_link_target(doc, &annot, &mut page_refs, &mut named_dests);
        if let Some(target) = target {
            links.push(PageLink { rect, target });
        }
    }

    links
}

fn resolve_link_target(
    doc: &Document,
    annot: &PdfObject,
    page_refs: &mut Option<HashMap<ObjRef, usize>>,
    named_dests: &mut Option<HashMap<Vec<u8>, PdfObject>>,
) -> Option<LinkTarget> {
    if let Some(action_obj) = annot.dict_get("A") {
        if let Ok(action) = doc.resolve(action_obj) {
            let action_type = action
                .dict_get("S")
                .and_then(|o| match o {
                    PdfObject::Name(n) => Some(n.clone()),
                    other => doc.resolve(other).ok().and_then(|r| r.as_name().map(str::to_owned)),
                });
            match action_type.as_deref() {
                Some("URI") => {
                    if let Some(uri_obj) = action.dict_get("URI") {
                        if let Ok(resolved) = doc.resolve(uri_obj) {
                            if let Some(uri) = extract_uri_string(&resolved) {
                                return Some(LinkTarget::Uri(uri));
                            }
                        }
                    }
                }
                Some("GoTo") => {
                    if let Some(dest_obj) = action.dict_get("D") {
                        if let Some(page_idx) =
                            resolve_dest_page(doc, dest_obj, page_refs, named_dests, 0)
                        {
                            return Some(LinkTarget::Page(page_idx));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(dest_obj) = annot.dict_get("Dest") {
        if let Some(page_idx) = resolve_dest_page(doc, dest_obj, page_refs, named_dests, 0) {
            return Some(LinkTarget::Page(page_idx));
        }
    }

    None
}

fn extract_uri_string(obj: &PdfObject) -> Option<String> {
    let raw = obj.as_text_string()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn resolve_dest_page(
    doc: &Document,
    dest_obj: &PdfObject,
    page_refs: &mut Option<HashMap<ObjRef, usize>>,
    named_dests: &mut Option<HashMap<Vec<u8>, PdfObject>>,
    depth: usize,
) -> Option<usize> {
    if depth > MAX_DEST_RESOLVE_DEPTH {
        return None;
    }
    let resolved = doc.resolve(dest_obj).ok()?;
    match resolved {
        PdfObject::Array(arr) => {
            let first = arr.first()?;
            match first {
                PdfObject::Ref(r) => {
                    let map = page_refs.get_or_insert_with(|| build_page_ref_map(doc));
                    map.get(r).copied()
                }
                PdfObject::Int(i) if *i >= 0 => {
                    let idx = *i as usize;
                    (idx < doc.page_count()).then_some(idx)
                }
                _ => None,
            }
        }
        PdfObject::Dict(ref d) => {
            let inner = d.get("D")?;
            resolve_dest_page(doc, inner, page_refs, named_dests, depth + 1)
        }
        PdfObject::Name(ref n) => {
            let dests = named_dests.get_or_insert_with(|| build_named_dests_map(doc));
            let target = dests.get(n.as_bytes()).cloned()?;
            resolve_dest_page(doc, &target, page_refs, named_dests, depth + 1)
        }
        PdfObject::Str(ref b) => {
            let dests = named_dests.get_or_insert_with(|| build_named_dests_map(doc));
            let target = dests.get(b.as_slice()).cloned()?;
            resolve_dest_page(doc, &target, page_refs, named_dests, depth + 1)
        }
        _ => None,
    }
}

fn build_page_ref_map(doc: &Document) -> HashMap<ObjRef, usize> {
    let count = doc.page_count();
    let mut map = HashMap::with_capacity(count.min(4096));
    for idx in 0..count {
        if let Ok(page) = doc.page_info(idx) {
            if let Some(r) = page.obj_ref {
                map.entry(r).or_insert(idx);
            }
        }
    }
    map
}

fn build_named_dests_map(doc: &Document) -> HashMap<Vec<u8>, PdfObject> {
    let mut map = HashMap::new();
    let Ok(catalog) = doc.catalog() else {
        return map;
    };

    // 1. PDF 1.1 `/Catalog /Dests` dictionary.
    if let Some(dests_obj) = catalog.dict_get("Dests") {
        if let Ok(resolved) = doc.resolve(dests_obj) {
            if let Some(dict) = resolved.as_dict() {
                for (k, v) in dict {
                    if map.len() >= MAX_DEST_ENTRIES {
                        break;
                    }
                    map.insert(k.as_bytes().to_vec(), v.clone());
                }
            }
        }
    }

    // 2. PDF 1.2+ `/Catalog /Names /Dests` name tree.
    if map.len() < MAX_DEST_ENTRIES {
        if let Some(names_obj) = catalog.dict_get("Names") {
            if let Ok(names_dict) = doc.resolve(names_obj) {
                if let Some(dests_root) = names_dict.dict_get("Dests") {
                    let mut visited = HashSet::new();
                    collect_name_tree_dests(doc, dests_root, 0, &mut visited, &mut map);
                }
            }
        }
    }

    map
}

fn collect_name_tree_dests(
    doc: &Document,
    node_obj: &PdfObject,
    depth: usize,
    visited: &mut HashSet<ObjRef>,
    out: &mut HashMap<Vec<u8>, PdfObject>,
) {
    if depth > MAX_NAME_TREE_DEPTH || out.len() >= MAX_DEST_ENTRIES {
        return;
    }
    if let Some(r) = node_obj.as_ref() {
        if !visited.insert(r) {
            return;
        }
    }
    let Ok(node) = doc.resolve(node_obj) else {
        return;
    };
    let Some(dict) = node.as_dict() else {
        return;
    };

    if let Some(names_obj) = dict.get("Names") {
        if let Ok(PdfObject::Array(pairs)) = doc.resolve(names_obj) {
            let mut i = 0;
            while i + 1 < pairs.len() && out.len() < MAX_DEST_ENTRIES {
                if let Ok(key_obj) = doc.resolve(&pairs[i]) {
                    let key_bytes = match key_obj {
                        PdfObject::Str(b) => Some(b),
                        PdfObject::Name(n) => Some(n.into_bytes()),
                        _ => None,
                    };
                    if let Some(k) = key_bytes {
                        out.entry(k).or_insert_with(|| pairs[i + 1].clone());
                    }
                }
                i += 2;
            }
        }
    }

    if let Some(kids_obj) = dict.get("Kids") {
        if let Ok(PdfObject::Array(kids)) = doc.resolve(kids_obj) {
            for kid in kids {
                if out.len() >= MAX_DEST_ENTRIES {
                    break;
                }
                collect_name_tree_dests(doc, &kid, depth + 1, visited, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Dict;
    use std::sync::Arc;

    fn make_page_entry(media_box: [f64; 4], rotate: i32) -> PageEntry {
        PageEntry {
            obj_ref: None,
            dict: Dict::new(),
            media_box,
            crop_box: media_box,
            rotate,
            user_unit: 1.0,
            resources: Dict::new(),
        }
    }

    #[test]
    fn rect_roundtrip_all_rotations() {
        let mb = [10.0, 20.0, 622.0, 812.0];
        let samples = [
            [10.0, 20.0, 110.0, 120.0],
            [50.0, 80.0, 320.0, 210.0],
            [200.5, 400.25, 580.75, 790.0],
            [10.0, 20.0, 622.0, 812.0],
        ];
        for rot in [0, 90, 180, 270] {
            let page = make_page_entry(mb, rot);
            for raw in samples {
                let norm = normalize_pdf_rect(&page, raw).expect("rect should normalize");
                assert!(norm[0] >= 0.0 && norm[1] >= 0.0 && norm[2] <= 1.0 && norm[3] <= 1.0);
                assert!(norm[0] < norm[2] && norm[1] < norm[3]);
                let back = pdf_rect_from_norm(&page, norm);
                assert!(back[0] <= back[2] && back[1] <= back[3]);
                for i in 0..4 {
                    assert!(
                        (back[i] - raw[i]).abs() < 1e-2,
                        "rot={rot} raw={raw:?} norm={norm:?} back={back:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn extracts_uri_goto_and_direct_dest_links() {
        // Build a 2-page PDF with:
        //  - obj 1: Catalog with /Names -> /Dests name tree
        //  - obj 2: Pages
        //  - obj 3: Page 0 (4 annotations)
        //  - obj 4: Page 1
        //  - obj 5: /URI link annot
        //  - obj 6: /GoTo explicit array link annot -> Page 1 (obj 4)
        //  - obj 7: direct /Dest explicit array link annot -> Page 1 (obj 4)
        //  - obj 8: direct /Dest named destination link annot -> "sec2"
        //  - obj 9: /Names /Dests root node with /Names [(sec2) 10 0 R]
        //  - obj 10: destination dict << /D [4 0 R /XYZ 0 792 null] >>
        let objects: Vec<&str> = vec![
            "<< /Type /Catalog /Pages 2 0 R /Names << /Dests 9 0 R >> >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] /Annots [5 0 R 6 0 R 7 0 R 8 0 R] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] >>",
            "<< /Type /Annot /Subtype /Link /Rect [50 700 200 740] /A << /S /URI /URI (  https://example.org/docs  ) >> >>",
            "<< /Type /Annot /Subtype /Link /Rect [50 600 200 640] /A << /S /GoTo /D [4 0 R /Fit] >> >>",
            "<< /Type /Annot /Subtype /Link /Rect [50 500 200 540] /Dest [4 0 R /XYZ 0 800 0] >>",
            "<< /Type /Annot /Subtype /Link /Rect [50 400 200 440] /Dest (sec2) >>",
            "<< /Names [(sec2) 10 0 R] >>",
            "<< /D [4 0 R /XYZ 0 792 null] >>",
        ];

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref_off = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );

        let doc = Document::from_bytes(Arc::new(pdf)).expect("parse test PDF");
        assert_eq!(doc.page_count(), 2);

        let links = extract_page_links(&doc, 0);
        assert_eq!(links.len(), 4, "expected 4 links, got: {links:?}");
        assert_eq!(
            links[0].target,
            LinkTarget::Uri("https://example.org/docs".to_string())
        );
        assert_eq!(links[1].target, LinkTarget::Page(1));
        assert_eq!(links[2].target, LinkTarget::Page(1));
        assert_eq!(links[3].target, LinkTarget::Page(1));

        // Verify top-down ordering of normalized y rects (700..740 is above 400..440).
        assert!(links[0].rect[1] < links[1].rect[1]);
        assert!(links[1].rect[1] < links[2].rect[1]);
        assert!(links[2].rect[1] < links[3].rect[1]);

        assert!(extract_page_links(&doc, 1).is_empty());
        assert!(extract_page_links(&doc, 99).is_empty());
    }
}
