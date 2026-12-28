use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::limits::Limits;
use crate::path::Path;
use crate::type1_cff::CffOrType1Font;

/// Parsed font wrapper supporting embedded TrueType/OpenType/CFF/Type1,
/// system font substitution for Standard-14 fonts, and a built-in fallback.
#[derive(Clone)]
pub struct LoadedFont {
    pub font_data: Option<Arc<Vec<u8>>>,
    pub cff_or_t1: Option<Arc<CffOrType1Font>>,
    pub code_names: HashMap<u8, String>,
    pub face_index: u32,
    pub units_per_em: f64,
    pub widths: HashMap<u16, f64>, // in 1000-unit glyph space
    pub default_width: f64,
    pub is_cid: bool,
    pub is_vertical: bool,
    pub dw2: [f64; 2], // [vy, w1y] in 1000-unit space; ISO default [880, -1000]
    pub to_unicode: HashMap<u16, char>,
    pub cid_cmap: Vec<(u16, u16, u16)>, // (lo_code, hi_code, start_cid)
    pub code_byte_lens: Vec<(u32, u32, usize)>, // codespacerange (lo, hi, byte_len)
    pub code_to_char: [Option<char>; 256],
}

impl Default for LoadedFont {
    fn default() -> Self {
        Self {
            font_data: None,
            cff_or_t1: None,
            code_names: HashMap::new(),
            face_index: 0,
            units_per_em: 1000.0,
            widths: HashMap::new(),
            default_width: 550.0,
            is_cid: false,
            is_vertical: false,
            dw2: [880.0, -1000.0],
            to_unicode: HashMap::new(),
            cid_cmap: Vec::new(),
            code_byte_lens: Vec::new(),
            code_to_char: [None; 256],
        }
    }
}

impl LoadedFont {
    pub fn from_embedded(data: Vec<u8>) -> Self {
        let arc = Arc::new(data);
        let upm = ttf_parser::Face::parse(&arc, 0)
            .map(|f| f.units_per_em() as f64)
            .unwrap_or(1000.0);
        Self {
            font_data: Some(arc),
            face_index: 0,
            units_per_em: upm.max(1.0),
            ..Default::default()
        }
    }

    pub fn from_standard_name(base_font: &str) -> Self {
        let lower = base_font.to_ascii_lowercase();
        let sys_data = load_system_font(&lower);
        let mut f = match sys_data {
            Some(arc) => {
                let upm = ttf_parser::Face::parse(&arc, 0)
                    .map(|face| face.units_per_em() as f64)
                    .unwrap_or(1000.0);
                Self {
                    font_data: Some(arc),
                    face_index: 0,
                    units_per_em: upm.max(1.0),
                    ..Default::default()
                }
            }
            None => Self::default(),
        };
        if lower.contains("courier") || lower.contains("mono") {
            f.default_width = 600.0;
        } else if lower.contains("times") || lower.contains("serif") {
            f.default_width = 480.0;
        } else {
            f.default_width = 556.0;
        }
        f
    }

    /// Return glyph advance width in PDF text-space units (1/1000 em).
    pub fn advance_width(&self, code: u16, ch: char) -> f64 {
        if let Some(&w) = self.widths.get(&code) {
            return w;
        }
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                let gid = face
                    .glyph_index(ch)
                    .or_else(|| (code < u16::MAX).then_some(ttf_parser::GlyphId(code)));
                if let Some(gid) = gid {
                    if let Some(adv) = face.glyph_hor_advance(gid) {
                        return adv as f64 / self.units_per_em * 1000.0;
                    }
                }
            }
        }
        if ch == ' ' {
            278.0
        } else {
            self.default_width
        }
    }

    /// Extract glyph outline in normalized 1-em coordinates (baseline at y=0, cap-height ~0.72).
    pub fn glyph_outline(&self, code: u16, ch: char, limits: &Limits) -> Path {
        if let Some(ref cff) = self.cff_or_t1 {
            let name = (code < 256)
                .then(|| self.code_names.get(&(code as u8)).map(String::as_str))
                .flatten();
            if let Some(p) = cff.outline(name, code, limits) {
                if !p.is_empty() {
                    return p;
                }
            }
        }
        let cid = self.map_cid(code);
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                let gid = if self.is_cid {
                    Some(ttf_parser::GlyphId(cid))
                        .filter(|g| g.0 < face.number_of_glyphs())
                        .or_else(|| face.glyph_index(ch))
                } else {
                    face.glyph_index(ch)
                        .or_else(|| (cid < face.number_of_glyphs()).then_some(ttf_parser::GlyphId(cid)))
                };
                if let Some(gid) = gid {
                    let mut builder = TtfPathBuilder {
                        path: Path::new(),
                        scale: 1.0 / self.units_per_em,
                        limits,
                        ops: 0,
                        aborted: false,
                    };
                    if face.outline_glyph(gid, &mut builder).is_some() && !builder.aborted {
                        return builder.path;
                    }
                    return Path::new();
                }
            }
        }
        // Minimal geometric fallback rectangle so missing fonts still show readable boxes.
        let mut p = Path::new();
        if !ch.is_whitespace() {
            let _ = p.rect(0.08, 0.0, 0.42, 0.65, limits);
        }
        p
    }

    /// Decode next character code from `bytes[pos..]` honoring embedded codespace ranges.
    pub fn next_code(&self, bytes: &[u8], pos: usize) -> (u16, usize) {
        if !self.code_byte_lens.is_empty() {
            for &(lo, hi, blen) in &self.code_byte_lens {
                if pos + blen <= bytes.len() {
                    let mut val = 0u32;
                    for k in 0..blen {
                        val = (val << 8) | bytes[pos + k] as u32;
                    }
                    if val >= lo && val <= hi {
                        return ((val & 0xFFFF) as u16, blen);
                    }
                }
            }
        }
        if self.is_cid && pos + 1 < bytes.len() {
            (u16::from_be_bytes([bytes[pos], bytes[pos + 1]]), 2)
        } else {
            (bytes[pos] as u16, 1)
        }
    }

    /// Map a raw character code through an embedded CMap's cidrange table if present.
    pub fn map_cid(&self, code: u16) -> u16 {
        for &(lo, hi, start_cid) in &self.cid_cmap {
            if code >= lo && code <= hi {
                return start_cid.saturating_add(code - lo);
            }
        }
        code
    }

    pub fn decode_code(&self, code: u16) -> char {
        let mapped = self.map_cid(code);
        if mapped != code {
            return char::from_u32(mapped as u32).unwrap_or(' ');
        }
        if let Some(&ch) = self.to_unicode.get(&code) {
            return ch;
        }
        if code < 256 {
            if let Some(ch) = self.code_to_char[code as usize] {
                return ch;
            }
            return win_ansi_decode(code as u8);
        }
        char::from_u32(code as u32).unwrap_or(' ')
    }
}

struct TtfPathBuilder<'a> {
    path: Path,
    scale: f64,
    limits: &'a Limits,
    ops: usize,
    aborted: bool,
}

impl TtfPathBuilder<'_> {
    #[inline]
    fn tick(&mut self) -> bool {
        if self.aborted {
            return false;
        }
        self.ops += 1;
        if self.ops > 25_000 {
            self.aborted = true;
            return false;
        }
        true
    }
}

impl ttf_parser::OutlineBuilder for TtfPathBuilder<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        if !self.tick() {
            return;
        }
        self.path
            .move_to(x as f64 * self.scale, y as f64 * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        if !self.tick() {
            return;
        }
        let _ = self
            .path
            .line_to(x as f64 * self.scale, y as f64 * self.scale, self.limits);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        if !self.tick() {
            return;
        }
        let _ = self.path.quad_to(
            x1 as f64 * self.scale,
            y1 as f64 * self.scale,
            x as f64 * self.scale,
            y as f64 * self.scale,
            0.008,
            self.limits,
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        if !self.tick() {
            return;
        }
        let _ = self.path.cubic_to(
            x1 as f64 * self.scale,
            y1 as f64 * self.scale,
            x2 as f64 * self.scale,
            y2 as f64 * self.scale,
            x as f64 * self.scale,
            y as f64 * self.scale,
            0.008,
            self.limits,
        );
    }

    fn close(&mut self) {
        if self.aborted {
            return;
        }
        self.path.close();
    }
}

/// Basic WinAnsiEncoding mapping for bytes 0x80..=0x9F.
pub fn win_ansi_decode(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => other as char,
    }
}

/// Parsed embedded CMap tables (`codespacerange`, `cidrange`, `cidchar`).
#[derive(Default)]
pub struct EmbeddedCMap {
    pub code_byte_lens: Vec<(u32, u32, usize)>,
    pub cid_ranges: Vec<(u16, u16, u16)>,
}

pub fn parse_cid_cmap(data: &[u8]) -> EmbeddedCMap {
    let mut out = EmbeddedCMap::default();
    let text = String::from_utf8_lossy(data);
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.ends_with("begincodespacerange") {
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt.starts_with("endcodespacerange") {
                    break;
                }
                let toks = extract_hex_tokens(lt);
                if out.code_byte_lens.len() < 1024 && toks.len() >= 2 {
                    let blen = (toks[0].trim().len() / 2).max(1);
                    if let (Ok(lo), Ok(hi)) = (
                        u32::from_str_radix(toks[0].trim(), 16),
                        u32::from_str_radix(toks[1].trim(), 16),
                    ) {
                        out.code_byte_lens.push((lo, hi, blen));
                    }
                }
            }
        } else if trimmed.ends_with("begincidrange") {
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt.starts_with("endcidrange") {
                    break;
                }
                let toks = extract_hex_tokens(lt);
                if out.cid_ranges.len() < 65_536 && toks.len() >= 2 {
                    let after = lt.rsplit('>').next().unwrap_or("").trim();
                    if let (Some(lo), Some(hi), Ok(cid0)) = (
                        parse_u16_hex(&toks[0]),
                        parse_u16_hex(&toks[1]),
                        after.parse::<u16>(),
                    ) {
                        out.cid_ranges.push((lo, hi, cid0));
                    }
                }
            }
        } else if trimmed.ends_with("begincidchar") {
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt.starts_with("endcidchar") {
                    break;
                }
                let toks = extract_hex_tokens(lt);
                if !toks.is_empty() {
                    let after = lt.rsplit('>').next().unwrap_or("").trim();
                    if let (Some(code), Ok(cid)) = (parse_u16_hex(&toks[0]), after.parse::<u16>()) {
                        out.cid_ranges.push((code, code, cid));
                    }
                }
            }
        }
    }
    out
}

/// Parse a minimal `/ToUnicode` CMap stream (`beginbfchar` and `beginbfrange`).
pub fn parse_tounicode_cmap(data: &[u8]) -> HashMap<u16, char> {
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(data);
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.ends_with("beginbfchar") {
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt.starts_with("endbfchar") {
                    break;
                }
                let tokens = extract_hex_tokens(lt);
                if tokens.len() >= 2 {
                    if let (Some(src), Some(dst)) = (parse_u16_hex(&tokens[0]), parse_char_hex(&tokens[1])) {
                        map.insert(src, dst);
                    }
                }
            }
        } else if trimmed.ends_with("beginbfrange") {
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt.starts_with("endbfrange") {
                    break;
                }
                let tokens = extract_hex_tokens(lt);
                if tokens.len() >= 3 {
                    if let (Some(lo), Some(hi), Some(dst0)) = (
                        parse_u16_hex(&tokens[0]),
                        parse_u16_hex(&tokens[1]),
                        parse_u16_hex(&tokens[2]),
                    ) {
                        for (i, code) in (lo..=hi).enumerate() {
                            if let Some(ch) = char::from_u32(dst0 as u32 + i as u32) {
                                map.insert(code, ch);
                            }
                        }
                    }
                }
            }
        }
    }
    map
}

fn extract_hex_tokens(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        if let Some(end) = after.find('>') {
            out.push(&after[..end]);
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

fn parse_u16_hex(s: &str) -> Option<u16> {
    u16::from_str_radix(s.trim(), 16).ok()
}

fn parse_char_hex(s: &str) -> Option<char> {
    let v = u32::from_str_radix(s.trim(), 16).ok()?;
    char::from_u32(v)
}

fn load_system_font(lower_name: &str) -> Option<Arc<Vec<u8>>> {
    static SANS: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SANS_BOLD: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SERIF: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static MONO: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();

    if lower_name.contains("courier") || lower_name.contains("mono") {
        return MONO
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/cour.ttf",
                    "C:/Windows/Fonts/consola.ttf",
                    "/System/Library/Fonts/Supplemental/Courier New.ttf",
                    "/System/Library/Fonts/Menlo.ttc",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
                ])
            })
            .clone();
    }
    if lower_name.contains("times") || lower_name.contains("serif") {
        return SERIF
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/times.ttf",
                    "C:/Windows/Fonts/georgia.ttf",
                    "/System/Library/Fonts/Supplemental/Times New Roman.ttf",
                    "/System/Library/Fonts/Times.ttc",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
                ])
            })
            .clone();
    }
    if lower_name.contains("bold") {
        if let Some(f) = SANS_BOLD
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/arialbd.ttf",
                    "C:/Windows/Fonts/segoeuib.ttf",
                    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }
    SANS.get_or_init(|| {
        find_first_font(&[
            "C:/Windows/Fonts/arial.ttf",
            "C:/Windows/Fonts/segoeui.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ])
    })
    .clone()
}

fn find_first_font(candidates: &[&str]) -> Option<Arc<Vec<u8>>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if ttf_parser::Face::parse(&bytes, 0).is_ok() {
                return Some(Arc::new(bytes));
            }
        }
    }
    None
}
