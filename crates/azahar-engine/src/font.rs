use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static NEXT_FONT_ID: AtomicU64 = AtomicU64::new(1);

use crate::limits::Limits;
use crate::path::Path;
use crate::type1_cff::CffOrType1Font;

/// Parsed font wrapper supporting embedded TrueType/OpenType/CFF/Type1,
/// system font substitution for Standard-14 fonts, and a built-in fallback.
#[derive(Clone)]
pub struct LoadedFont {
    pub font_id: u64,
    pub font_data: Option<Arc<Vec<u8>>>,
    pub cff_or_t1: Option<Arc<CffOrType1Font>>,
    pub code_names: HashMap<u8, String>,
    pub face_index: u32,
    pub units_per_em: f64,
    pub widths: HashMap<u16, f64>, // in 1000-unit glyph space
    pub default_width: f64,
    pub is_cid: bool,
    pub is_vertical: bool,
    pub is_shift_jis: bool,
    pub is_euc_jp: bool,
    pub is_gbk_euc: bool,
    pub is_adobe_uni_cmap: bool,
    pub is_adobe_japan1_cid: bool,
    pub is_embedded: bool,
    pub is_symbolic: bool,
    pub has_explicit_encoding: bool,
    pub dw2: [f64; 2], // [vy, w1y] in 1000-unit space; ISO default [880, -1000]
    pub to_unicode: HashMap<u16, char>,
    pub cid_cmap: Vec<(usize, u16, u16, u16)>, // (byte_len, lo_code, hi_code, start_cid)
    pub cid_to_gid: Option<Vec<u16>>,
    pub code_byte_lens: Vec<(u32, u32, usize)>, // codespacerange (lo, hi, byte_len)
    pub code_to_char: [Option<char>; 256],
    tricky_hinter: Option<Arc<(skrifa::outline::HintingInstance, f64)>>,
    outline_cache: Arc<Mutex<HashMap<(u16, usize), Arc<Path>>>>,
}

impl Default for LoadedFont {
    fn default() -> Self {
        Self {
            font_id: NEXT_FONT_ID.fetch_add(1, Ordering::Relaxed),
            font_data: None,
            cff_or_t1: None,
            code_names: HashMap::new(),
            face_index: 0,
            units_per_em: 1000.0,
            widths: HashMap::new(),
            default_width: 550.0,
            is_cid: false,
            is_vertical: false,
            is_shift_jis: false,
            is_euc_jp: false,
            is_gbk_euc: false,
            is_adobe_uni_cmap: false,
            is_adobe_japan1_cid: false,
            is_embedded: false,
            is_symbolic: false,
            has_explicit_encoding: false,
            dw2: [880.0, -1000.0],
            to_unicode: HashMap::new(),
            cid_cmap: Vec::new(),
            cid_to_gid: None,
            code_byte_lens: Vec::new(),
            code_to_char: [None; 256],
            tricky_hinter: None,
            outline_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

/// Build a pure-Rust TrueType bytecode `HintingInstance` via `skrifa` for hint-reliant
/// ("tricky") TrueType fonts such as DynaFont `DFKaiShu` / `MingLiU` whose composite stroke
/// outlines require executing `fpgm`/`prep`/glyph instructions to position components properly.
fn build_tricky_hinter(
    data: &[u8],
    face_index: u32,
) -> Option<Arc<(skrifa::outline::HintingInstance, f64)>> {
    use skrifa::{
        instance::{LocationRef, Size},
        outline::{Engine, HintingInstance, HintingOptions, Target},
        FontRef, MetadataProvider,
    };
    let font = FontRef::from_index(data, face_index).ok()?;
    let outlines = font.outline_glyphs();
    if !outlines.require_interpreter() {
        return None;
    }
    // Use classic TrueType interpreter mode (`Target::Mono`) at high ppem so hint-reliant
    // pre-ClearType fonts (e.g. DynaFont `DFKaiShu`, `MingLiU`) execute all horizontal and
    // vertical stroke-positioning instructions without ClearType compatibility suppression
    // and with negligible grid-rounding quantization (1/256 em).
    let ppem = 256.0f32;
    let opts = HintingOptions {
        engine: Engine::Interpreter,
        target: Target::Mono,
    };
    let inst =
        HintingInstance::new(&outlines, Size::new(ppem), LocationRef::default(), opts).ok()?;
    Some(Arc::new((inst, 1.0 / ppem as f64)))
}

impl LoadedFont {
    pub fn from_embedded(data: Vec<u8>) -> Self {
        let arc = Arc::new(data);
        let upm = ttf_parser::Face::parse(&arc, 0)
            .map(|f| f.units_per_em() as f64)
            .unwrap_or(1000.0)
            .max(1.0);
        let tricky_hinter = build_tricky_hinter(&arc, 0);
        Self {
            font_data: Some(arc),
            face_index: 0,
            units_per_em: upm,
            is_embedded: true,
            tricky_hinter,
            ..Default::default()
        }
    }

    pub fn from_standard_name(base_font: &str) -> Self {
        let lower = base_font.to_ascii_lowercase();
        let std14 = match lower.as_str() {
            "helvetica" => Some((0usize, pdf_standard_fonts::StandardFont::Helvetica, 556.0)),
            "helvetica-bold" => Some((1, pdf_standard_fonts::StandardFont::HelveticaBold, 556.0)),
            "helvetica-oblique" | "helvetica-italic" => {
                Some((2, pdf_standard_fonts::StandardFont::HelveticaOblique, 556.0))
            }
            "helvetica-boldoblique" | "helvetica-bolditalic" => {
                Some((3, pdf_standard_fonts::StandardFont::HelveticaBoldOblique, 556.0))
            }
            "times-roman" | "times" => Some((4, pdf_standard_fonts::StandardFont::TimesRoman, 480.0)),
            "times-bold" => Some((5, pdf_standard_fonts::StandardFont::TimesBold, 480.0)),
            "times-italic" | "times-oblique" => {
                Some((6, pdf_standard_fonts::StandardFont::TimesItalic, 480.0))
            }
            "times-bolditalic" | "times-boldoblique" => {
                Some((7, pdf_standard_fonts::StandardFont::TimesBoldItalic, 480.0))
            }
            "courier" => Some((8, pdf_standard_fonts::StandardFont::Courier, 600.0)),
            "courier-bold" => Some((9, pdf_standard_fonts::StandardFont::CourierBold, 600.0)),
            "courier-oblique" | "courier-italic" => {
                Some((10, pdf_standard_fonts::StandardFont::CourierOblique, 600.0))
            }
            "courier-boldoblique" | "courier-bolditalic" => {
                Some((11, pdf_standard_fonts::StandardFont::CourierBoldOblique, 600.0))
            }
            "zapfdingbats" | "dingbats" => {
                Some((13, pdf_standard_fonts::StandardFont::ZapfDingbats, 790.0))
            }
            _ if lower.contains("zapfdingbat") || lower.contains("dingbat") => {
                Some((13, pdf_standard_fonts::StandardFont::ZapfDingbats, 790.0))
            }
            _ => None,
        };
        if let Some((slot, sf, def_w)) = std14 {
            static STD14_CACHE: [OnceLock<Option<Arc<CffOrType1Font>>>; 14] = [
                OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new(),
                OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new(),
                OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new(),
                OnceLock::new(), OnceLock::new(),
            ];
            if let Some(cff) = STD14_CACHE[slot]
                .get_or_init(|| {
                    crate::type1_cff::parse_cff(sf.data(), &Limits::default()).map(Arc::new)
                })
                .clone()
            {
                return Self {
                    cff_or_t1: Some(cff),
                    default_width: def_w,
                    ..Default::default()
                };
            }
        }
        let sys_data = load_system_font(&lower);
        let mut f = match sys_data {
            Some(arc) => {
                // `msgothic.ttc` packs MS Gothic (0), MS PGothic (1), MS UI Gothic (2).
                let face_index = if (lower.contains("pgothic") || lower.contains("p-gothic"))
                    && ttf_parser::Face::parse(&arc, 1).is_ok()
                {
                    1
                } else {
                    0
                };
                let upm = ttf_parser::Face::parse(&arc, face_index)
                    .map(|face| face.units_per_em() as f64)
                    .unwrap_or(1000.0);
                Self {
                    font_data: Some(arc),
                    face_index,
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

    /// Load a CJK system substitute font from CIDSystemInfo `/Ordering` (`GB1`, `CNS1`,
    /// `Japan1`, `Korea1`) for non-embedded Type 0 CIDFonts whose `/BaseFont` name may be
    /// legacy-encoded (e.g. raw GBK bytes for SimHei/SimSun) or unrecognized.
    pub fn from_cjk_ordering(ordering: &[u8], base_font: &str) -> Option<Self> {
        let lower = base_font.to_ascii_lowercase();
        let hint = match ordering {
            b"Japan1" => {
                if lower.contains("mincho") || lower.contains("ryumin") || lower.contains("kozmin")
                {
                    "msmincho"
                } else if lower.contains("pgothic") || lower.contains("p-gothic") {
                    "mspgothic"
                } else {
                    "msgothic"
                }
            }
            b"Korea1" => "malgun",
            b"GB1" | b"CNS1" => {
                if lower.contains("bold") {
                    "simhei-bold"
                } else if lower.contains("song") || lower.contains("sung") || lower.contains("ming")
                {
                    "simsun"
                } else {
                    "simhei"
                }
            }
            _ => return None,
        };
        let arc = load_system_font(hint)?;
        let face_index = if hint == "mspgothic" && ttf_parser::Face::parse(&arc, 1).is_ok() {
            1
        } else {
            0
        };
        let upm = ttf_parser::Face::parse(&arc, face_index)
            .map(|face| face.units_per_em() as f64)
            .unwrap_or(1000.0);
        Some(Self {
            font_data: Some(arc),
            face_index,
            units_per_em: upm.max(1.0),
            default_width: 1000.0,
            is_cid: true,
            ..Default::default()
        })
    }

    /// Resolve a TrueType glyph ID following ISO 32000-1 §9.6.6.4.
    fn resolve_ttf_glyph_id(
        &self,
        face: &ttf_parser::Face<'_>,
        code: u16,
        blen: usize,
        ch: char,
    ) -> Option<ttf_parser::GlyphId> {
        let num_glyphs = face.number_of_glyphs();
        let valid_nonzero =
            |g: Option<ttf_parser::GlyphId>| g.filter(|gid| gid.0 != 0 && gid.0 < num_glyphs);

        if self.is_cid {
            let cid = self.map_cid_with_len(code, blen);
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
                // 0. Explicit GID glyph names in /Differences (e.g. `/g5167`, `/gid123`).
                if code < 256 {
                    if let Some(name) = self.code_names.get(&(code as u8)) {
                        if let Some(gid) = parse_gid_glyph_name(name, num_glyphs) {
                            return Some(ttf_parser::GlyphId(gid));
                        }
                    }
                }
                // 1. Unicode cmaps: Windows (3,1) and Unicode (0,*) BEFORE Mac Roman (1,0).
                if let Some(g) = valid_nonzero(lookup_cmap_subtable(
                    face,
                    ttf_parser::PlatformId::Windows,
                    1,
                    ch as u32,
                )) {
                    return Some(g);
                }
                if let Some(g) = valid_nonzero(face.glyph_index(ch)) {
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
    pub fn advance_width_with_len(&self, code: u16, blen: usize, ch: char) -> f64 {
        let width_key = if self.is_cid {
            let mapped = self.map_cid_with_len(code, blen);
            if self.is_adobe_uni_cmap && mapped == code && (0x0020..=0x007E).contains(&code) {
                // Standard Adobe Unicode CMaps (UniJIS/UniKS/UniGB/UniCNS) map ASCII
                // U+0020..U+007E to CID 1..95 in Adobe-Japan1/Korea1/GB1/CNS1.
                let ascii_cid = code - 0x0020 + 1;
                if self.widths.contains_key(&ascii_cid) {
                    ascii_cid
                } else {
                    mapped
                }
            } else {
                mapped
            }
        } else {
            code
        };
        if let Some(&w) = self.widths.get(&width_key) {
            return w;
        }
        // ISO 32000 §9.7.4.3: CIDFonts always use /DW (default_width) for CIDs not in /W.
        if self.is_cid {
            return self.default_width;
        }
        // ISO 32000 Table 122: simple fonts with an explicit /Widths array use
        // /MissingWidth (stored in default_width, default 0) for out-of-range codes.
        if !self.widths.is_empty() {
            return self.default_width;
        }
        if let Some(ref cff) = self.cff_or_t1 {
            let name = (code < 256)
                .then(|| {
                    self.code_names
                        .get(&(code as u8))
                        .or_else(|| cff.builtin_encoding.get(&(code as u8)))
                        .map(String::as_str)
                })
                .flatten();
            if let Some(w) = cff.width(name, code) {
                return w;
            }
        }
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                if let Some(gid) = self.resolve_ttf_glyph_id(&face, code, blen, ch) {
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

    /// Extract glyph outline in normalized 1-em coordinates (baseline at y=0, cap-height ~0.72),
    /// memoized per `(code, blen)` so repeated characters skip `Face::parse` and Bézier flattening.
    pub fn glyph_outline_with_len(
        &self,
        code: u16,
        blen: usize,
        ch: char,
        limits: &Limits,
    ) -> Arc<Path> {
        if let Ok(cache) = self.outline_cache.lock() {
            if let Some(cached) = cache.get(&(code, blen)) {
                return Arc::clone(cached);
            }
        }
        let path = self.build_glyph_outline_with_len(code, blen, ch, limits);
        let arc = Arc::new(path);
        if let Ok(mut cache) = self.outline_cache.lock() {
            if cache.len() < 4096 {
                cache.insert((code, blen), Arc::clone(&arc));
            }
        }
        arc
    }

    fn build_glyph_outline_with_len(
        &self,
        code: u16,
        blen: usize,
        ch: char,
        limits: &Limits,
    ) -> Path {
        let cid = self.map_cid_with_len(code, blen);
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
                return p;
            }
            if let Some(p) = cff.outline(None, code, limits) {
                return p;
            }
            return Path::new();
        }
        if let Some(ref data) = self.font_data {
            if let Ok(face) = ttf_parser::Face::parse(data, self.face_index) {
                if let Some(gid) = self.resolve_ttf_glyph_id(&face, code, blen, ch) {
                    if let Some(ref hinter) = self.tricky_hinter {
                        use skrifa::{outline::DrawSettings, FontRef, GlyphId, MetadataProvider};
                        if let Ok(sfont) = FontRef::from_index(data, self.face_index) {
                            let outlines = sfont.outline_glyphs();
                            if let Some(glyph) = outlines.get(GlyphId::from(gid.0)) {
                                let mut builder = TtfPathBuilder {
                                    path: Path::new(),
                                    scale: hinter.1,
                                    limits,
                                    ops: 0,
                                    aborted: false,
                                };
                                let settings = DrawSettings::hinted(&hinter.0, false);
                                if glyph.draw(settings, &mut builder).is_ok() && !builder.aborted {
                                    return builder.path;
                                }
                            }
                        }
                    }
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

    /// Map a raw character code through an embedded CMap's cidrange table if present,
    /// matching the consumed byte length first (for mixed 1-byte/2-byte CMaps).
    pub fn map_cid_with_len(&self, code: u16, blen: usize) -> u16 {
        for &(r_blen, lo, hi, start_cid) in &self.cid_cmap {
            if r_blen == blen && code >= lo && code <= hi {
                return start_cid.saturating_add(code - lo);
            }
        }
        for &(_, lo, hi, start_cid) in &self.cid_cmap {
            if code >= lo && code <= hi {
                return start_cid.saturating_add(code - lo);
            }
        }
        code
    }

    pub fn decode_code_with_len(&self, code: u16, blen: usize) -> char {
        // ISO 32000 §9.10.2: /ToUnicode is for text extraction, not glyph selection in
        // simple fonts (both embedded and non-embedded). Use /Encoding mapping first.
        if !self.is_cid && code < 256 {
            if let Some(ch) = self.code_to_char[code as usize] {
                return ch;
            }
            if !self.is_embedded {
                return win_ansi_decode(code as u8);
            }
            if let Some(&ch) = self.to_unicode.get(&code) {
                return ch;
            }
            return win_ansi_decode(code as u8);
        }
        if let Some(&ch) = self.to_unicode.get(&code) {
            return ch;
        }
        if self.is_gbk_euc {
            if let Some(ch) = gbk_to_char(code) {
                return ch;
            }
        }
        if self.is_euc_jp {
            if let Some(sjis) = euc_jp_to_sjis(code) {
                if let Some(cid) = sjis_to_japan1_cid(sjis) {
                    if let Some(ch) = adobe_japan1_cid_to_char(cid) {
                        return ch;
                    }
                }
                if let Some(ch) = shift_jis_to_char(sjis) {
                    return ch;
                }
            }
        }
        if self.is_shift_jis {
            if let Some(ch) = shift_jis_to_char(code) {
                return ch;
            }
        }
        let mapped = self.map_cid_with_len(code, blen);
        if self.is_adobe_japan1_cid {
            if let Some(ch) = adobe_japan1_cid_to_char(mapped) {
                return ch;
            }
        }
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

impl skrifa::outline::OutlinePen for TtfPathBuilder<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        ttf_parser::OutlineBuilder::move_to(self, x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        ttf_parser::OutlineBuilder::line_to(self, x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        ttf_parser::OutlineBuilder::quad_to(self, cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        ttf_parser::OutlineBuilder::curve_to(self, cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        ttf_parser::OutlineBuilder::close(self);
    }
}

/// Map an Adobe-Japan1 CID (0..=23059) to its canonical Unicode scalar value using a
/// delta-encoded zlib-compressed table derived from Adobe `cmap-resources` (BSD-3-Clause).
pub fn adobe_japan1_cid_to_char(cid: u16) -> Option<char> {
    static TABLE: OnceLock<Vec<u16>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        use std::io::Read;
        const COMPRESSED: &[u8] = include_bytes!("data/adobe_japan1_ucs2.zlib");
        let mut dec = flate2::read::ZlibDecoder::new(COMPRESSED);
        let mut raw = Vec::with_capacity(46_200);
        if dec.read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(raw.len() / 2);
        let mut acc: u16 = 0;
        for chunk in raw.chunks_exact(2) {
            let delta = u16::from_le_bytes([chunk[0], chunk[1]]);
            acc = acc.wrapping_add(delta);
            out.push(acc);
        }
        out
    });
    table
        .get(cid as usize)
        .copied()
        .filter(|&u| u != 0)
        .and_then(|u| char::from_u32(u as u32))
}

/// Map a 1- or 2-byte GBK character code (`GBK-EUC-H/V`, `GBKp-EUC-H/V`, `GB-EUC-H/V`)
/// to its Unicode scalar value using a delta-encoded zlib-compressed UCS-2 table.
pub fn gbk_to_char(code: u16) -> Option<char> {
    if code < 0x80 {
        return Some(code as u8 as char);
    }
    let lead = (code >> 8) as usize;
    let trail = (code & 0xFF) as usize;
    if !(0x81..=0xFE).contains(&lead) || !(0x40..=0xFE).contains(&trail) {
        return None;
    }
    static TABLE: OnceLock<Vec<u16>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        use std::io::Read;
        const COMPRESSED: &[u8] = include_bytes!("data/gbk_to_ucs2.zlib");
        let mut dec = flate2::read::ZlibDecoder::new(COMPRESSED);
        let mut raw = Vec::with_capacity(48_132);
        if dec.read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(raw.len() / 2);
        let mut acc: u16 = 0;
        for chunk in raw.chunks_exact(2) {
            let delta = u16::from_le_bytes([chunk[0], chunk[1]]);
            acc = acc.wrapping_add(delta);
            out.push(acc);
        }
        out
    });
    let idx = (lead - 0x81) * 191 + (trail - 0x40);
    table
        .get(idx)
        .copied()
        .filter(|&u| u != 0)
        .and_then(|u| char::from_u32(u as u32))
}

/// Convert an EUC-JP (`EUC-H` / `EUC-V`) code to Shift-JIS so it can be decoded via
/// the bundled `90ms-RKSJ-H` -> Adobe-Japan1 -> Unicode tables.
fn euc_jp_to_sjis(code: u16) -> Option<u16> {
    if code < 0x80 {
        return Some(code);
    }
    let b1 = (code >> 8) as u8;
    let b2 = (code & 0xFF) as u8;
    if b1 == 0x8E && (0xA1..=0xDF).contains(&b2) {
        return Some(b2 as u16);
    }
    if (0xA1..=0xFE).contains(&b1) && (0xA1..=0xFE).contains(&b2) {
        let j1 = (b1 - 0x80) as u16;
        let j2 = (b2 - 0x80) as u16;
        let s1 = ((j1 + 1) >> 1) + if j1 < 0x5F { 0x70 } else { 0xB0 };
        let s2 = j2
            + if (j1 & 1) != 0 {
                if j2 < 0x60 {
                    0x1F
                } else {
                    0x20
                }
            } else {
                0x7E
            };
        return Some((s1 << 8) | s2);
    }
    None
}

fn sjis_to_japan1_cid(sjis: u16) -> Option<u16> {
    static RKSJ: OnceLock<Option<EmbeddedCMap>> = OnceLock::new();
    let cm = RKSJ.get_or_init(|| predefined_cjk_cmap("90ms-RKSJ-H")).as_ref()?;
    let blen = if sjis > 0xFF { 2 } else { 1 };
    for &(r_blen, lo, hi, start_cid) in &cm.cid_ranges {
        if r_blen == blen && sjis >= lo && sjis <= hi {
            return Some(start_cid.saturating_add(sjis - lo));
        }
    }
    None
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
        // ISO 32000-1 Annex D.6 ZapfDingbats encoding (0x80..=0xFE)
        0x80 => Some('❨'), 0x81 => Some('❩'), 0x82 => Some('❪'), 0x83 => Some('❫'),
        0x84 => Some('❬'), 0x85 => Some('❭'), 0x86 => Some('❮'), 0x87 => Some('❯'),
        0x88 => Some('❰'), 0x89 => Some('❱'), 0x8A => Some('❲'), 0x8B => Some('❳'),
        0x8C => Some('❴'), 0x8D => Some('❵'),
        0xA1 => Some('❡'), 0xA2 => Some('❢'), 0xA3 => Some('❣'), 0xA4 => Some('❤'),
        0xA5 => Some('❥'), 0xA6 => Some('❦'), 0xA7 => Some('❧'),
        0xA8 => Some('♣'), 0xA9 => Some('♦'), 0xAA => Some('♥'), 0xAB => Some('♠'),
        0xAC => Some('①'), 0xAD => Some('②'), 0xAE => Some('③'), 0xAF => Some('④'),
        0xB0 => Some('⑤'), 0xB1 => Some('⑥'), 0xB2 => Some('⑦'), 0xB3 => Some('⑧'),
        0xB4 => Some('⑨'), 0xB5 => Some('⑩'),
        0xB6 => Some('❶'), 0xB7 => Some('❷'), 0xB8 => Some('❸'), 0xB9 => Some('❹'),
        0xBA => Some('❺'), 0xBB => Some('❻'), 0xBC => Some('❼'), 0xBD => Some('❽'),
        0xBE => Some('❾'), 0xBF => Some('❿'),
        0xC0 => Some('➀'), 0xC1 => Some('➁'), 0xC2 => Some('➂'), 0xC3 => Some('➃'),
        0xC4 => Some('➄'), 0xC5 => Some('➅'), 0xC6 => Some('➆'), 0xC7 => Some('➇'),
        0xC8 => Some('➈'), 0xC9 => Some('➉'),
        0xCA => Some('➊'), 0xCB => Some('➋'), 0xCC => Some('➌'), 0xCD => Some('➍'),
        0xCE => Some('➎'), 0xCF => Some('➏'), 0xD0 => Some('➐'), 0xD1 => Some('➑'),
        0xD2 => Some('➒'), 0xD3 => Some('➓'),
        0xD4 => Some('➔'), 0xD5 => Some('→'), 0xD6 => Some('↔'), 0xD7 => Some('↕'),
        0xD8 => Some('➘'), 0xD9 => Some('➙'), 0xDA => Some('➚'), 0xDB => Some('➛'),
        0xDC => Some('➜'), 0xDD => Some('➝'), 0xDE => Some('➞'), 0xDF => Some('➟'),
        0xE0 => Some('➠'), 0xE1 => Some('➡'), 0xE2 => Some('➢'), 0xE3 => Some('➣'),
        0xE4 => Some('➤'), 0xE5 => Some('➥'), 0xE6 => Some('➦'), 0xE7 => Some('➧'),
        0xE8 => Some('➨'), 0xE9 => Some('➩'), 0xEA => Some('➪'), 0xEB => Some('➫'),
        0xEC => Some('➬'), 0xED => Some('➭'), 0xEE => Some('➮'), 0xEF => Some('➯'),
        0xF1 => Some('➱'), 0xF2 => Some('➲'), 0xF3 => Some('➳'), 0xF4 => Some('➴'),
        0xF5 => Some('➵'), 0xF6 => Some('➶'), 0xF7 => Some('➷'), 0xF8 => Some('➸'),
        0xF9 => Some('➹'), 0xFA => Some('➺'), 0xFB => Some('➻'), 0xFC => Some('➼'),
        0xFD => Some('➽'), 0xFE => Some('➾'),
        _ => None,
    }
}

/// ISO 32000-1 Annex D.6 ZapfDingbats encoding (byte code -> Adobe glyph name).
pub fn zapf_dingbats_name(b: u8) -> Option<&'static str> {
    match b {
        0x20 => Some("space"),
        0x21 => Some("a1"), 0x22 => Some("a2"), 0x23 => Some("a202"), 0x24 => Some("a3"),
        0x25 => Some("a4"), 0x26 => Some("a5"), 0x27 => Some("a119"), 0x28 => Some("a118"),
        0x29 => Some("a117"), 0x2A => Some("a11"), 0x2B => Some("a12"), 0x2C => Some("a13"),
        0x2D => Some("a14"), 0x2E => Some("a15"), 0x2F => Some("a16"), 0x30 => Some("a105"),
        0x31 => Some("a17"), 0x32 => Some("a18"), 0x33 => Some("a19"), 0x34 => Some("a20"),
        0x35 => Some("a21"), 0x36 => Some("a22"), 0x37 => Some("a23"), 0x38 => Some("a24"),
        0x39 => Some("a25"), 0x3A => Some("a26"), 0x3B => Some("a27"), 0x3C => Some("a28"),
        0x3D => Some("a6"), 0x3E => Some("a7"), 0x3F => Some("a8"),
        0x40 => Some("a9"), 0x41 => Some("a10"), 0x42 => Some("a29"), 0x43 => Some("a30"),
        0x44 => Some("a31"), 0x45 => Some("a32"), 0x46 => Some("a33"), 0x47 => Some("a34"),
        0x48 => Some("a35"), 0x49 => Some("a36"), 0x4A => Some("a37"), 0x4B => Some("a38"),
        0x4C => Some("a39"), 0x4D => Some("a40"), 0x4E => Some("a41"), 0x4F => Some("a42"),
        0x50 => Some("a43"), 0x51 => Some("a44"), 0x52 => Some("a45"), 0x53 => Some("a46"),
        0x54 => Some("a47"), 0x55 => Some("a48"), 0x56 => Some("a49"), 0x57 => Some("a50"),
        0x58 => Some("a51"), 0x59 => Some("a52"), 0x5A => Some("a53"), 0x5B => Some("a54"),
        0x5C => Some("a55"), 0x5D => Some("a56"), 0x5E => Some("a57"), 0x5F => Some("a58"),
        0x60 => Some("a59"), 0x61 => Some("a60"), 0x62 => Some("a61"), 0x63 => Some("a62"),
        0x64 => Some("a63"), 0x65 => Some("a64"), 0x66 => Some("a65"), 0x67 => Some("a66"),
        0x68 => Some("a67"), 0x69 => Some("a68"), 0x6A => Some("a69"), 0x6B => Some("a70"),
        0x6C => Some("a71"), 0x6D => Some("a72"), 0x6E => Some("a73"), 0x6F => Some("a74"),
        0x70 => Some("a203"), 0x71 => Some("a75"), 0x72 => Some("a204"), 0x73 => Some("a76"),
        0x74 => Some("a77"), 0x75 => Some("a78"), 0x76 => Some("a79"), 0x77 => Some("a81"),
        0x78 => Some("a82"), 0x79 => Some("a83"), 0x7A => Some("a84"), 0x7B => Some("a97"),
        0x7C => Some("a98"), 0x7D => Some("a99"), 0x7E => Some("a100"),
        0x80 => Some("a89"), 0x81 => Some("a90"), 0x82 => Some("a93"), 0x83 => Some("a94"),
        0x84 => Some("a91"), 0x85 => Some("a92"), 0x86 => Some("a205"), 0x87 => Some("a85"),
        0x88 => Some("a206"), 0x89 => Some("a86"), 0x8A => Some("a87"), 0x8B => Some("a88"),
        0x8C => Some("a95"), 0x8D => Some("a96"),
        0xA1 => Some("a101"), 0xA2 => Some("a102"), 0xA3 => Some("a103"), 0xA4 => Some("a104"),
        0xA5 => Some("a106"), 0xA6 => Some("a107"), 0xA7 => Some("a108"), 0xA8 => Some("a112"),
        0xA9 => Some("a111"), 0xAA => Some("a110"), 0xAB => Some("a109"), 0xAC => Some("a120"),
        0xAD => Some("a121"), 0xAE => Some("a122"), 0xAF => Some("a123"), 0xB0 => Some("a124"),
        0xB1 => Some("a125"), 0xB2 => Some("a126"), 0xB3 => Some("a127"), 0xB4 => Some("a128"),
        0xB5 => Some("a129"), 0xB6 => Some("a130"), 0xB7 => Some("a131"), 0xB8 => Some("a132"),
        0xB9 => Some("a133"), 0xBA => Some("a134"), 0xBB => Some("a135"), 0xBC => Some("a136"),
        0xBD => Some("a137"), 0xBE => Some("a138"), 0xBF => Some("a139"),
        0xC0 => Some("a140"), 0xC1 => Some("a141"), 0xC2 => Some("a142"), 0xC3 => Some("a143"),
        0xC4 => Some("a144"), 0xC5 => Some("a145"), 0xC6 => Some("a146"), 0xC7 => Some("a147"),
        0xC8 => Some("a148"), 0xC9 => Some("a149"), 0xCA => Some("a150"), 0xCB => Some("a151"),
        0xCC => Some("a152"), 0xCD => Some("a153"), 0xCE => Some("a154"), 0xCF => Some("a155"),
        0xD0 => Some("a156"), 0xD1 => Some("a157"), 0xD2 => Some("a158"), 0xD3 => Some("a159"),
        0xD4 => Some("a160"), 0xD5 => Some("a161"), 0xD6 => Some("a163"), 0xD7 => Some("a164"),
        0xD8 => Some("a196"), 0xD9 => Some("a165"), 0xDA => Some("a192"), 0xDB => Some("a166"),
        0xDC => Some("a167"), 0xDD => Some("a168"), 0xDE => Some("a169"), 0xDF => Some("a170"),
        0xE0 => Some("a171"), 0xE1 => Some("a172"), 0xE2 => Some("a173"), 0xE3 => Some("a162"),
        0xE4 => Some("a174"), 0xE5 => Some("a175"), 0xE6 => Some("a176"), 0xE7 => Some("a177"),
        0xE8 => Some("a178"), 0xE9 => Some("a179"), 0xEA => Some("a193"), 0xEB => Some("a180"),
        0xEC => Some("a199"), 0xED => Some("a181"), 0xEE => Some("a200"), 0xEF => Some("a182"),
        0xF1 => Some("a201"), 0xF2 => Some("a183"), 0xF3 => Some("a184"), 0xF4 => Some("a197"),
        0xF5 => Some("a185"), 0xF6 => Some("a194"), 0xF7 => Some("a198"), 0xF8 => Some("a186"),
        0xF9 => Some("a195"), 0xFA => Some("a187"), 0xFB => Some("a188"), 0xFC => Some("a189"),
        0xFD => Some("a190"), 0xFE => Some("a191"),
        _ => None,
    }
}

fn shift_jis_to_char(code: u16) -> Option<char> {
    if code < 0x80 {
        return Some(code as u8 as char);
    }
    if (0xA1..=0xDF).contains(&code) {
        return char::from_u32(0xFF61 + (code as u32 - 0xA1));
    }
    match code {
        0x8140 => Some('\u{3000}'),
        0x8141 => Some('、'),
        0x8142 => Some('。'),
        0x829F..=0x82F1 => char::from_u32(0x3041 + (code as u32 - 0x829F)), // Hiragana
        0x8340..=0x837E => char::from_u32(0x30A1 + (code as u32 - 0x8340)), // Katakana
        0x8380..=0x8396 => char::from_u32(0x30E0 + (code as u32 - 0x8380)),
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
#[derive(Default, Clone)]
pub struct EmbeddedCMap {
    pub code_byte_lens: Vec<(u32, u32, usize)>,
    pub cid_ranges: Vec<(usize, u16, u16, u16)>,
}

/// Look up a predefined CJK CMap (`GBK-EUC-H/V`, `ETen-B5-H/V`, `KSC-EUC-H/V`, `90ms-RKSJ-H/V`)
/// packed from Adobe `cmap-resources` (BSD-3-Clause).
pub fn predefined_cjk_cmap(name: &str) -> Option<EmbeddedCMap> {
    static TABLE: OnceLock<HashMap<String, EmbeddedCMap>> = OnceLock::new();
    let map = TABLE.get_or_init(|| {
        use std::io::Read;
        const COMPRESSED: &[u8] = include_bytes!("data/predefined_cjk_cmaps.zlib");
        let mut dec = flate2::read::ZlibDecoder::new(COMPRESSED);
        let mut raw = Vec::with_capacity(36_000);
        if dec.read_to_end(&mut raw).is_err() || raw.is_empty() {
            return HashMap::new();
        }
        let num_cmaps = raw[0] as usize;
        let mut pos = 1usize;
        let mut entries: Vec<(String, u8, EmbeddedCMap)> = Vec::with_capacity(num_cmaps);
        for _ in 0..num_cmaps {
            if pos + 2 > raw.len() {
                break;
            }
            let nlen = raw[pos] as usize;
            pos += 1;
            if pos + nlen + 3 > raw.len() {
                break;
            }
            let cname = String::from_utf8_lossy(&raw[pos..pos + nlen]).into_owned();
            pos += nlen;
            let base_idx = raw[pos];
            pos += 1;
            let num_cs = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            let mut cs = Vec::with_capacity(num_cs);
            for _ in 0..num_cs {
                if pos + 9 > raw.len() {
                    break;
                }
                let lo = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]);
                let hi = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]);
                let blen = raw[pos + 8] as usize;
                pos += 9;
                cs.push((lo, hi, blen));
            }
            if pos + 2 > raw.len() {
                break;
            }
            let num_r = u16::from_le_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            let mut ranges = Vec::with_capacity(num_r);
            for _ in 0..num_r {
                if pos + 7 > raw.len() {
                    break;
                }
                let blen = raw[pos] as usize;
                let lo = u16::from_le_bytes([raw[pos + 1], raw[pos + 2]]);
                let hi = u16::from_le_bytes([raw[pos + 3], raw[pos + 4]]);
                let cid0 = u16::from_le_bytes([raw[pos + 5], raw[pos + 6]]);
                pos += 7;
                ranges.push((blen, lo, hi, cid0));
            }
            entries.push((
                cname,
                base_idx,
                EmbeddedCMap {
                    code_byte_lens: cs,
                    cid_ranges: ranges,
                },
            ));
        }
        let mut out = HashMap::with_capacity(entries.len());
        for (idx, (cname, base_idx, cm)) in entries.iter().enumerate() {
            let mut resolved = cm.clone();
            if let Some(base) = entries.get(*base_idx as usize).filter(|_| (*base_idx as usize) < idx) {
                if resolved.code_byte_lens.is_empty() {
                    resolved.code_byte_lens = base.2.code_byte_lens.clone();
                }
                // Vertical overrides must precede base horizontal ranges because
                // `map_cid_with_len` returns the first match.
                resolved.cid_ranges.extend_from_slice(&base.2.cid_ranges);
            }
            out.insert(cname.clone(), resolved);
        }
        out
    });
    let canonical = match name {
        "GBKp-EUC-H" | "GB-EUC-H" | "GBpc-EUC-H" => "GBK-EUC-H",
        "GBKp-EUC-V" | "GB-EUC-V" | "GBpc-EUC-V" => "GBK-EUC-V",
        "90msp-RKSJ-H" | "83pv-RKSJ-H" | "Add-RKSJ-H" | "Ext-RKSJ-H" | "RKSJ-H" => "90ms-RKSJ-H",
        "90msp-RKSJ-V" | "Add-RKSJ-V" | "Ext-RKSJ-V" | "RKSJ-V" => "90ms-RKSJ-V",
        "EUC-H" | "EUC-V" => {
            return Some(EmbeddedCMap {
                code_byte_lens: vec![
                    (0x00, 0x7F, 1),
                    (0x8E00, 0x8EFF, 2),
                    (0xA1A1, 0xFEFE, 2),
                ],
                cid_ranges: Vec::new(),
            });
        }
        other => other,
    };
    map.get(canonical).cloned()
}

pub fn parse_cid_cmap(data: &[u8]) -> EmbeddedCMap {
    let mut out = EmbeddedCMap::default();
    let text = String::from_utf8_lossy(data);
    let tokens = tokenize_cmap(&text);
    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "begincodespacerange" => {
                i += 1;
                while i < tokens.len() && tokens[i] != "endcodespacerange" {
                    if i + 1 < tokens.len()
                        && tokens[i].starts_with('<')
                        && tokens[i + 1].starts_with('<')
                    {
                        let lo_s = tokens[i].trim_matches(|c| c == '<' || c == '>').trim();
                        let hi_s = tokens[i + 1].trim_matches(|c| c == '<' || c == '>').trim();
                        if out.code_byte_lens.len() < 1024 {
                            let blen = (lo_s.len() / 2).max(1);
                            if let (Ok(lo), Ok(hi)) = (
                                u32::from_str_radix(lo_s, 16),
                                u32::from_str_radix(hi_s, 16),
                            ) {
                                out.code_byte_lens.push((lo, hi, blen));
                            }
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < tokens.len() {
                    i += 1;
                }
            }
            "begincidrange" => {
                i += 1;
                while i < tokens.len() && tokens[i] != "endcidrange" {
                    if i + 2 < tokens.len()
                        && tokens[i].starts_with('<')
                        && tokens[i + 1].starts_with('<')
                    {
                        let lo_s = tokens[i].trim_matches(|c| c == '<' || c == '>').trim();
                        let hi_s = tokens[i + 1].trim_matches(|c| c == '<' || c == '>').trim();
                        if out.cid_ranges.len() < 65_536 {
                            let blen = (lo_s.len() / 2).max(1);
                            if let (Some(lo), Some(hi), Ok(cid0)) = (
                                parse_u16_hex(lo_s),
                                parse_u16_hex(hi_s),
                                tokens[i + 2].parse::<u16>(),
                            ) {
                                out.cid_ranges.push((blen, lo, hi, cid0));
                            }
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                if i < tokens.len() {
                    i += 1;
                }
            }
            "begincidchar" => {
                i += 1;
                while i < tokens.len() && tokens[i] != "endcidchar" {
                    if i + 1 < tokens.len() && tokens[i].starts_with('<') {
                        let code_s = tokens[i].trim_matches(|c| c == '<' || c == '>').trim();
                        if out.cid_ranges.len() < 65_536 {
                            let blen = (code_s.len() / 2).max(1);
                            if let (Some(code), Ok(cid)) =
                                (parse_u16_hex(code_s), tokens[i + 1].parse::<u16>())
                            {
                                out.cid_ranges.push((blen, code, code, cid));
                            }
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < tokens.len() {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    out
}

fn tokenize_cmap(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'<' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            out.push(text[start..i].to_string());
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'<' && bytes[i] != b'%' {
                i += 1;
            }
            out.push(text[start..i].to_string());
        }
    }
    out
}

fn parse_gid_glyph_name(name: &str, num_glyphs: u16) -> Option<u16> {
    let rest = name
        .strip_prefix("gid")
        .or_else(|| name.strip_prefix('g'))
        .or_else(|| name.strip_prefix('G'))?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        let gid = rest.parse::<u16>().ok()?;
        (gid > 0 && gid < num_glyphs).then_some(gid)
    } else {
        None
    }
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
    static SANS_ITALIC: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SANS_NARROW: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SERIF: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SERIF_BOLD: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SERIF_ITALIC: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static MONO: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static MONO_BOLD: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static MONO_ITALIC: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static SYMBOL: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static DINGBAT: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static IMPACT: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static CJK_JP_MINCHO: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static CJK_JP_GOTHIC: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static CJK_KR: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    static CJK_CN: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();

    if lower_name.contains("myeongjo")
        || lower_name.contains("batang")
        || lower_name.contains("gulim")
        || lower_name.contains("dotum")
        || lower_name.contains("malgun")
        || lower_name.contains("hygothic")
        || lower_name.contains("smgothic")
    {
        if let Some(f) = CJK_KR
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/batang.ttc",
                    "C:/Windows/Fonts/malgun.ttf",
                    "C:/Windows/Fonts/gulim.ttc",
                    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
                    "/System/Library/Fonts/Supplemental/AppleMyungjo.ttf",
                    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }

    let is_latin_gothic = lower_name.contains("centurygothic")
        || lower_name.contains("century gothic")
        || lower_name.contains("franklingothic")
        || lower_name.contains("franklin gothic")
        || lower_name.contains("newsgothic")
        || lower_name.contains("news gothic")
        || lower_name.contains("tradegothic")
        || lower_name.contains("trade gothic")
        || lower_name.contains("bellgothic")
        || lower_name.contains("lettergothic")
        || lower_name.contains("bankgothic")
        || lower_name.contains("copperplate");

    if !is_latin_gothic
        && (lower_name.contains("msgothic")
            || lower_name.contains("ms-gothic")
            || lower_name.contains("mspgothic")
            || lower_name.contains("ms-pgothic")
            || lower_name.contains("kozgoth")
            || lower_name.contains("meiryo")
            || lower_name.contains("yugoth")
            || lower_name.contains("hiragino")
            || lower_name.contains("heiseikakugo")
            || lower_name.contains("gothicbbb")
            || lower_name.contains("ipagothic"))
    {
        if let Some(f) = CJK_JP_GOTHIC
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/msgothic.ttc",
                    "C:/Windows/Fonts/YuGothR.ttc",
                    "C:/Windows/Fonts/meiryo.ttc",
                    "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
                    "/System/Library/Fonts/Hiragino Sans GB.ttc",
                    "/System/Library/Fonts/Hiragino Mincho ProN.ttc",
                    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }

    if lower_name.contains("kozmin")
        || lower_name.contains("ryumin")
        || lower_name.contains("mincho")
        || lower_name.contains("heiseimin")
    {
        if let Some(f) = CJK_JP_MINCHO
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/msmincho.ttc",
                    "C:/Windows/Fonts/YuMincho.ttf",
                    "C:/Windows/Fonts/msgothic.ttc",
                    "C:/Windows/Fonts/meiryo.ttc",
                    "/System/Library/Fonts/Hiragino Mincho ProN.ttc",
                    "/System/Library/Fonts/ヒラギノ明朝 ProN.ttc",
                    "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }

    if lower_name.contains("simsun")
        || lower_name.contains("simhei")
        || lower_name.contains("mingliu")
        || lower_name.contains("stsong")
        || lower_name.contains("stheiti")
        || lower_name.contains("msung")
        || lower_name.contains("mhei")
        || lower_name.contains("kaiti")
    {
        if lower_name.contains("bold") {
            static CJK_CN_BOLD: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
            if let Some(f) = CJK_CN_BOLD
                .get_or_init(|| {
                    find_first_font(&[
                        "C:/Windows/Fonts/msyhbd.ttc",
                        "C:/Windows/Fonts/msyh.ttc",
                        "C:/Windows/Fonts/simhei.ttf",
                        "C:/Windows/Fonts/simsun.ttc",
                        "/System/Library/Fonts/STHeiti Medium.ttc",
                        "/System/Library/Fonts/PingFang.ttc",
                        "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
                        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                    ])
                })
                .clone()
            {
                return Some(f);
            }
        }
        if let Some(f) = CJK_CN
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/msyh.ttc",
                    "C:/Windows/Fonts/simsun.ttc",
                    "C:/Windows/Fonts/mingliu.ttc",
                    "/System/Library/Fonts/PingFang.ttc",
                    "/System/Library/Fonts/STHeiti Medium.ttc",
                    "/System/Library/Fonts/Hiragino Sans GB.ttc",
                    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }

    if lower_name.contains("impact") {
        if let Some(f) = IMPACT
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/impact.ttf",
                    "/System/Library/Fonts/Supplemental/Impact.ttf",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }
    if lower_name.contains("narrow") {
        if let Some(f) = SANS_NARROW
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/ARIALN.TTF",
                    "C:/Windows/Fonts/arialn.ttf",
                    "/System/Library/Fonts/Supplemental/Arial Narrow.ttf",
                ])
            })
            .clone()
        {
            return Some(f);
        }
    }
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
        if lower_name.contains("bold") {
            if let Some(f) = MONO_BOLD
                .get_or_init(|| {
                    find_first_font(&[
                        "C:/Windows/Fonts/courbd.ttf",
                        "C:/Windows/Fonts/consolab.ttf",
                        "/System/Library/Fonts/Supplemental/Courier New Bold.ttf",
                        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
                        "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
                    ])
                })
                .clone()
            {
                return Some(f);
            }
        }
        if lower_name.contains("italic") || lower_name.contains("oblique") {
            if let Some(f) = MONO_ITALIC
                .get_or_init(|| {
                    find_first_font(&[
                        "C:/Windows/Fonts/couri.ttf",
                        "C:/Windows/Fonts/consolai.ttf",
                        "/System/Library/Fonts/Supplemental/Courier New Italic.ttf",
                        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Oblique.ttf",
                        "/usr/share/fonts/truetype/liberation/LiberationMono-Italic.ttf",
                    ])
                })
                .clone()
            {
                return Some(f);
            }
        }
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
    if lower_name.contains("times")
        || lower_name.contains("serif")
        || lower_name.contains("garamond")
        || lower_name.contains("palatino")
        || lower_name.contains("georgia")
        || lower_name.contains("cambria")
        || lower_name.contains("bookman")
        || lower_name.contains("baskerville")
        || lower_name.contains("minion")
        || lower_name.contains("caslon")
        || lower_name.contains("bodoni")
        || lower_name.contains("didot")
        || lower_name.contains("sabon")
        || lower_name.contains("goudy")
    {
        if lower_name.contains("bold") {
            if let Some(f) = SERIF_BOLD
                .get_or_init(|| {
                    find_first_font(&[
                        "C:/Windows/Fonts/timesbd.ttf",
                        "/System/Library/Fonts/Supplemental/Times New Roman Bold.ttf",
                        "/usr/share/fonts/truetype/dejavu/DejaVuSerif-Bold.ttf",
                        "/usr/share/fonts/truetype/liberation/LiberationSerif-Bold.ttf",
                    ])
                })
                .clone()
            {
                return Some(f);
            }
        }
        if lower_name.contains("italic") || lower_name.contains("oblique") {
            if let Some(f) = SERIF_ITALIC
                .get_or_init(|| {
                    find_first_font(&[
                        "C:/Windows/Fonts/timesi.ttf",
                        "/System/Library/Fonts/Supplemental/Times New Roman Italic.ttf",
                        "/usr/share/fonts/truetype/dejavu/DejaVuSerif-Italic.ttf",
                        "/usr/share/fonts/truetype/liberation/LiberationSerif-Italic.ttf",
                    ])
                })
                .clone()
            {
                return Some(f);
            }
        }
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
    if lower_name.contains("italic") || lower_name.contains("oblique") {
        if let Some(f) = SANS_ITALIC
            .get_or_init(|| {
                find_first_font(&[
                    "C:/Windows/Fonts/ariali.ttf",
                    "C:/Windows/Fonts/segoeuii.ttf",
                    "/System/Library/Fonts/Supplemental/Arial Italic.ttf",
                    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",
                    "/usr/share/fonts/truetype/liberation/LiberationSans-Italic.ttf",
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

/// Sanitize common broken embedded TrueType subset tables (e.g., byte-swapped
/// `head.indexToLocFormat`, `hhea.numberOfHMetrics > maxp.numGlyphs`, or
/// non-monotonic `loca` offsets) so `ttf-parser` can outline all valid glyphs.
pub fn sanitize_ttf(mut data: Vec<u8>) -> Vec<u8> {
    if data.len() < 12 {
        return data;
    }
    let sfnt = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if sfnt != 0x0001_0000 && sfnt != 0x7472_7565 {
        return data;
    }
    let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
    if 12 + num_tables * 16 > data.len() {
        return data;
    }

    let mut head_rec: Option<(usize, usize, usize)> = None;
    let mut maxp_rec: Option<(usize, usize, usize)> = None;
    let mut hhea_rec: Option<(usize, usize, usize)> = None;
    let mut loca_rec: Option<(usize, usize, usize)> = None;
    let mut glyf_rec: Option<(usize, usize, usize)> = None;

    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = &data[rec..rec + 4];
        let off = u32::from_be_bytes([data[rec + 8], data[rec + 9], data[rec + 10], data[rec + 11]]) as usize;
        let len = u32::from_be_bytes([data[rec + 12], data[rec + 13], data[rec + 14], data[rec + 15]]) as usize;
        if off.saturating_add(len) > data.len() {
            continue;
        }
        match tag {
            b"head" => head_rec = Some((rec, off, len)),
            b"maxp" => maxp_rec = Some((rec, off, len)),
            b"hhea" => hhea_rec = Some((rec, off, len)),
            b"loca" => loca_rec = Some((rec, off, len)),
            b"glyf" => glyf_rec = Some((rec, off, len)),
            _ => {}
        }
    }

    let num_glyphs = match maxp_rec {
        Some((_, off, len)) if len >= 6 => {
            u16::from_be_bytes([data[off + 4], data[off + 5]]) as usize
        }
        _ => return data,
    };
    if num_glyphs == 0 {
        return data;
    }

    // 1. Repair invalid head.indexToLocFormat (must be 0 or 1).
    let mut loc_fmt: Option<i16> = None;
    if let Some((_, hoff, hlen)) = head_rec {
        if hlen >= 54 {
            let mut fmt = i16::from_be_bytes([data[hoff + 50], data[hoff + 51]]);
            if fmt != 0 && fmt != 1 {
                if let Some((_, _, llen)) = loca_rec {
                    fmt = if llen >= (num_glyphs + 1) * 4 { 1 } else { 0 };
                    let bytes = fmt.to_be_bytes();
                    data[hoff + 50] = bytes[0];
                    data[hoff + 51] = bytes[1];
                }
            }
            loc_fmt = Some(fmt);
        }
    }

    // 2. Clamp hhea.numberOfHMetrics <= maxp.numGlyphs.
    if let Some((_, hhoff, hhlen)) = hhea_rec {
        if hhlen >= 36 {
            let nhm = u16::from_be_bytes([data[hhoff + 34], data[hhoff + 35]]) as usize;
            if nhm > num_glyphs {
                let bytes = (num_glyphs as u16).to_be_bytes();
                data[hhoff + 34] = bytes[0];
                data[hhoff + 35] = bytes[1];
            }
        }
    }

    // 3. Rebuild non-monotonic loca/glyf tables into sorted ascending order.
    if let (Some(fmt), Some((_, hoff, _)), Some((lrec, loff, llen)), Some((grec, goff, glen))) =
        (loc_fmt, head_rec, loca_rec, glyf_rec)
    {
        let needed = (num_glyphs + 1) * if fmt == 1 { 4 } else { 2 };
        if (fmt == 0 || fmt == 1) && llen >= needed {
            let mut offs = Vec::with_capacity(num_glyphs + 1);
            if fmt == 1 {
                for i in 0..=num_glyphs {
                    let p = loff + i * 4;
                    offs.push(u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]));
                }
            } else {
                for i in 0..=num_glyphs {
                    let p = loff + i * 2;
                    offs.push((u16::from_be_bytes([data[p], data[p + 1]]) as u32) * 2);
                }
            }
            let non_monotonic = offs.windows(2).any(|w| w[1] < w[0]);
            if non_monotonic && glen > 0 && glen <= 16 * 1024 * 1024 {
                let mut sorted: Vec<u32> = offs
                    .iter()
                    .copied()
                    .filter(|&o| (o as usize) <= glen)
                    .collect();
                sorted.push(glen as u32);
                sorted.sort_unstable();
                sorted.dedup();

                let mut new_glyf = Vec::with_capacity(glen);
                let mut new_offs = Vec::with_capacity(num_glyphs + 1);
                for i in 0..num_glyphs {
                    new_offs.push(new_glyf.len() as u32);
                    let start = offs[i];
                    let next = offs[i + 1];
                    if next == start {
                        // Explicitly empty glyph (e.g. space); preserve zero length.
                        continue;
                    }
                    if (start as usize) < glen {
                        let end = if next > start && (next as usize) <= glen {
                            Some(next)
                        } else {
                            let idx = sorted.partition_point(|&x| x <= start);
                            sorted.get(idx).copied()
                        };
                        if let Some(end) = end {
                            let s = start as usize;
                            let e = (end as usize).min(glen);
                            if e > s {
                                new_glyf.extend_from_slice(&data[goff + s..goff + e]);
                                while new_glyf.len() % 4 != 0 {
                                    new_glyf.push(0);
                                }
                            }
                        }
                    }
                }
                new_offs.push(new_glyf.len() as u32);

                // Append rebuilt glyf and long-format loca tables.
                while data.len() % 4 != 0 {
                    data.push(0);
                }
                let new_glyf_off = data.len() as u32;
                let new_glyf_len = new_glyf.len() as u32;
                data.extend_from_slice(&new_glyf);

                while data.len() % 4 != 0 {
                    data.push(0);
                }
                let new_loca_off = data.len() as u32;
                let new_loca_len = (new_offs.len() * 4) as u32;
                for o in new_offs {
                    data.extend_from_slice(&o.to_be_bytes());
                }

                // Update table directory entries and set head.indexToLocFormat = 1.
                data[grec + 8..grec + 12].copy_from_slice(&new_glyf_off.to_be_bytes());
                data[grec + 12..grec + 16].copy_from_slice(&new_glyf_len.to_be_bytes());
                data[lrec + 8..lrec + 12].copy_from_slice(&new_loca_off.to_be_bytes());
                data[lrec + 12..lrec + 16].copy_from_slice(&new_loca_len.to_be_bytes());
                data[hoff + 50..hoff + 52].copy_from_slice(&1i16.to_be_bytes());
            }
        }
    }

    data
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
        assert_eq!(font.resolve_ttf_glyph_id(&face, 83, 1, 'S'), Some(ttf_parser::GlyphId(5)));
        assert_eq!(font.resolve_ttf_glyph_id(&face, 1, 1, 'ó'), Some(ttf_parser::GlyphId(1)));
        assert_eq!(font.resolve_ttf_glyph_id(&face, 32, 1, ' '), Some(ttf_parser::GlyphId(2)));
    }

    #[test]
    fn maps_adobe_japan1_cids_to_canonical_unicode() {
        assert_eq!(adobe_japan1_cid_to_char(0x0D8B), Some('備'));
        assert_eq!(adobe_japan1_cid_to_char(0x07DF), Some('考'));
        assert_eq!(adobe_japan1_cid_to_char(0x027F), Some('：'));
        assert_eq!(adobe_japan1_cid_to_char(0x0CD4), Some('日'));
        assert_eq!(adobe_japan1_cid_to_char(0x0E8A), Some('本'));
        assert_eq!(adobe_japan1_cid_to_char(1), Some(' '));
    }
}
