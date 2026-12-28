use std::collections::{HashMap, HashSet};

use velopdf_engine::{Document, ObjRef, PdfObject};

const MAX_OUTLINE_DEPTH: usize = 16;
const MAX_OUTLINE_ITEMS: usize = 2000;

#[derive(Debug, Clone)]
pub struct OutlineItem {
    pub title: String,
    pub page_idx: Option<usize>,
    pub children: Vec<OutlineItem>,
}

pub fn extract_outline(doc: &Document) -> Vec<OutlineItem> {
    let Ok(catalog) = doc.catalog() else {
        return Vec::new();
    };
    let Some(outlines_obj) = catalog.dict_get("Outlines") else {
        return Vec::new();
    };
    let Ok(outlines_res) = doc.resolve(outlines_obj) else {
        return Vec::new();
    };
    let Some(first_obj) = outlines_res.dict_get("First") else {
        return Vec::new();
    };

    let mut page_map: HashMap<ObjRef, usize> = HashMap::new();
    for i in 0..doc.page_count() {
        if let Ok(info) = doc.page_info(i) {
            if let Some(r) = info.obj_ref {
                page_map.insert(r, i);
            }
        }
    }

    let named_dests = catalog.dict_get("Dests").and_then(|d| doc.resolve(d).ok());
    let mut visited = HashSet::new();
    let mut total = 0usize;

    walk_siblings(
        doc,
        first_obj,
        &page_map,
        named_dests.as_ref(),
        &mut visited,
        0,
        &mut total,
    )
}

fn walk_siblings(
    doc: &Document,
    first_obj: &PdfObject,
    page_map: &HashMap<ObjRef, usize>,
    named_dests: Option<&PdfObject>,
    visited: &mut HashSet<ObjRef>,
    depth: usize,
    total: &mut usize,
) -> Vec<OutlineItem> {
    if depth >= MAX_OUTLINE_DEPTH || *total >= MAX_OUTLINE_ITEMS {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut cur = Some(first_obj.clone());

    while let Some(node_obj) = cur {
        if *total >= MAX_OUTLINE_ITEMS {
            break;
        }
        if let Some(r) = node_obj.as_ref() {
            if !visited.insert(r) {
                break;
            }
        }
        let Ok(resolved) = doc.resolve(&node_obj) else {
            break;
        };
        let Some(dict) = resolved.as_dict() else {
            break;
        };

        let title = dict
            .get("Title")
            .and_then(|t| doc.resolve(t).ok())
            .and_then(|t| t.as_text_string())
            .unwrap_or_default()
            .trim()
            .to_string();

        let page_idx = resolve_item_page(doc, dict, page_map, named_dests);
        *total += 1;

        let children = dict
            .get("First")
            .map(|child| walk_siblings(doc, child, page_map, named_dests, visited, depth + 1, total))
            .unwrap_or_default();

        if !title.is_empty() || !children.is_empty() {
            items.push(OutlineItem {
                title: if title.is_empty() {
                    "—".to_string()
                } else {
                    title
                },
                page_idx,
                children,
            });
        }

        cur = dict.get("Next").cloned();
    }

    items
}

fn resolve_item_page(
    doc: &Document,
    dict: &velopdf_engine::Dict,
    page_map: &HashMap<ObjRef, usize>,
    named_dests: Option<&PdfObject>,
) -> Option<usize> {
    if let Some(dest) = dict.get("Dest") {
        if let Some(p) = resolve_dest(doc, dest, page_map, named_dests) {
            return Some(p);
        }
    }
    if let Some(action_obj) = dict.get("A") {
        if let Ok(action) = doc.resolve(action_obj) {
            let is_goto = action
                .dict_get("S")
                .and_then(|s| s.as_name())
                .is_none_or(|s| s == "GoTo");
            if is_goto {
                if let Some(d) = action.dict_get("D") {
                    return resolve_dest(doc, d, page_map, named_dests);
                }
            }
        }
    }
    None
}

fn resolve_dest(
    doc: &Document,
    dest: &PdfObject,
    page_map: &HashMap<ObjRef, usize>,
    named_dests: Option<&PdfObject>,
) -> Option<usize> {
    let resolved = doc.resolve(dest).ok()?;
    match resolved {
        PdfObject::Array(arr) => target_to_page_idx(arr.first()?, page_map, doc.page_count()),
        PdfObject::Dict(d) => {
            let inner = d.get("D")?;
            resolve_dest(doc, inner, page_map, None)
        }
        PdfObject::Name(name) => {
            let nd = named_dests?;
            let entry = nd.dict_get(&name)?;
            resolve_dest(doc, entry, page_map, None)
        }
        PdfObject::Str(bytes) => {
            let name = String::from_utf8_lossy(&bytes);
            let nd = named_dests?;
            let entry = nd.dict_get(&name)?;
            resolve_dest(doc, entry, page_map, None)
        }
        _ => None,
    }
}

fn target_to_page_idx(
    target: &PdfObject,
    page_map: &HashMap<ObjRef, usize>,
    page_count: usize,
) -> Option<usize> {
    match target {
        PdfObject::Ref(r) => page_map.get(r).copied(),
        PdfObject::Int(i) if *i >= 0 && (*i as usize) < page_count => Some(*i as usize),
        _ => None,
    }
}
