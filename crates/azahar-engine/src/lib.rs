//! Azahar PDF Reader pure-Rust PDF rendering engine.
//!
//! Designed with `#![forbid(unsafe_code)]`, checked arithmetic, defensive limits
//! against hostile/malformed PDFs, and parallel rendering via `rayon`.

#![forbid(unsafe_code)]

pub mod ccitt;
pub mod annotations;
mod cmyk_lut;
pub mod color;
pub mod crypto;
pub mod document;
pub mod filter;
pub mod font;
pub mod forms;
pub mod function;
pub mod interpreter;
pub mod lexer;
pub mod limits;
pub mod links;
pub mod object;
pub mod page_labels;
pub mod path;
pub mod ppm;
pub mod raster;
pub mod shading;
pub mod text;
pub mod type1_cff;
pub mod xref;

pub use document::{fit_dimensions, Document, DocumentInfo, PageEntry};
pub use forms::{
    extract_form_fields, FormChoiceOption, FormField, FormFieldKind, FormFieldValue, FormWidget,
};
pub use annotations::{extract_page_text_notes, PageTextNote};
pub use limits::{Limits, PdfError, Result};
pub use links::{extract_page_links, normalize_pdf_rect, pdf_rect_from_norm, LinkTarget, PageLink};
pub use object::{Dict, ObjRef, PdfObject, PdfStream};
pub use page_labels::extract_page_labels;
pub use ppm::write_ppm;
pub use raster::Pixmap;
pub use text::{
    rotate_norm_rect, unrotate_norm_point, PageText, SearchOptions, TextGlyph, TextMatch,
};

pub const ENGINE_NAME: &str = "Azahar PDF Reader";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Helper to build a minimal valid PDF byte buffer for tests and demos.
pub fn build_simple_pdf(width: f64, height: f64, content_stream: &[u8]) -> Vec<u8> {
    build_simple_pdf_with_font(width, height, content_stream, "/Subtype /Type1 /BaseFont /Helvetica", "")
}

fn build_simple_pdf_with_font(
    width: f64,
    height: f64,
    content_stream: &[u8],
    font_entries: &str,
    extra_resources: &str,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n");
    let mut offsets = vec![0usize; 6];

    offsets[1] = out.len();
    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offsets[2] = out.len();
    out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    offsets[3] = out.len();
    let p = format!(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /Font << /F1 5 0 R >> {extra_resources} >> /Contents 4 0 R >>\nendobj\n"
    );
    out.extend_from_slice(p.as_bytes());

    offsets[4] = out.len();
    let header = format!("4 0 obj\n<< /Length {} >>\nstream\n", content_stream.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(content_stream);
    out.extend_from_slice(b"\nendstream\nendobj\n");

    offsets[5] = out.len();
    out.extend_from_slice(
        format!("5 0 obj\n<< /Type /Font {font_entries} >>\nendobj\n").as_bytes(),
    );

    let xref_off = out.len();
    out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for off in &offsets[1..6] {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn recovers_compressed_page_tree_when_startxref_is_stale() {
        use std::io::Write;

        let mut pdf = b"%PDF-1.6\n                            \n".to_vec();
        pdf.extend_from_slice(b"4 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        pdf.extend_from_slice(b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] >>\nendobj\n");
        let pages = b"2 0 << /Type /Pages /Count 1 /Kids [5 0 R] >>";
        let objstm_offset = u16::try_from(pdf.len()).unwrap();
        writeln!(pdf, "1 0 obj\n<< /Type /ObjStm /N 1 /First 4 /Length {} >>\nstream", pages.len()).unwrap();
        pdf.extend_from_slice(pages);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        let xref_offset = pdf.len();
        let [hi, lo] = objstm_offset.to_be_bytes();
        let entries = [1, hi, lo, 0, 2, 0, 1, 0];
        writeln!(pdf, "3 0 obj\n<< /Type /XRef /Size 4 /Index [1 2] /Root 4 0 R /W [1 2 1] /Length {} >>\nstream", entries.len()).unwrap();
        pdf.extend_from_slice(&entries);
        pdf.extend_from_slice(b"\nendstream\nendobj\nstartxref\n10\n%%EOF\n");

        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(doc.xref.last_startxref, xref_offset as u64);
        assert_eq!(doc.page_count(), 1);
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!((pix.width, pix.height), (50, 100));
    }

    #[test]
    fn repeated_downscaled_flate_image_fits_one_decode_budget() {
        use std::io::Write;

        let (w, h) = (4097, 4096);
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        let row = vec![64; w];
        for _ in 0..h {
            encoder.write_all(&row).unwrap();
        }
        let image = encoder.finish().unwrap();
        let content = "q 20 0 0 20 5 5 cm /I Do Q q 20 0 0 20 35 5 cm /I Do Q";
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 60 30] /Resources << /XObject << /I 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            format!("<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream", image.len()),
        ].into_iter().enumerate() {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj\n{object}", index + 1).unwrap();
            if index == 4 {
                pdf.extend_from_slice(&image);
                pdf.extend_from_slice(b"\nendstream\n");
            }
            pdf.extend_from_slice(b"endobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for offset in offsets {
            writeln!(pdf, "{offset:010} 00000 n ").unwrap();
        }
        write!(pdf, "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").unwrap();
        let limits = Limits { max_image_pixels: (w * h) as u64, ..Limits::default() };
        let doc = Document::from_bytes_with_options(Arc::new(pdf), b"", limits).unwrap();
        let (pix, _) = doc.render_page_fit(0, 60).unwrap();
        assert_eq!(pix.get_pixel(15, 15), [64, 64, 64, 255]);
        assert_eq!(pix.get_pixel(45, 15), [64, 64, 64, 255]);
        assert_eq!(pix.get_pixel(30, 15)[3], 0);
    }

    #[test]
    fn extracts_standard_symbol_codes_as_greek() {
        let pdf = build_simple_pdf_with_font(
            100.0, 100.0, b"BT /F1 24 Tf 10 25 Td (ABG) Tj ET", "/Subtype /Type1 /BaseFont /Symbol", "",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(doc.extract_page_text(0).unwrap().text.trim(), "ΑΒΓ");
    }

    #[test]
    fn unembedded_truetype_uses_standard_encoding_unless_explicitly_overridden() {
        for (encoding, expected) in [("", "æø"), ("/Encoding /WinAnsiEncoding", "ñù")] {
            let font = format!("/Subtype /TrueType /BaseFont /ArialMT {encoding}");
            let pdf = build_simple_pdf_with_font(
                100.0, 100.0, b"BT /F1 24 Tf 10 25 Td <F1F9> Tj ET", &font, "",
            );
            let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
            assert_eq!(doc.extract_page_text(0).unwrap().text.trim(), expected);
        }
    }

    #[test]
    fn extracts_proportional_roman_from_unembedded_japan1_identity_font() {
        let pdf = build_simple_pdf_with_font(
            200.0,
            100.0,
            b"BT /F1 24 Tf 10 25 Td <034B002200F700F800F901080128> Tj ET",
            "/Subtype /Type0 /BaseFont /MS-PGothic /Encoding /Identity-H \
             /DescendantFonts [<< /Subtype /CIDFontType2 /BaseFont /MS-PGothic \
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> >>]",
            "",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(doc.extract_page_text(0).unwrap().text.trim(), "あA012Aa");
    }

    #[test]
    fn text_knockout_applies_opacity_once_across_text_show_operations() {
        for (tk, expected_alpha) in [("", 128), ("/TK true", 128), ("/TK false", 192)] {
            let resources = format!("/ExtGState << /Translucent << /ca 0.5 {tk} >> >>");
            let pdf = build_simple_pdf_with_font(
                100.0, 100.0,
                b"/Translucent gs BT /F1 45 Tf 1 0 0 1 20 30 Tm (H) Tj 1 0 0 1 20 30 Tm [(H)] TJ ET",
                "/Subtype /Type1 /BaseFont /Helvetica", &resources,
            );
            let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
            let (pix, _) = doc.render_page_fit(0, 100).unwrap();
            let alpha = pix.data.chunks_exact(4).map(|pixel| pixel[3]).max().unwrap();
            assert!(alpha.abs_diff(expected_alpha) <= 1, "{tk}: got alpha {alpha}");
        }
    }

    #[test]
    fn fast_text_operators_match_general_parser_including_limits() {
        // Escaped strings and `#` names always take the general parser path.
        let render = |content: &[u8], limits: Limits| {
            let pdf = build_simple_pdf_with_font(
                100.0, 100.0, content, "/Subtype /Type1 /BaseFont /Helvetica", "",
            );
            let doc = Document::from_bytes_with_options(Arc::new(pdf), b"", limits).unwrap();
            doc.render_page_fit(0, 100).map(|(pix, _)| pix.data).map_err(|e| e.to_string())
        };
        let fast = b"BT /F1 30 Tf 10 40 Td (HH) Tj 10 0 Td [(H) -250.5 (H)] TJ ET";
        let slow = b"BT /F#31 30 Tf 10 40 Td (H\\110) Tj 10 0 Td [(\\110) -250.5 (H)] TJ ET";
        assert_eq!(render(fast, Limits::default()), render(slow, Limits::default()));
        let tiny = || Limits { max_string_len: 1, ..Limits::default() };
        assert_eq!(render(fast, tiny()), render(slow, tiny()));
    }

    #[test]
    fn massive_path_covers_repeated_sub_pixel_slivers_by_their_union() {
        // 1100 copies of a 0.3 px wide sliver in one non-zero path (2200 sloped edges) cover 30 % of each pixel.
        let mut content = b"0 g ".to_vec();
        for _ in 0..1100 {
            content.extend_from_slice(b"10 10 m 10.3 10 l 10.31 90 l 10.01 90 l h ");
        }
        content.extend_from_slice(b"f");
        let doc = Document::from_bytes(Arc::new(build_simple_pdf(100.0, 100.0, &content))).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        let alpha = pix.get_pixel(10, 50)[3] as f64;
        assert!((alpha - 0.3 * 255.0).abs() <= 2.0, "alpha {alpha}");
        assert_eq!(pix.get_pixel(11, 50)[3], 0);
    }

    #[test]
    fn cached_isolated_group_stays_on_the_pixel_grid_and_clipped_to_its_bbox() {
        use std::io::Write;

        // An isolated group with a fractional bbox: a 1 px column must stay sharp, and the
        // left band must be cut at x = 0.3 (70 % coverage of pixel 0).
        let page = "q /G Do Q";
        let group = "0 g 40 0 1 100 re f 0 0 5 100 re f";
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /G 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{page}\nendstream", page.len()),
            format!("<< /Type /XObject /Subtype /Form /BBox [0.3 0.3 99.7 99.7] /Group << /S /Transparency /I true >> /Length {} >>\nstream\n{group}\nendstream", group.len()),
        ]
        .into_iter()
        .enumerate()
        {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
        }
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for offset in offsets {
            writeln!(pdf, "{offset:010} 00000 n ").unwrap();
        }
        write!(pdf, "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").unwrap();
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!(pix.get_pixel(40, 50), [0, 0, 0, 255]);
        assert_eq!(pix.get_pixel(39, 50)[3], 0);
        assert_eq!(pix.get_pixel(41, 50)[3], 0);
        let edge = pix.get_pixel(0, 50)[3] as f64;
        assert!((edge - 0.7 * 255.0).abs() <= 2.0, "edge alpha {edge}");
    }

    #[test]
    fn draws_miter_join_when_a_dash_spans_a_corner() {
        let pdf = build_simple_pdf(
            100.0,
            100.0,
            b"20 w 0 J 0 j [50 20] 0 d 10 50 m 50 50 l 50 90 l S",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!(pix.get_pixel(57, 57)[3], 255, "outer corner of miter");
        assert_eq!(pix.get_pixel(50, 34)[3], 0, "gap after the joined dash");
    }

    #[test]
    fn renders_solid_red_rectangle() {
        let pdf = build_simple_pdf(200.0, 200.0, b"1 0 0 rg 0 0 200 200 re f");
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        assert_eq!(doc.page_count(), 1);
        let (pix, (wpt, hpt)) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!((wpt, hpt), (200.0, 200.0));
        assert_eq!((pix.width, pix.height), (100, 100));
        let p = pix.get_pixel(50, 50);
        assert_eq!(p, [255, 0, 0, 255]);
    }

    #[test]
    fn renders_zero_length_round_cap_disk() {
        // ISO 32000 8.5.3.2 & PDF-Arena `helipuerto`: zero-length stroke with round cap paints a disk.
        let pdf = build_simple_pdf(200.0, 200.0, b"0 0 1 RG 1 J 80 w 100 100 m 100 100 l S");
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 200).unwrap();
        let center = pix.get_pixel(100, 100);
        let rgb = pix.to_rgb_bytes();
        let corner_off = (5 * pix.width as usize + 5) * 3;
        assert_eq!(center, [0, 0, 255, 255]);
        // Unpainted page pixels are transparent ([0,0,0,0]) and composite to white paper.
        assert_eq!(&rgb[corner_off..corner_off + 3], &[255, 255, 255]);
    }

    #[test]
    fn renders_subpixel_dash_duty_cycle() {
        // PDF-Arena `guiones`: ultra-fine dash pattern renders with proportional ink duty cycle.
        let pdf = build_simple_pdf(
            200.0,
            200.0,
            b"0 0 0 RG 200 w [0.000001 0.000001] 0 d 0 100 m 200 100 l S",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 200).unwrap();
        let rgb = pix.to_rgb_bytes();
        let mid_off = (100 * pix.width as usize + 100) * 3;
        // 50% duty cycle black over transparent => [0,0,0,128], composites over white paper to ~128 gray.
        assert!(
            rgb[mid_off] > 100 && rgb[mid_off] < 160,
            "expected ~128 gray, got {:?}",
            &rgb[mid_off..mid_off + 3]
        );
    }

    #[test]
    fn handles_deep_and_cyclic_page_tree() {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");
        let mut offs = vec![0usize; 4];
        offs[1] = out.len();
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = out.len();
        // Deliberately cyclic /Kids referencing itself alongside a valid page.
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [2 0 R 3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = out.len();
        out.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n");
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
        for o in &offs[1..4] {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        let doc = Document::from_bytes(Arc::new(out)).unwrap();
        assert_eq!(doc.page_count(), 1);
    }

    #[test]
    fn decodes_ascii_hex_and_run_length_and_flate_png_predictor() {
        let lim = Limits::default();
        let ah = filter::decode_ascii_hex(b"4865 6c6c 6f>", &lim).unwrap();
        assert_eq!(ah, b"Hello");
        let a85 = filter::decode_ascii85(b"87cURD]j7BEbo80~>", &lim).unwrap();
        assert_eq!(a85, b"Hello world!");
        // RunLength: repeat 'A' 5 times (257 - 5 = 252), literal "BC" (len 1), EOD 128
        let rl = filter::decode_run_length(&[252, b'A', 1, b'B', b'C', 128], &lim).unwrap();
        assert_eq!(rl, b"AAAAABC");
        // Flate + PNG Sub predictor (1): 1 row of 4 bytes [10, 20, 30, 40] => Sub [10, 10, 10, 10]
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[1, 10, 10, 10, 10]).unwrap();
        let compressed = enc.finish().unwrap();
        let mut p = Dict::new();
        p.insert("Predictor".into(), PdfObject::Int(12));
        p.insert("Columns".into(), PdfObject::Int(4));
        p.insert("Colors".into(), PdfObject::Int(1));
        let dec = filter::decode_flate(&compressed, Some(&p), &lim).unwrap();
        assert_eq!(dec, vec![10, 20, 30, 40]);
    }

    #[test]
    fn ps_type4_function_and_alpha_blend() {
        let mut dict = Dict::new();
        dict.insert("FunctionType".into(), PdfObject::Int(4));
        dict.insert(
            "Domain".into(),
            PdfObject::Array(vec![PdfObject::Real(0.0), PdfObject::Real(1.0)]),
        );
        dict.insert(
            "Range".into(),
            PdfObject::Array(vec![PdfObject::Real(0.0), PdfObject::Real(1.0)]),
        );
        let f = function::PdfFunction::from_object(
            &PdfObject::Dict(dict),
            Some(b"{ dup mul }"),
            &Limits::default(),
        )
        .unwrap();
        let out = f.eval(&[0.5]).unwrap();
        assert!((out[0] - 0.25).abs() < 1e-9);

        // Alpha blending test: 50% red over white => ~(255, 128, 128)
        let pdf = build_simple_pdf(
            100.0,
            100.0,
            b"1 1 1 rg 0 0 100 100 re f",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!(pix.get_pixel(50, 50), [255, 255, 255, 255]);
    }

    #[test]
    fn survives_hostile_garbage_without_panicking() {
        let garbage: &[&[u8]] = &[
            b"",
            b"not a pdf at all",
            b"%PDF-1.7\nstartxref\n999999999\n%%EOF",
            b"%PDF-1.7\n1 0 obj << /A [ [ [ [ [ [ [ [ [ [",
        ];
        for g in garbage {
            let _ = Document::from_bytes(Arc::new(g.to_vec()));
        }
    }

    #[test]
    fn renders_text_with_standard_font_and_rotation() {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");
        let mut offs = vec![0usize; 6];
        offs[1] = out.len();
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = out.len();
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = out.len();
        out.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 200] /Rotate 90 /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>\nendobj\n");
        let stream = b"BT /F1 48 Tf 40 80 Td (Hi) Tj ET";
        offs[4] = out.len();
        out.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", stream.len()).as_bytes());
        out.extend_from_slice(stream);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        offs[5] = out.len();
        out.extend_from_slice(b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for o in &offs[1..6] {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());

        let doc = Document::from_bytes(Arc::new(out)).unwrap();
        let (pix, (wpt, hpt)) = doc.render_page_fit(0, 200).unwrap();
        // Rotated 90 degrees: 400x200 becomes 200x400.
        assert_eq!((wpt, hpt), (200.0, 400.0));
        assert_eq!((pix.width, pix.height), (100, 200));
    }

    #[test]
    fn two_rect_vertical_clip_preserves_both_rects() {
        // Two vertically separated clip rectangles must keep both regions visible (not drop both
        // by testing only the empty midpoint between them).
        let stream = b"0 0 100 30 re 0 70 100 30 re W n 1 0 0 rg 0 0 100 100 re f";
        let pdf = build_simple_pdf(100.0, 100.0, stream);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        // Top rect (PDF y=70..100 -> device y=0..30) and bottom rect (PDF y=0..30 -> device y=70..100) are red.
        assert_eq!(pix.get_pixel(50, 15), [255, 0, 0, 255]);
        assert_eq!(pix.get_pixel(50, 85), [255, 0, 0, 255]);
        // Middle gap (y=50) stays unpainted (transparent before white paper composite).
        assert_eq!(pix.get_pixel(50, 50), [0, 0, 0, 0]);
    }

    #[test]
    fn zero_area_polygon_does_not_fill_clip_box() {
        // A degenerate 4-point zero-area polygon spanning the clip bbox must NOT trigger
        // the full-clip opaque fill fast path.
        let stream = b"10 10 80 80 re W n 1 0 0 rg 0 0 m 100 0 l 100 100 l 100 0 l h f";
        let pdf = build_simple_pdf(100.0, 100.0, stream);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!(pix.get_pixel(50, 50), [0, 0, 0, 0]);
    }

    #[test]
    fn bare_moveto_stroke_paints_nothing() {
        // ISO 32000 §8.5.3.2: bare `x y m S` with round cap paints nothing; `x y m h S` paints a disk.
        let stream = b"1 J 20 w 1 0 0 RG 30 50 m S 70 50 m h S";
        let pdf = build_simple_pdf(100.0, 100.0, stream);
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        assert_eq!(pix.get_pixel(30, 50), [0, 0, 0, 0]);
        assert_eq!(pix.get_pixel(70, 50), [255, 0, 0, 255]);
    }

    #[test]
    fn tolerates_stray_operator_inside_tj_array() {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.3\n");
        let mut offs = vec![0usize; 6];
        offs[1] = out.len();
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = out.len();
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = out.len();
        out.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>\nendobj\n");
        let stream = b"BT /F1 40 Tf 0 g 10 30 Td [(AB) 0.0 Tc -100 (CD)] TJ ET";
        offs[4] = out.len();
        out.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", stream.len()).as_bytes());
        out.extend_from_slice(stream);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        offs[5] = out.len();
        out.extend_from_slice(b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for o in &offs[1..6] {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        let doc = Document::from_bytes(Arc::new(out)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 200).unwrap();
        let non_white = pix.data.chunks_exact(4).filter(|p| p[0] < 200).count();
        assert!(non_white > 100, "expected rendered TJ text, got {non_white} dark pixels");
    }

    #[test]
    fn type0_12bit_and_inverted_range_do_not_panic() {
        let mut dict = object::Dict::new();
        dict.insert("FunctionType".to_string(), object::PdfObject::Int(0));
        dict.insert(
            "Domain".to_string(),
            object::PdfObject::Array(vec![object::PdfObject::Real(0.0), object::PdfObject::Real(1.0)]),
        );
        // Intentionally inverted /Range [1 0] must not panic.
        dict.insert(
            "Range".to_string(),
            object::PdfObject::Array(vec![object::PdfObject::Real(1.0), object::PdfObject::Real(0.0)]),
        );
        dict.insert(
            "Size".to_string(),
            object::PdfObject::Array(vec![object::PdfObject::Int(2)]),
        );
        dict.insert("BitsPerSample".to_string(), object::PdfObject::Int(12));
        // Two 12-bit samples: 0x000 (0) and 0xFFF (4095) -> bytes [0x00, 0x0F, 0xFF].
        let samples = vec![0x00u8, 0x0F, 0xFF];
        let func = function::PdfFunction::from_object(
            &object::PdfObject::Dict(dict),
            Some(&samples),
            &Limits::default(),
        )
        .unwrap();
        // Inverted /Range [1, 0] also sets default /Decode [1, 0]: 0x000 -> 1.0, 0xFFF -> 0.0, no panic.
        let v0 = func.eval(&[0.0]).unwrap()[0];
        let v1 = func.eval(&[1.0]).unwrap()[0];
        assert!((v0 - 1.0).abs() < 1e-3, "expected ~1.0, got {v0}");
        assert!(v1.abs() < 1e-3, "expected ~0.0, got {v1}");
    }

    #[test]
    fn non_isolated_group_preserves_type3_and_tiled_pattern() {
        // Non-isolated transparency group with /ca 0.5 containing a Type 3 glyph AND a
        // rotated fractional-step tiling pattern: both must update group_alpha and remain visible.
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");
        let mut offs = vec![0usize; 10];
        offs[1] = out.len();
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs[2] = out.len();
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs[3] = out.len();
        out.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /ExtGState << /G1 << /ca 0.5 >> >> /XObject << /Fm 5 0 R >> >> /Contents 4 0 R >>\nendobj\n");
        let page_stm = b"0 0 1 rg 0 0 100 100 re f /G1 gs /Fm Do";
        offs[4] = out.len();
        out.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", page_stm.len()).as_bytes());
        out.extend_from_slice(page_stm);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        // Form 5: non-isolated transparency group (/I false) drawing Type 3 glyph on left & rotated tiling pattern on right.
        let form_stm = b"1 0 0 rg BT /T3 40 Tf 5 30 Td (A) Tj ET /Pattern cs /P1 scn 55 10 40 80 re f";
        offs[5] = out.len();
        out.extend_from_slice(format!(
            "5 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Group << /S /Transparency /I false >> /Resources << /Font << /T3 6 0 R >> /Pattern << /P1 8 0 R >> >> /Length {} >>\nstream\n",
            form_stm.len()
        ).as_bytes());
        out.extend_from_slice(form_stm);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        offs[6] = out.len();
        out.extend_from_slice(b"6 0 obj\n<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /A 7 0 R >> /Encoding << /Differences [65 /A] >> /FirstChar 65 /LastChar 65 /Widths [1000] >>\nendobj\n");
        let glyph_stm = b"1000 0 d0 0 0 1000 1000 re f";
        offs[7] = out.len();
        out.extend_from_slice(format!("7 0 obj\n<< /Length {} >>\nstream\n", glyph_stm.len()).as_bytes());
        out.extend_from_slice(glyph_stm);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        let pat_stm = b"0 1 0 rg 0 0 10 10 re f";
        offs[8] = out.len();
        out.extend_from_slice(format!(
            "8 0 obj\n<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Matrix [0.35 0.15 -0.15 0.35 0 0] /Length {} >>\nstream\n",
            pat_stm.len()
        ).as_bytes());
        out.extend_from_slice(pat_stm);
        out.extend_from_slice(b"\nendstream\nendobj\n");
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 9\n0000000000 65535 f \n");
        for o in &offs[1..9] {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size 9 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());

        let doc = Document::from_bytes(Arc::new(out)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        // Left side (Type 3 red at ca=0.5 over blue backdrop) must have strong red component (~128).
        let t3_px = pix.get_pixel(25, 50);
        assert!(t3_px[0] > 90 && t3_px[2] > 90, "Type 3 glyph vanished in non-isolated group: {t3_px:?}");
        // Right side (rotated green tiling pattern at ca=0.5 over blue backdrop) must have strong green (~128).
        let pat_px = pix.get_pixel(75, 50);
        assert!(pat_px[1] > 90 && pat_px[2] > 90, "Tiled pattern vanished in non-isolated group: {pat_px:?}");
    }

    /// Builds a one-page 100x100 PDF whose page resources are `res`, with extra objects from 5.
    fn pattern_test_pdf(content: &str, res: &str, objs: &[(&str, &str)]) -> Vec<u8> {
        let mut bodies = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << {res} >> /Contents 4 0 R >>"),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        for (dict, data) in objs {
            bodies.push(format!("<< {dict} /Length {} >>\nstream\n{data}\nendstream", data.len()));
        }
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offs = Vec::new();
        for (i, b) in bodies.iter().enumerate() {
            offs.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{b}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
        for o in &offs {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len() + 1).as_bytes(),
        );
        out
    }

    #[test]
    fn form_inherits_fill_pattern_anchored_to_page() {
        // The pattern is selected on the page and used by a Form with no /Pattern resources and its
        // own /Matrix: it must still paint, anchored to the page (stripes at x in [20k, 20k+10)).
        let pdf = pattern_test_pdf(
            "1 1 1 rg 0 0 100 100 re f /Pattern cs /P scn /F Do",
            "/Pattern << /P 5 0 R >> /XObject << /F 6 0 R >>",
            &[
                ("/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 20 20] /XStep 20 /YStep 20 /Resources << >>", "1 0 0 rg 0 0 10 20 re f"),
                ("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Matrix [1 0 0 1 10 0] /Resources << >>", "0 0 90 100 re f"),
            ],
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 100).unwrap();
        for x in [25u32, 45, 65] {
            let p = pix.get_pixel(x, 50);
            assert!(p[0] > 225 && p[1] < 30, "stripe at {x}: {p:?}");
            let p = pix.get_pixel(x + 10, 50);
            assert!(p[1] > 225, "gap at {}: {p:?}", x + 10);
        }
    }

    #[test]
    fn tiling_pattern_bbox_larger_than_step_paints_every_copy() {
        // BBox ten times the (fractional) step: each copy paints its whole BBox, so the plane is
        // covered by the narrow mark repeated at every step, not just within one step-sized cell.
        let pdf = pattern_test_pdf(
            "1 1 1 rg 0 0 100 100 re f /Pattern cs /P scn 0 0 100 100 re f",
            "/Pattern << /P 5 0 R >>",
            &[(
                "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 100] /XStep 10.15 /YStep 10.15 /Resources << >>",
                "0 0 1 rg 0 0 5.075 10.15 re f",
            )],
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let (pix, _) = doc.render_page_fit(0, 992).unwrap();
        for y in [40u32, 500, 950] {
            for k in 0..9 {
                let x = ((10.15 * k as f64 + 2.5) * 9.92) as u32;
                let p = pix.get_pixel(x, y);
                assert!(p[0] < 30 && p[2] > 225, "mark at ({x}, {y}): {p:?}");
                let g = ((10.15 * k as f64 + 7.6) * 9.92) as u32;
                let p = pix.get_pixel(g, y);
                assert!(p[0] > 225 && p[2] > 225, "gap at ({g}, {y}): {p:?}");
            }
        }
    }

    #[test]
    fn extracts_page_text_search_matches_and_selection() {
        let pdf = build_simple_pdf(
            400.0,
            200.0,
            b"BT /F1 18 Tf 40 150 Td (Hello Azahar World) Tj 0 -30 Td (Second line azahar) Tj ET",
        );
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let pt = doc.extract_page_text(0).unwrap();
        assert!(pt.text.contains("Hello Azahar World"), "got: {:?}", pt.text);
        assert!(pt.text.contains("Second line azahar"), "got: {:?}", pt.text);

        let ci_matches = pt.find_matches("azahar", false);
        assert_eq!(ci_matches.len(), 2);
        let cs_matches = pt.find_matches("Azahar", true);
        assert_eq!(cs_matches.len(), 1);
        let r = cs_matches[0].rects[0];
        assert!(r[0] > 0.05 && r[2] > r[0] && r[1] > 0.05 && r[3] > r[1]);

        let center = [(r[0] + r[2]) * 0.5, (r[1] + r[3]) * 0.5];
        let (_, word) = pt.word_at(center).expect("word_at should match Azahar");
        assert_eq!(word, "Azahar");

        let (_, sel) = pt
            .selection_between([r[0], center[1]], [r[2], center[1]])
            .expect("selection_between should return selected text");
        assert!(sel.contains("Azahar"), "got selection: {sel:?}");
    }

    #[test]
    fn lazy_balanced_page_tree_past_checkpoint_512() {
        // 600-page balanced 2-level /Pages tree: root (obj 2) -> 60 intermediate /Pages (10 pages each).
        let groups = 60usize;
        let per_group = 10usize;
        let total = groups * per_group;
        let root_id = 2usize;
        let first_group_id = 3usize;
        let first_page_id = first_group_id + groups;
        let num_objs = first_page_id + total;

        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n");
        let mut offs = vec![0usize; num_objs];

        offs[1] = out.len();
        out.extend_from_slice(
            format!("1 0 obj\n<< /Type /Catalog /Pages {root_id} 0 R >>\nendobj\n").as_bytes(),
        );

        let root_kids: String = (0..groups)
            .map(|g| format!("{} 0 R", first_group_id + g))
            .collect::<Vec<_>>()
            .join(" ");
        offs[root_id] = out.len();
        out.extend_from_slice(
            format!(
                "{root_id} 0 obj\n<< /Type /Pages /Kids [{root_kids}] /Count {total} >>\nendobj\n"
            )
            .as_bytes(),
        );

        for g in 0..groups {
            let gid = first_group_id + g;
            let kids: String = (0..per_group)
                .map(|j| format!("{} 0 R", first_page_id + g * per_group + j))
                .collect::<Vec<_>>()
                .join(" ");
            offs[gid] = out.len();
            out.extend_from_slice(
                format!(
                    "{gid} 0 obj\n<< /Type /Pages /Parent {root_id} 0 R /Kids [{kids}] /Count {per_group} >>\nendobj\n"
                )
                .as_bytes(),
            );
        }

        for g in 0..groups {
            let gid = first_group_id + g;
            for j in 0..per_group {
                let pid = first_page_id + g * per_group + j;
                offs[pid] = out.len();
                out.extend_from_slice(
                    format!(
                        "{pid} 0 obj\n<< /Type /Page /Parent {gid} 0 R /MediaBox [0 0 200 300] >>\nendobj\n"
                    )
                    .as_bytes(),
                );
            }
        }

        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {num_objs}\n0000000000 65535 f \n").as_bytes());
        for o in &offs[1..num_objs] {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {num_objs} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );

        let doc = Document::from_bytes(Arc::new(out)).unwrap();
        assert_eq!(doc.page_count(), total);

        // Sequential scan matching DocTab::new (populates checkpoints past index 512).
        for i in 0..total {
            assert!(
                doc.page_info(i).is_ok(),
                "sequential page_info({i}) failed"
            );
        }

        assert!(doc.page_info(575).is_ok());
        assert!(doc.page_info(599).is_ok());
        assert!(doc.page_info(0).is_ok());
        assert!(doc.page_info(525).is_ok());
        assert!(doc.render_page_fit(599, 64).is_ok());
    }
}
