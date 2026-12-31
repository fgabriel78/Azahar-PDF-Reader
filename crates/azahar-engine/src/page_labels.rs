//! `/PageLabels` number tree (ISO 32000-1 §12.4.2): logical page numbers such as
//! `i`, `ii`, `iii`, `1`, `2`, or `A-1` shown instead of physical page indices.

use std::collections::HashSet;

use crate::document::Document;
use crate::object::{ObjRef, PdfObject};

const MAX_TREE_DEPTH: usize = 32;
const MAX_RANGES: usize = 100_000;
/// Roman numerals and letter labels grow linearly with the value; past this, use decimal.
const MAX_ALPHA_VALUE: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LabelRange {
    first_page: usize,
    style: Option<u8>,
    prefix: String,
    start: i64,
}

/// Compute the display label for every page, or `None` when the document has no
/// usable `/PageLabels` tree.
pub fn extract_page_labels(doc: &Document) -> Option<Vec<String>> {
    let page_count = doc.page_count();
    if page_count == 0 {
        return None;
    }
    let catalog = doc.catalog().ok()?;
    let root = catalog.dict_get("PageLabels")?;
    let mut ranges = Vec::new();
    let mut visited = HashSet::new();
    collect_ranges(doc, root, 0, &mut visited, &mut ranges);
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_by_key(|r| r.first_page);
    ranges.dedup_by_key(|r| r.first_page);
    Some(labels_for_ranges(&ranges, page_count))
}

fn labels_for_ranges(ranges: &[LabelRange], page_count: usize) -> Vec<String> {
    let mut labels = Vec::with_capacity(page_count);
    let mut range_i = 0;
    for page in 0..page_count {
        while range_i + 1 < ranges.len() && ranges[range_i + 1].first_page <= page {
            range_i += 1;
        }
        let range = &ranges[range_i];
        if range.first_page > page {
            // Pages before the first range have no label rules; fall back to decimal.
            labels.push((page + 1).to_string());
            continue;
        }
        let value = range
            .start
            .saturating_add((page - range.first_page) as i64);
        let mut label = range.prefix.clone();
        if let Some(style) = range.style {
            label.push_str(&format_number(value, style));
        }
        labels.push(label);
    }
    labels
}

fn collect_ranges(
    doc: &Document,
    node_obj: &PdfObject,
    depth: usize,
    visited: &mut HashSet<ObjRef>,
    out: &mut Vec<LabelRange>,
) {
    if depth > MAX_TREE_DEPTH || out.len() >= MAX_RANGES {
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

    if let Some(nums_obj) = dict.get("Nums") {
        if let Ok(PdfObject::Array(pairs)) = doc.resolve(nums_obj) {
            for pair in pairs.chunks_exact(2) {
                if out.len() >= MAX_RANGES {
                    break;
                }
                let Some(first_page) = doc
                    .resolve(&pair[0])
                    .ok()
                    .and_then(|o| o.as_int())
                    .and_then(|n| usize::try_from(n).ok())
                else {
                    continue;
                };
                let Ok(label_obj) = doc.resolve(&pair[1]) else {
                    continue;
                };
                let Some(label) = label_obj.as_dict() else {
                    continue;
                };
                let style = label
                    .get("S")
                    .and_then(|o| o.as_name())
                    .and_then(|s| match s {
                        "D" | "R" | "r" | "A" | "a" => Some(s.as_bytes()[0]),
                        _ => None,
                    });
                let prefix = label
                    .get("P")
                    .and_then(|o| doc.resolve(o).ok())
                    .and_then(|o| o.as_text_string())
                    .unwrap_or_default();
                let start = label
                    .get("St")
                    .and_then(|o| doc.resolve(o).ok())
                    .and_then(|o| o.as_int())
                    .filter(|&n| n >= 1)
                    .unwrap_or(1);
                out.push(LabelRange {
                    first_page,
                    style,
                    prefix,
                    start,
                });
            }
        }
    }

    if let Some(kids_obj) = dict.get("Kids") {
        if let Ok(PdfObject::Array(kids)) = doc.resolve(kids_obj) {
            for kid in kids {
                collect_ranges(doc, &kid, depth + 1, visited, out);
            }
        }
    }
}

fn format_number(value: i64, style: u8) -> String {
    if style == b'D' || value < 1 || value > MAX_ALPHA_VALUE {
        return value.to_string();
    }
    match style {
        b'R' => to_roman(value),
        b'r' => to_roman(value).to_ascii_lowercase(),
        b'A' => to_letters(value, b'A'),
        b'a' => to_letters(value, b'a'),
        _ => value.to_string(),
    }
}

fn to_roman(mut n: i64) -> String {
    const TABLE: [(i64, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (v, s) in TABLE {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// `A`..`Z`, then `AA`..`ZZ`, then `AAA`.. (ISO 32000-1 Table 159).
fn to_letters(n: i64, base: u8) -> String {
    let letter = (base + ((n - 1) % 26) as u8) as char;
    let repeat = ((n - 1) / 26 + 1) as usize;
    std::iter::repeat_n(letter, repeat).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn build_pdf(catalog_extra: &str, page_count: usize, extra_objects: &[&str]) -> Vec<u8> {
        let kids: Vec<String> = (0..page_count).map(|i| format!("{} 0 R", 3 + i)).collect();
        let mut objects = vec![
            format!("<< /Type /Catalog /Pages 2 0 R {catalog_extra} >>"),
            format!("<< /Type /Pages /Kids [{}] /Count {page_count} >>", kids.join(" ")),
        ];
        for _ in 0..page_count {
            objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_string());
        }
        objects.extend(extra_objects.iter().map(|s| s.to_string()));

        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref_off = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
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
        pdf
    }

    #[test]
    fn labels_follow_styles_prefixes_and_kids() {
        // Two leaf nodes: roman front matter, decimal body, a prefixed appendix page, and
        // lowercase letters starting at 27 (`aa`).
        let pdf = build_pdf(
            "/PageLabels 11 0 R",
            8,
            &[
                "<< /Kids [12 0 R 13 0 R] >>",
                "<< /Nums [0 << /S /r >> 3 << /S /D >>] >>",
                "<< /Nums [5 << /S /D /P (A-) /St 7 >> 6 << /S /a /St 27 >>] >>",
            ],
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let labels = extract_page_labels(&doc).expect("labels");
        assert_eq!(labels, ["i", "ii", "iii", "1", "2", "A-7", "aa", "bb"]);
    }

    #[test]
    fn missing_tree_yields_none_and_prefix_only_ranges_work() {
        let pdf = build_pdf("", 2, &[]);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert!(extract_page_labels(&doc).is_none());

        let pdf = build_pdf("/PageLabels << /Nums [0 << /P (Cover) >> 1 << /S /R /St 4 >>] >>", 3, &[]);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(extract_page_labels(&doc).unwrap(), ["Cover", "IV", "V"]);
    }

    #[test]
    fn cyclic_kids_do_not_loop() {
        let pdf = build_pdf("/PageLabels 4 0 R", 1, &["<< /Kids [4 0 R] /Nums [0 << /S /A >>] >>"]);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(extract_page_labels(&doc).unwrap(), ["A"]);
    }
}
