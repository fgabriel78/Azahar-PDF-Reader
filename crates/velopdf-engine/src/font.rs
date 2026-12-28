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
    pub is_embedded: bool,
    pub is_symbolic: bool,
    pub has_explicit_encoding: bool,
    pub dw2: [f64; 2], // [vy, w1y] in 1000-unit space; ISO default [880, -1000]
    pub to_unicode: HashMap<u16, char>,
    pub cid_cmap: Vec<(u16, u16, u16)>, // (lo_code, hi_code, start_cid)
    pub cid_to_gid: Option<Vec<u16>>,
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
            is_embedded: false,
            is_symbolic: false,
            has_explicit_encoding: false,
            dw2: [880.0, -1000.0],
            to_unicode: HashMap::new(),
            cid_cmap: Vec::new(),
            cid_to_gid: None,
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
            is_embedded: true,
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

    /// Resolve a TrueType glyph ID following ISO 32000-1 §9.6.6.4.
    fn resolve_ttf_glyph_id(
        &self,
        face: &ttf_parser::Face<'_>,
        code: u16,
        ch: char,
    ) -> Option<ttf_parser::GlyphId> {
        let num_glyphs = face.number_of_glyphs();
        let valid_nonzero =
            |g: Option<ttf_parser::GlyphId>| g.filter(|gid| gid.0 != 0 && gid.0 < num_glyphs);

        if self.is_cid {
            let cid = self.map_cid(code);
            let mapped_gid = self
                .cid_to_gid
                .as_ref()
                .and_then(|m| m.get(cid as usize).copied())
                .unwrap_or(cid);
            return if self.is_embedded {
                Some(ttf_parser::GlyphId(mapped_gid))
                    .filter(|g| g.0 < num_glyphs)
                    .or_else(|| face.glyph_index(ch))
            } else {
                face.glyph_index(ch)
                    .or_else(|| Some(ttf_parser::GlyphId(mapped_gid)).filter(|g| g.0 < num_glyphs))
            };
        }

        if self.is_embedded {
            let has_cmap = face.tables().cmap.is_some();
            if self.is_symbolic || !self.has_explicit_encoding {
                // ISO 32000-1 §9.6.6.4: Symbolic or unencoded embedded TrueType.
                let mut saw_zero_cmap = false;

                // 1. Windows Symbol (3, 0): try 0xF000 | code, then raw code.
                if let Some(g) =
                    lookup_cmap_subtable(face, ttf_parser::PlatformId::Windows, 0, 0xF000 | (code as u32 & 0xFF))
                {
                    if g.0 != 0 && g.0 < num_glyphs {
                        return Some(g);
                    }
                    saw_zero_cmap = true;
                }
                if let Some(g) =
                    lookup_cmap_subtable(face, ttf_parser::PlatformId::Windows, 0, code as u32)
                {
                    if g.0 != 0 && g.0 < num_glyphs {
                        return Some(g);
                    }
                    saw_zero_cmap = true;
                }

                // 2. Macintosh Roman (1, 0): direct raw code mapping (covers format 0/6 subsets).
                if let Some(g) =
                    lookup_cmap_subtable(face, ttf_parser::PlatformId::Macintosh, 0, code as u32)
                {
                    if g.0 != 0 && g.0 < num_glyphs {
                        return Some(g);
                    }
                    saw_zero_cmap = true;
                }

                // 2b. Windows Unicode (3, 1): raw code mapping (covers identity/raw fmt6 subsets).
                if let Some(g) =
                    valid_nonzero(lookup_cmap_subtable(face, ttf_parser::PlatformId::Windows, 1, code as u32))
                {
                    return Some(g);
                }

                // 3. Unicode cmap fallback.
                if let Some(g) = valid_nonzero(face.glyph_index(ch)) {
                    return Some(g);
                }

                // 4. `post` table glyph name lookup.
                if code < 256 {
                    if let Some(name) = self.code_names.get(&(code as u8)) {
                        if let Some(g) = valid_nonzero(face.glyph_index_by_name(name)) {
                            return Some(g);
                        }
                    }
                }

                // 5. Respect explicit .notdef from (1,0)/(3,0); otherwise fall back to raw GID.
                if saw_zero_cmap {
                    return Some(ttf_parser::GlyphId(0));
                }
                return (code < num_glyphs).then_some(ttf_parser::GlyphId(code));
            } else {
                // Non-symbolic TrueType with explicit /Encoding (ISO 32000 §9.6.6.4):
                // 1. Windows Unicode (3,1) cmap.
                if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                    face,
                    ttf_parser::PlatformId::Windows,
                    1,
                    ch as u32,
                )) {
                    return Some(g);
                }
                // 1b. Macintosh Roman (1,0) via the character's MacRoman code.
                if let Some(mac_b) = char_to_mac_roman(ch) {
                    if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                        face,
                        ttf_parser::PlatformId::Macintosh,
                        0,
                        mac_b as u32,
                    )) {
                        return Some(g);
                    }
                }
                // 1c. Any other Unicode cmap.
                if let Some(g) = valid_nonzero(face.glyph_index(ch)) {
                    return Some(g);
                }

                // 2. `post` table glyph name lookup.
                if code < 256 {
                    if let Some(name) = self.code_names.get(&(code as u8)) {
                        if let Some(g) = valid_nonzero(face.glyph_index_by_name(name)) {
                            return Some(g);
                        }
                    }
                }

                // 3. Macintosh (1, 0): via MacRoman char mapping, or raw code if no Unicode cmap.
                if let Some(mac_b) = char_to_mac_roman(ch) {
                    if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                        face,
                        ttf_parser::PlatformId::Macintosh,
                        0,
                        mac_b as u32,
                    )) {
                        return Some(g);
                    }
                }
                let has_unicode_cmap = face
                    .tables()
                    .cmap
                    .is_some_and(|c| c.subtables.into_iter().any(|s| s.is_unicode()));
                if !has_unicode_cmap {
                    if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                        face,
                        ttf_parser::PlatformId::Macintosh,
                        0,
                        code as u32,
                    )) {
                        return Some(g);
                    }
                }

                // 4. Windows Symbol (3, 0).
                if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                    face,
                    ttf_parser::PlatformId::Windows,
                    0,
                    0xF000 | (code as u32 & 0xFF),
                )) {
                    return Some(g);
                }
                if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                    face,
                    ttf_parser::PlatformId::Windows,
                    0,
                    code as u32,
                )) {
                    return Some(g);
                }

                // 5. Fallback.
                if has_cmap {
                    return Some(ttf_parser::GlyphId(0));
                }
                return (code < num_glyphs).then_some(ttf_parser::GlyphId(code));
            }
        }

        // System substitute font.
        face.glyph_index(ch)
            .or_else(|| (code < num_glyphs).then_some(ttf_parser::GlyphId(code)))
    }

    /// Return glyph advance width in PDF text-space units (1/1000 em).
    pub fn advance_width(&self, code: u16, ch: char) -> f64 {
        let width_key = if self.is_cid { self.map_cid(code) } else { code };
        if let Some(&w) = self.widths.get(&width_key) {
            return w;
        }
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                if let Some(gid) = self.resolve_ttf_glyph_id(&face, code, ch) {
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
        let cid = self.map_cid(code);
        if let Some(ref cff) = self.cff_or_t1 {
            if self.is_cid {
                if let Some(p) = cff.outline_cid(cid) {
                    return p;
                }
                return Path::new();
            }
            let name = (code < 256)
                .then(|| {
                    self.code_names
                        .get(&(code as u8))
                        .or_else(|| cff.builtin_encoding.get(&(code as u8)))
                        .map(String::as_str)
                })
                .flatten();
            if let Some(p) = cff.outline(name, code, limits) {
                if !p.is_empty() {
                    return p;
                }
            }
            if let Some(p) = cff.outline(None, code, limits) {
                if !p.is_empty() {
                    return p;
                }
            }
            return Path::new();
        }
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                if let Some(gid) = self.resolve_ttf_glyph_id(&face, code, ch) {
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
        if let Some(&ch) = self.to_unicode.get(&code) {
            return ch;
        }
        let mapped = self.map_cid(code);
        if mapped != code {
            return char::from_u32(mapped as u32).unwrap_or(' ');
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

/// MacRomanEncoding mapping for bytes 0x80..=0xFF.
pub fn mac_roman_decode(b: u8) -> char {
    if b < 0x80 {
        return b as char;
    }
    const TABLE: [char; 128] = [
        'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è',
        'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü',
        '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø',
        '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø',
        '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', '\u{00A0}', 'À', 'Ã', 'Õ', 'Œ', 'œ',
        '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ',
        '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó', 'Ô',
        '\u{F8FF}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛', 'ˇ',
    ];
    TABLE[(b - 0x80) as usize]
}

/// Adobe StandardEncoding glyph name lookup (ISO 32000-1 Annex D.2).
pub fn standard_encoding_name(code: u8) -> Option<&'static str> {
    match code {
        0x20 => Some("space"),
        0x21 => Some("exclam"),
        0x22 => Some("quotedbl"),
        0x23 => Some("numbersign"),
        0x24 => Some("dollar"),
        0x25 => Some("percent"),
        0x26 => Some("ampersand"),
        0x27 => Some("quoteright"),
        0x28 => Some("parenleft"),
        0x29 => Some("parenright"),
        0x2A => Some("asterisk"),
        0x2B => Some("plus"),
        0x2C => Some("comma"),
        0x2D => Some("hyphen"),
        0x2E => Some("period"),
        0x2F => Some("slash"),
        0x30 => Some("zero"),
        0x31 => Some("one"),
        0x32 => Some("two"),
        0x33 => Some("three"),
        0x34 => Some("four"),
        0x35 => Some("five"),
        0x36 => Some("six"),
        0x37 => Some("seven"),
        0x38 => Some("eight"),
        0x39 => Some("nine"),
        0x3A => Some("colon"),
        0x3B => Some("semicolon"),
        0x3C => Some("less"),
        0x3D => Some("equal"),
        0x3E => Some("greater"),
        0x3F => Some("question"),
        0x40 => Some("at"),
        0x41 => Some("A"), 0x42 => Some("B"), 0x43 => Some("C"), 0x44 => Some("D"),
        0x45 => Some("E"), 0x46 => Some("F"), 0x47 => Some("G"), 0x48 => Some("H"),
        0x49 => Some("I"), 0x4A => Some("J"), 0x4B => Some("K"), 0x4C => Some("L"),
        0x4D => Some("M"), 0x4E => Some("N"), 0x4F => Some("O"), 0x50 => Some("P"),
        0x51 => Some("Q"), 0x52 => Some("R"), 0x53 => Some("S"), 0x54 => Some("T"),
        0x55 => Some("U"), 0x56 => Some("V"), 0x57 => Some("W"), 0x58 => Some("X"),
        0x59 => Some("Y"), 0x5A => Some("Z"),
        0x5B => Some("bracketleft"),
        0x5C => Some("backslash"),
        0x5D => Some("bracketright"),
        0x5E => Some("asciicircum"),
        0x5F => Some("underscore"),
        0x60 => Some("quoteleft"),
        0x61 => Some("a"), 0x62 => Some("b"), 0x63 => Some("c"), 0x64 => Some("d"),
        0x65 => Some("e"), 0x66 => Some("f"), 0x67 => Some("g"), 0x68 => Some("h"),
        0x69 => Some("i"), 0x6A => Some("j"), 0x6B => Some("k"), 0x6C => Some("l"),
        0x6D => Some("m"), 0x6E => Some("n"), 0x6F => Some("o"), 0x70 => Some("p"),
        0x71 => Some("q"), 0x72 => Some("r"), 0x73 => Some("s"), 0x74 => Some("t"),
        0x75 => Some("u"), 0x76 => Some("v"), 0x77 => Some("w"), 0x78 => Some("x"),
        0x79 => Some("y"), 0x7A => Some("z"),
        0x7B => Some("braceleft"),
        0x7C => Some("bar"),
        0x7D => Some("braceright"),
        0x7E => Some("asciitilde"),
        0xA1 => Some("exclamdown"),
        0xA2 => Some("cent"),
        0xA3 => Some("sterling"),
        0xA4 => Some("fraction"),
        0xA5 => Some("yen"),
        0xA6 => Some("florin"),
        0xA7 => Some("section"),
        0xA8 => Some("currency"),
        0xA9 => Some("quotesingle"),
        0xAA => Some("quotedblleft"),
        0xAB => Some("guillemotleft"),
        0xAC => Some("guilsinglleft"),
        0xAD => Some("guilsinglright"),
        0xAE => Some("fi"),
        0xAF => Some("fl"),
        0xB1 => Some("endash"),
        0xB2 => Some("dagger"),
        0xB3 => Some("daggerdbl"),
        0xB4 => Some("periodcentered"),
        0xB6 => Some("paragraph"),
        0xB7 => Some("bullet"),
        0xB8 => Some("quotesinglbase"),
        0xB9 => Some("quotedblbase"),
        0xBA => Some("quotedblright"),
        0xBB => Some("guillemotright"),
        0xBC => Some("ellipsis"),
        0xBD => Some("perthousand"),
        0xBF => Some("questiondown"),
        0xC1 => Some("grave"),
        0xC2 => Some("acute"),
        0xC3 => Some("circumflex"),
        0xC4 => Some("tilde"),
        0xC5 => Some("macron"),
        0xC6 => Some("breve"),
        0xC7 => Some("dotaccent"),
        0xC8 => Some("dieresis"),
        0xCA => Some("ring"),
        0xCB => Some("cedilla"),
        0xCD => Some("hungarumlaut"),
        0xCE => Some("ogonek"),
        0xCF => Some("caron"),
        0xD0 => Some("emdash"),
        0xE1 => Some("AE"),
        0xE3 => Some("ordfeminine"),
        0xE8 => Some("Lslash"),
        0xE9 => Some("Oslash"),
        0xEA => Some("OE"),
        0xEB => Some("ordmasculine"),
        0xF1 => Some("ae"),
        0xF5 => Some("dotlessi"),
        0xF8 => Some("lslash"),
        0xF9 => Some("oslash"),
        0xFA => Some("oe"),
        0xFB => Some("germandbls"),
        _ => None,
    }
}

pub fn standard_encoding_names() -> Vec<(u8, &'static str)> {
    (0..=255u8)
        .filter_map(|b| standard_encoding_name(b).map(|n| (b, n)))
        .collect()
}

pub fn win_ansi_name(code: u8) -> Option<&'static str> {
    if (0x20..=0x7E).contains(&code) && code != 0x27 && code != 0x60 {
        return standard_encoding_name(code);
    }
    match code {
        0x27 => Some("quotesingle"),
        0x60 => Some("grave"),
        0x80 => Some("Euro"),
        0x82 => Some("quotesinglbase"),
        0x83 => Some("florin"),
        0x84 => Some("quotedblbase"),
        0x85 => Some("ellipsis"),
        0x86 => Some("dagger"),
        0x87 => Some("daggerdbl"),
        0x88 => Some("circumflex"),
        0x89 => Some("perthousand"),
        0x8A => Some("Scaron"),
        0x8B => Some("guilsinglleft"),
        0x8C => Some("OE"),
        0x8E => Some("Zcaron"),
        0x91 => Some("quoteleft"),
        0x92 => Some("quoteright"),
        0x93 => Some("quotedblleft"),
        0x94 => Some("quotedblright"),
        0x95 => Some("bullet"),
        0x96 => Some("endash"),
        0x97 => Some("emdash"),
        0x98 => Some("tilde"),
        0x99 => Some("trademark"),
        0x9A => Some("scaron"),
        0x9B => Some("guilsinglright"),
        0x9C => Some("oe"),
        0x9E => Some("zcaron"),
        0x9F => Some("Ydieresis"),
        0xA0 => Some("space"),
        0xA1 => Some("exclamdown"),
        0xA2 => Some("cent"),
        0xA3 => Some("sterling"),
        0xA4 => Some("currency"),
        0xA5 => Some("yen"),
        0xA6 => Some("brokenbar"),
        0xA7 => Some("section"),
        0xA8 => Some("dieresis"),
        0xA9 => Some("copyright"),
        0xAA => Some("ordfeminine"),
        0xAB => Some("guillemotleft"),
        0xAC => Some("logicalnot"),
        0xAD => Some("hyphen"),
        0xAE => Some("registered"),
        0xAF => Some("macron"),
        0xB0 => Some("degree"),
        0xB1 => Some("plusminus"),
        0xB2 => Some("twosuperior"),
        0xB3 => Some("threesuperior"),
        0xB4 => Some("acute"),
        0xB5 => Some("mu"),
        0xB6 => Some("paragraph"),
        0xB7 => Some("periodcentered"),
        0xB8 => Some("cedilla"),
        0xB9 => Some("onesuperior"),
        0xBA => Some("ordmasculine"),
        0xBB => Some("guillemotright"),
        0xBC => Some("onequarter"),
        0xBD => Some("onehalf"),
        0xBE => Some("threequarters"),
        0xBF => Some("questiondown"),
        0xC0 => Some("Agrave"), 0xC1 => Some("Aacute"), 0xC2 => Some("Acircumflex"), 0xC3 => Some("Atilde"),
        0xC4 => Some("Adieresis"), 0xC5 => Some("Aring"), 0xC6 => Some("AE"), 0xC7 => Some("Ccedilla"),
        0xC8 => Some("Egrave"), 0xC9 => Some("Eacute"), 0xCA => Some("Ecircumflex"), 0xCB => Some("Edieresis"),
        0xCC => Some("Igrave"), 0xCD => Some("Iacute"), 0xCE => Some("Icircumflex"), 0xCF => Some("Idieresis"),
        0xD0 => Some("Eth"), 0xD1 => Some("Ntilde"), 0xD2 => Some("Ograve"), 0xD3 => Some("Oacute"),
        0xD4 => Some("Ocircumflex"), 0xD5 => Some("Otilde"), 0xD6 => Some("Odieresis"), 0xD7 => Some("multiply"),
        0xD8 => Some("Oslash"), 0xD9 => Some("Ugrave"), 0xDA => Some("Uacute"), 0xDB => Some("Ucircumflex"),
        0xDC => Some("Udieresis"), 0xDD => Some("Yacute"), 0xDE => Some("Thorn"), 0xDF => Some("germandbls"),
        0xE0 => Some("agrave"), 0xE1 => Some("aacute"), 0xE2 => Some("acircumflex"), 0xE3 => Some("atilde"),
        0xE4 => Some("adieresis"), 0xE5 => Some("aring"), 0xE6 => Some("ae"), 0xE7 => Some("ccedilla"),
        0xE8 => Some("egrave"), 0xE9 => Some("eacute"), 0xEA => Some("ecircumflex"), 0xEB => Some("edieresis"),
        0xEC => Some("igrave"), 0xED => Some("iacute"), 0xEE => Some("icircumflex"), 0xEF => Some("idieresis"),
        0xF0 => Some("eth"), 0xF1 => Some("ntilde"), 0xF2 => Some("ograve"), 0xF3 => Some("oacute"),
        0xF4 => Some("ocircumflex"), 0xF5 => Some("otilde"), 0xF6 => Some("odieresis"), 0xF7 => Some("divide"),
        0xF8 => Some("oslash"), 0xF9 => Some("ugrave"), 0xFA => Some("uacute"), 0xFB => Some("ucircumflex"),
        0xFC => Some("udieresis"), 0xFD => Some("yacute"), 0xFE => Some("thorn"), 0xFF => Some("ydieresis"),
        _ => None,
    }
}

pub fn zapf_dingbats_decode(b: u8) -> Option<char> {
    match b {
        0x20 => Some(' '),
        0x21 => Some('✁'), 0x22 => Some('✂'), 0x23 => Some('✃'), 0x24 => Some('✄'),
        0x25 => Some('☎'), 0x26 => Some('✆'), 0x27 => Some('✇'), 0x28 => Some('✈'),
        0x29 => Some('✉'), 0x2A => Some('☛'), 0x2B => Some('☞'), 0x2C => Some('✌'),
        0x2D => Some('✍'), 0x2E => Some('✎'), 0x2F => Some('✏'), 0x30 => Some('✐'),
        0x31 => Some('✑'), 0x32 => Some('✒'), 0x33 => Some('✓'), 0x34 => Some('✔'),
        0x35 => Some('✕'), 0x36 => Some('✖'), 0x37 => Some('✗'), 0x38 => Some('✘'),
        0x39 => Some('✙'), 0x3A => Some('✚'), 0x3B => Some('✛'), 0x3C => Some('✜'),
        0x3D => Some('✝'), 0x3E => Some('✞'), 0x3F => Some('✟'), 0x40 => Some('✠'),
        0x41 => Some('✡'), 0x42 => Some('✢'), 0x43 => Some('✣'), 0x44 => Some('✤'),
        0x45 => Some('✥'), 0x46 => Some('✦'), 0x47 => Some('✧'), 0x48 => Some('★'),
        0x49 => Some('✩'), 0x4A => Some('✪'), 0x4B => Some('✫'), 0x4C => Some('✬'),
        0x4D => Some('✭'), 0x4E => Some('✮'), 0x4F => Some('✯'), 0x50 => Some('✰'),
        0x51 => Some('✱'), 0x52 => Some('✲'), 0x53 => Some('✳'), 0x54 => Some('✴'),
        0x55 => Some('✵'), 0x56 => Some('✶'), 0x57 => Some('✷'), 0x58 => Some('✸'),
        0x59 => Some('✹'), 0x5A => Some('✺'), 0x5B => Some('✻'), 0x5C => Some('✼'),
        0x5D => Some('✽'), 0x5E => Some('✾'), 0x5F => Some('✿'), 0x60 => Some('❀'),
        0x61 => Some('❁'), 0x62 => Some('❂'), 0x63 => Some('❃'), 0x64 => Some('❄'),
        0x65 => Some('❅'), 0x66 => Some('❆'), 0x67 => Some('❇'), 0x68 => Some('❈'),
        0x69 => Some('❉'), 0x6A => Some('❊'), 0x6B => Some('❋'), 0x6C => Some('●'),
        0x6D => Some('❍'), 0x6E => Some('■'), 0x6F => Some('❏'), 0x70 => Some('❐'),
        0x71 => Some('❑'), 0x72 => Some('❒'), 0x73 => Some('▲'), 0x74 => Some('▼'),
        0x75 => Some('◆'), 0x76 => Some('❖'), 0x77 => Some('◗'), 0x78 => Some('❘'),
        0x79 => Some('❙'), 0x7A => Some('❚'), 0x7B => Some('❛'), 0x7C => Some('❜'),
        0x7D => Some('❝'), 0x7E => Some('❞'),
        _ => None,
    }
}

/// Convert common Adobe Glyph List names and `uniXXXX` / `uXXXX` names to Unicode `char`.
pub fn glyph_name_to_char(name: &str) -> Option<char> {
    if name.len() == 1 {
        return name.chars().next();
    }
    if let Some(hex) = name.strip_prefix("uni") {
        if let Some(prefix) = hex.get(..4) {
            if prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(cp) = u32::from_str_radix(prefix, 16) {
                    return char::from_u32(cp);
                }
            }
        }
    }
    if let Some(hex) = name.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                return char::from_u32(cp);
            }
        }
    }
    let ch = match name {
        "space" | "nbspace" => ' ',
        "exclam" => '!', "quotedbl" => '"', "numbersign" => '#', "dollar" => '$',
        "percent" => '%', "ampersand" => '&', "quotesingle" => '\'', "parenleft" => '(',
        "parenright" => ')', "asterisk" => '*', "plus" => '+', "comma" => ',',
        "hyphen" | "minus" => '-', "period" => '.', "slash" => '/',
        "zero" => '0', "one" => '1', "two" => '2', "three" => '3', "four" => '4',
        "five" => '5', "six" => '6', "seven" => '7', "eight" => '8', "nine" => '9',
        "colon" => ':', "semicolon" => ';', "less" => '<', "equal" => '=',
        "greater" => '>', "question" => '?', "at" => '@',
        "bracketleft" => '[', "backslash" => '\\', "bracketright" => ']',
        "asciicircum" => '^', "underscore" => '_', "quoteleft" => '\u{2018}',
        "quoteright" => '\u{2019}', "quotedblleft" => '\u{201C}', "quotedblright" => '\u{201D}',
        "braceleft" => '{', "bar" => '|', "braceright" => '}', "asciitilde" => '~',
        "exclamdown" => '¡', "cent" => '¢', "sterling" => '£', "currency" => '¤',
        "yen" => '¥', "brokenbar" => '¦', "section" => '§', "dieresis" => '¨',
        "copyright" => '©', "ordfeminine" => 'ª', "guillemotleft" => '«',
        "logicalnot" => '¬', "registered" => '®', "macron" => '¯', "degree" => '°',
        "plusminus" => '±', "twosuperior" => '²', "threesuperior" => '³',
        "acute" => '´', "mu" => 'µ', "paragraph" => '¶', "periodcentered" => '·',
        "cedilla" => '¸', "onesuperior" => '¹', "ordmasculine" => 'º',
        "guillemotright" => '»', "onequarter" => '¼', "onehalf" => '½',
        "threequarters" => '¾', "questiondown" => '¿', "multiply" => '×',
        "divide" => '÷', "Euro" => '€', "bullet" => '•', "ellipsis" => '…',
        "endash" => '–', "emdash" => '—', "dagger" => '†', "daggerdbl" => '‡',
        "perthousand" => '‰', "trademark" => '™', "florin" => 'ƒ',
        "quotesinglbase" => '‚', "quotedblbase" => '„',
        "guilsinglleft" => '‹', "guilsinglright" => '›',
        "fi" => 'ﬁ', "fl" => 'ﬂ', "ff" => 'ﬀ', "ffi" => 'ﬃ', "ffl" => 'ﬄ',
        "Agrave" => 'À', "Aacute" => 'Á', "Acircumflex" => 'Â', "Atilde" => 'Ã',
        "Adieresis" => 'Ä', "Aring" => 'Å', "AE" => 'Æ', "Ccedilla" => 'Ç',
        "Egrave" => 'È', "Eacute" => 'É', "Ecircumflex" => 'Ê', "Edieresis" => 'Ë',
        "Igrave" => 'Ì', "Iacute" => 'Í', "Icircumflex" => 'Î', "Idieresis" => 'Ï',
        "Eth" => 'Ð', "Ntilde" => 'Ñ', "Ograve" => 'Ò', "Oacute" => 'Ó',
        "Ocircumflex" => 'Ô', "Otilde" => 'Õ', "Odieresis" => 'Ö', "Oslash" => 'Ø',
        "Ugrave" => 'Ù', "Uacute" => 'Ú', "Ucircumflex" => 'Û', "Udieresis" => 'Ü',
        "Yacute" => 'Ý', "Thorn" => 'Þ', "germandbls" => 'ß',
        "agrave" => 'à', "aacute" => 'á', "acircumflex" => 'â', "atilde" => 'ã',
        "adieresis" => 'ä', "aring" => 'å', "ae" => 'æ', "ccedilla" => 'ç',
        "egrave" => 'è', "eacute" => 'é', "ecircumflex" => 'ê', "edieresis" => 'ë',
        "igrave" => 'ì', "iacute" => 'í', "icircumflex" => 'î', "idieresis" => 'ï',
        "eth" => 'ð', "ntilde" => 'ñ', "ograve" => 'ò', "oacute" => 'ó',
        "ocircumflex" => 'ô', "otilde" => 'õ', "odieresis" => 'ö', "oslash" => 'ø',
        "ugrave" => 'ù', "uacute" => 'ú', "ucircumflex" => 'û', "udieresis" => 'ü',
        "yacute" => 'ý', "thorn" => 'þ', "ydieresis" => 'ÿ',
        "OE" => 'Œ', "oe" => 'œ', "Scaron" => 'Š', "scaron" => 'š',
        "Zcaron" => 'Ž', "zcaron" => 'ž', "Ydieresis" => 'Ÿ', "Lslash" => 'Ł',
        "lslash" => 'ł', "dotlessi" => 'ı',
        "grave" => '`', "circumflex" => 'ˆ', "tilde" => '˜',
        "alpha" => 'α', "beta" => 'β', "gamma" => 'γ', "delta" => 'δ',
        "epsilon" => 'ε', "pi" => 'π', "sigma" => 'σ', "omega" => 'ω',
        "Alpha" => 'Α', "Beta" => 'Β', "Gamma" => 'Γ', "Delta" => 'Δ',
        "Sigma" => 'Σ', "Omega" => 'Ω', "infinity" => '∞', "lessequal" => '≤',
        "greaterequal" => '≥', "notequal" => '≠', "approxequal" => '≈',
        "summation" => '∑', "integral" => '∫', "product" => '∏', "radical" => '√',
        "partialdiff" => '∂', "arrowright" => '→', "arrowleft" => '←',
        "arrowup" => '↑', "arrowdown" => '↓',
        _ => return None,
    };
    Some(ch)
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
    static SYMBOL: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static DINGBAT: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();

    if lower_name.contains("zapfdingbat") || lower_name.contains("dingbat") {
        return DINGBAT
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/seguisym.ttf",
                    "C:/Windows/Fonts/wingding.ttf",
                    "/System/Library/Fonts/ZapfDingbats.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                ])
            })
            .clone();
    }
    if lower_name.contains("symbol") {
        return SYMBOL
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/symbol.ttf",
                    "C:/Windows/Fonts/seguisym.ttf",
                    "/System/Library/Fonts/Symbol.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                ])
            })
            .clone();
    }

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

fn lookup_cmap_subtable(
    face: &ttf_parser::Face<'_>,
    platform: ttf_parser::PlatformId,
    encoding: u16,
    code: u32,
) -> Option<ttf_parser::GlyphId> {
    let cmap = face.tables().cmap?;
    for subtable in cmap.subtables {
        if subtable.platform_id == platform && subtable.encoding_id == encoding {
            if let Some(gid) = subtable.glyph_index(code) {
                return Some(gid);
            }
        }
    }
    None
}

fn char_to_mac_roman(ch: char) -> Option<u8> {
    if (ch as u32) < 0x80 {
        return Some(ch as u8);
    }
    (0x80u8..=0xFF).find(|&b| mac_roman_decode(b) == ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_mac_roman_fmt6_ttf() -> Vec<u8> {
        // Minimal TTF with `cmap` (1,0) format 6 only, `head`, and `maxp`.
        let mut cmap = Vec::new();
        // cmap header: version=0, numTables=1
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        // EncodingRecord: platformID=1 (Mac), encodingID=0, offset=12
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        // Format 6 subtable covering codes 0..128
        let count: u16 = 128;
        let sub_len: u16 = 10 + count * 2;
        cmap.extend_from_slice(&6u16.to_be_bytes()); // format
        cmap.extend_from_slice(&sub_len.to_be_bytes()); // length
        cmap.extend_from_slice(&0u16.to_be_bytes()); // language
        cmap.extend_from_slice(&0u16.to_be_bytes()); // firstCode
        cmap.extend_from_slice(&count.to_be_bytes()); // entryCount
        for code in 0..count {
            let gid: u16 = match code {
                1 => 1,
                32 => 2,
                83 => 5,
                _ => 0,
            };
            cmap.extend_from_slice(&gid.to_be_bytes());
        }

        // `head` table (54 bytes)
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
        head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm

        // `hhea` table (36 bytes)
        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
        hhea[34..36].copy_from_slice(&10u16.to_be_bytes()); // numberOfHMetrics = 10

        // `hmtx` table (10 * 4 bytes)
        let hmtx = vec![0u8; 40];

        // `maxp` table (version 0.5, 6 bytes)
        let mut maxp = Vec::new();
        maxp.extend_from_slice(&0x0000_5000u32.to_be_bytes());
        maxp.extend_from_slice(&10u16.to_be_bytes()); // numGlyphs = 10

        let mut tables: Vec<(&[u8; 4], &[u8])> = vec![
            (b"cmap", &cmap),
            (b"head", &head),
            (b"hhea", &hhea),
            (b"hmtx", &hmtx),
            (b"maxp", &maxp),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let mut ttf = Vec::new();
        let num_tables = tables.len() as u16;
        ttf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // sfntVersion
        ttf.extend_from_slice(&num_tables.to_be_bytes());
        ttf.extend_from_slice(&32u16.to_be_bytes()); // searchRange
        ttf.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
        ttf.extend_from_slice(&16u16.to_be_bytes()); // rangeShift

        let header_end = 12 + tables.len() * 16;
        let mut offset = header_end;
        let mut offsets = Vec::new();
        for (tag, data) in &tables {
            ttf.extend_from_slice(*tag);
            ttf.extend_from_slice(&0u32.to_be_bytes()); // checksum
            ttf.extend_from_slice(&(offset as u32).to_be_bytes());
            ttf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offsets.push(offset);
            offset += (data.len() + 3) & !3;
        }
        for (_, data) in tables {
            ttf.extend_from_slice(data);
            while ttf.len() % 4 != 0 {
                ttf.push(0);
            }
        }
        ttf
    }

    #[test]
    fn resolves_mac_roman_format6_cmap_for_symbolic_embedded_ttf() {
        let ttf = build_minimal_mac_roman_fmt6_ttf();
        let mut font = LoadedFont::from_embedded(ttf.clone());
        font.is_symbolic = true;
        font.has_explicit_encoding = false;

        let face = ttf_parser::Face::parse(&ttf, 0).expect("minimal TTF should parse");
        assert_eq!(font.resolve_ttf_glyph_id(&face, 83, 'S'), Some(ttf_parser::GlyphId(5)));
        assert_eq!(font.resolve_ttf_glyph_id(&face, 1, 'ó'), Some(ttf_parser::GlyphId(1)));
        assert_eq!(font.resolve_ttf_glyph_id(&face, 32, ' '), Some(ttf_parser::GlyphId(2)));
    }
}
