//! Pure-Rust CFF (Type1C & CIDFontType0C) and Type 1 (`eexec`) font outline parsers.
//!
//! Extracts glyph outlines from `/FontFile3` (`/Subtype /Type1C` and `/CIDFontType0C`)
//! and `/FontFile` streams into `Path`, with strict recursion/operator limits for hostile PDF safety.

use std::collections::HashMap;

use crate::limits::Limits;
use crate::path::Path;

const MAX_CS_DEPTH: usize = 24;
const MAX_CS_OPS: usize = 20_000;

/// Complete 391-entry Adobe CFF Standard Strings table (SIDs 0..=390).
const STD_STRINGS: &[&str] = &[
    ".notdef", "space", "exclam", "quotedbl", "numbersign", "dollar", "percent",
    "ampersand", "quoteright", "parenleft", "parenright", "asterisk", "plus", "comma",
    "hyphen", "period", "slash", "zero", "one", "two", "three", "four", "five", "six",
    "seven", "eight", "nine", "colon", "semicolon", "less", "equal", "greater", "question",
    "at", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
    "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "bracketleft", "backslash",
    "bracketright", "asciicircum", "underscore", "quoteleft", "a", "b", "c", "d", "e", "f",
    "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w",
    "x", "y", "z", "braceleft", "bar", "braceright", "asciitilde", "exclamdown", "cent",
    "sterling", "fraction", "yen", "florin", "section", "currency", "quotesingle",
    "quotedblleft", "guillemotleft", "guilsinglleft", "guilsinglright", "fi", "fl", "endash",
    "dagger", "daggerdbl", "periodcentered", "paragraph", "bullet", "quotesinglbase",
    "quotedblbase", "quotedblright", "guillemotright", "ellipsis", "perthousand",
    "questiondown", "grave", "acute", "circumflex", "tilde", "macron", "breve", "dotaccent",
    "dieresis", "ring", "cedilla", "hungarumlaut", "ogonek", "caron", "emdash", "AE",
    "ordfeminine", "Lslash", "Oslash", "OE", "ordmasculine", "ae", "dotlessi", "lslash",
    "oslash", "oe", "germandbls", "onesuperior", "logicalnot", "mu", "trademark", "Eth",
    "onehalf", "plusminus", "Thorn", "onequarter", "divide", "brokenbar", "degree", "thorn",
    "threequarters", "twosuperior", "registered", "minus", "eth", "multiply", "threesuperior",
    "copyright", "Aacute", "Acircumflex", "Adieresis", "Agrave", "Aring", "Atilde",
    "Ccedilla", "Eacute", "Ecircumflex", "Edieresis", "Egrave", "Iacute", "Icircumflex",
    "Idieresis", "Igrave", "Ntilde", "Oacute", "Ocircumflex", "Odieresis", "Ograve",
    "Otilde", "Scaron", "Uacute", "Ucircumflex", "Udieresis", "Ugrave", "Yacute", "Ydieresis",
    "Zcaron", "aacute", "acircumflex", "adieresis", "agrave", "aring", "atilde", "ccedilla",
    "eacute", "ecircumflex", "edieresis", "egrave", "iacute", "icircumflex", "idieresis",
    "igrave", "ntilde", "oacute", "ocircumflex", "odieresis", "ograve", "otilde", "scaron",
    "uacute", "ucircumflex", "udieresis", "ugrave", "yacute", "ydieresis", "zcaron",
    "exclamsmall", "Hungarumlautsmall", "dollaroldstyle", "dollarsuperior", "ampersandsmall",
    "Acutesmall", "parenleftsuperior", "parenrightsuperior", "twodotenleader",
    "onedotenleader", "zerooldstyle", "oneoldstyle", "twooldstyle", "threeoldstyle",
    "fouroldstyle", "fiveoldstyle", "sixoldstyle", "sevenoldstyle", "eightoldstyle",
    "nineoldstyle", "commasuperior", "threequartersemdash", "periodsuperior",
    "questionsmall", "asuperior", "bsuperior", "centsuperior", "dsuperior", "esuperior",
    "isuperior", "lsuperior", "msuperior", "nsuperior", "osuperior", "rsuperior", "ssuperior",
    "tsuperior", "ff", "ffi", "ffl", "parenleftinferior", "parenrightinferior",
    "Circumflexsmall", "hyphensuperior", "Gravesmall", "Asmall", "Bsmall", "Csmall", "Dsmall",
    "Esmall", "Fsmall", "Gsmall", "Hsmall", "Ismall", "Jsmall", "Ksmall", "Lsmall", "Msmall",
    "Nsmall", "Osmall", "Psmall", "Qsmall", "Rsmall", "Ssmall", "Tsmall", "Usmall", "Vsmall",
    "Wsmall", "Xsmall", "Ysmall", "Zsmall", "colonmonetary", "onefitted", "rupiah",
    "Tildesmall", "exclamdownsmall", "centoldstyle", "Lslashsmall", "Scaronsmall",
    "Zcaronsmall", "Dieresissmall", "Brevesmall", "Caronsmall", "Dotaccentsmall",
    "Macronsmall", "figuredash", "hypheninferior", "Ogoneksmall", "Ringsmall", "Cedillasmall",
    "questiondownsmall", "oneeighth", "threeeighths", "fiveeighths", "seveneighths",
    "onethird", "twothirds", "zerosuperior", "foursuperior", "fivesuperior", "sixsuperior",
    "sevensuperior", "eightsuperior", "ninesuperior", "zeroinferior", "oneinferior",
    "twoinferior", "threeinferior", "fourinferior", "fiveinferior", "sixinferior",
    "seveninferior", "eightinferior", "nineinferior", "centinferior", "dollarinferior",
    "periodinferior", "commainferior", "Agravesmall", "Aacutesmall", "Acircumflexsmall",
    "Atildesmall", "Adieresissmall", "Aringsmall", "AEsmall", "Ccedillasmall", "Egravesmall",
    "Eacutesmall", "Ecircumflexsmall", "Edieresissmall", "Igravesmall", "Iacutesmall",
    "Icircumflexsmall", "Idieresissmall", "Ethsmall", "Ntildesmall", "Ogravesmall",
    "Oacutesmall", "Ocircumflexsmall", "Otildesmall", "Odieresissmall", "OEsmall",
    "Oslashsmall", "Ugravesmall", "Uacutesmall", "Ucircumflexsmall", "Udieresissmall",
    "Yacutesmall", "Thornsmall", "Ydieresissmall", "001.000", "001.001", "001.002", "001.003",
    "Black", "Bold", "Book", "Light", "Medium", "Regular", "Roman", "Semibold",
];

fn std_string(sid: u16) -> Option<&'static str> {
    STD_STRINGS.get(sid as usize).copied()
}

/// Predefined CFF Expert charset SIDs (excluding GID 0 = .notdef).
const EXPERT_CHARSET: &[u16] = &[
    1, 229, 230, 231, 232, 233, 234, 235, 236, 237, 238, 13, 14, 15, 99, 239, 240, 241, 242,
    243, 244, 245, 246, 247, 248, 27, 28, 249, 250, 251, 252, 253, 254, 255, 256, 257, 258,
    259, 260, 261, 262, 263, 264, 265, 266, 109, 110, 267, 268, 269, 270, 271, 272, 273, 274,
    275, 276, 277, 278, 279, 280, 281, 282, 283, 284, 285, 286, 287, 288, 289, 290, 291, 292,
    293, 294, 295, 296, 297, 298, 299, 300, 301, 302, 303, 304, 305, 306, 307, 308, 309, 310,
    311, 312, 313, 314, 315, 316, 317, 318, 158, 155, 163, 319, 320, 321, 322, 323, 324, 325,
    326, 150, 164, 169, 327, 328, 329, 330, 331, 332, 333, 334, 335, 336, 337, 338, 339, 340,
    341, 342, 343, 344, 345, 346, 347, 348, 349, 350, 351, 352, 353, 354, 355, 356, 357, 358,
    359, 360, 361, 362, 363, 364, 365, 366, 367, 368, 369, 370, 371, 372, 373, 374, 375, 376,
    377, 378,
];

/// Predefined CFF Expert Subset charset SIDs (excluding GID 0 = .notdef).
const EXPERT_SUBSET_CHARSET: &[u16] = &[
    1, 231, 232, 235, 236, 237, 238, 13, 14, 15, 99, 239, 240, 241, 242, 243, 244, 245, 246,
    247, 248, 27, 28, 249, 250, 251, 253, 254, 255, 256, 257, 258, 259, 260, 261, 262, 263,
    264, 265, 266, 109, 110, 267, 268, 269, 270, 272, 300, 301, 302, 305, 314, 315, 158, 155,
    163, 320, 321, 322, 323, 324, 325, 326, 150, 164, 169, 327, 328, 329, 330, 331, 332, 333,
    334, 335, 336, 337, 338, 339, 340, 341, 342, 343, 344, 345, 346,
];

/// Adobe CFF Appendix C / PostScript Expert Encoding table (code -> CFF Standard String SID).
const EXPERT_ENCODING: &[(u8, u16)] = &[
    (32, 1), (33, 229), (34, 230), (36, 231), (37, 232), (38, 233), (39, 234), (40, 235),
    (41, 236), (42, 237), (43, 238), (44, 13), (45, 14), (46, 15), (47, 99),
    (48, 239), (49, 240), (50, 241), (51, 242), (52, 243), (53, 244), (54, 245), (55, 246),
    (56, 247), (57, 248),
    (58, 27), (59, 28), (60, 249), (61, 250), (62, 251), (63, 252),
    (65, 253), (66, 254), (67, 255), (68, 256), (69, 257), (73, 258), (76, 259), (77, 260),
    (78, 261), (79, 262), (82, 263), (83, 264), (84, 265),
    (86, 266), (87, 109), (88, 110), (89, 267), (90, 268),
    (91, 269), (93, 270), (94, 271), (95, 272), (96, 273),
    (97, 274), (98, 275), (99, 276), (100, 277), (101, 278), (102, 279), (103, 280),
    (104, 281), (105, 282), (106, 283), (107, 284), (108, 285), (109, 286), (110, 287),
    (111, 288), (112, 289), (113, 290), (114, 291), (115, 292), (116, 293), (117, 294),
    (118, 295), (119, 296), (120, 297), (121, 298), (122, 299),
    (123, 300), (124, 301), (125, 302), (126, 303),
    (161, 304), (162, 305), (163, 306), (166, 307), (167, 308), (168, 309), (169, 310),
    (170, 311), (172, 312), (175, 313), (178, 314), (179, 315), (188, 158), (189, 155),
    (190, 163), (191, 319), (194, 316), (195, 317), (196, 318),
    (224, 347), (225, 348), (226, 349), (227, 350), (228, 351), (229, 352), (230, 353),
    (231, 354), (232, 355), (233, 356), (234, 357), (235, 358), (236, 359), (237, 360),
    (238, 361), (239, 362), (240, 363), (241, 364), (242, 365), (243, 366), (244, 367),
    (245, 368), (246, 369), (247, 370), (248, 371), (249, 372), (250, 373), (251, 374),
    (252, 375), (253, 376), (254, 377), (255, 378),
];

/// Parsed bare CFF or Type 1 font holding glyph outlines indexed by glyph name, CID, and GID.
#[derive(Debug, Clone, Default)]
pub struct CffOrType1Font {
    pub glyphs_by_name: HashMap<String, Path>,
    pub glyph_widths_by_name: HashMap<String, f64>,
    pub glyphs_by_cid: HashMap<u16, Path>,
    pub glyphs_by_gid: Vec<Path>,
    pub builtin_encoding: HashMap<u8, String>,
    pub is_cid: bool,
    pub scale: f64,
}

impl CffOrType1Font {
    pub fn width(&self, name: Option<&str>, code: u16) -> Option<f64> {
        if let Some(n) = name {
            if let Some(&w) = self.glyph_widths_by_name.get(n) {
                return Some(w);
            }
        }
        if code < 256 {
            if let Some(n) = self.builtin_encoding.get(&(code as u8)) {
                if let Some(&w) = self.glyph_widths_by_name.get(n) {
                    return Some(w);
                }
            }
        }
        None
    }

    pub fn outline(&self, name: Option<&str>, code: u16, limits: &Limits) -> Option<Path> {
        let _ = limits;
        if let Some(n) = name {
            if let Some(p) = self.glyphs_by_name.get(n) {
                return Some(p.clone());
            }
            if crate::font::glyph_name_to_char(n) == Some(' ') {
                return Some(
                    self.glyphs_by_name
                        .get("space")
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
        if code < 256 {
            if let Some(n) = self.builtin_encoding.get(&(code as u8)) {
                if let Some(p) = self.glyphs_by_name.get(n) {
                    return Some(p.clone());
                }
            }
        }
        if name.is_none() && self.builtin_encoding.is_empty() {
            self.glyphs_by_gid.get(code as usize).cloned()
        } else {
            None
        }
    }

    pub fn outline_cid(&self, cid: u16) -> Option<Path> {
        if let Some(path) = self.glyphs_by_cid.get(&cid) {
            return Some(path.clone());
        }
        if self.is_cid {
            return self.glyphs_by_cid.get(&0).cloned();
        }
        self.glyphs_by_gid.get(cid as usize).cloned()
    }
}

struct FontDictInfo<'a> {
    local_subrs: Vec<&'a [u8]>,
    scale: f64,
}

#[derive(Clone, Copy)]
struct SeacReq {
    adx: f64,
    ady: f64,
    bchar: u8,
    achar: u8,
}

/// Parse a bare CFF (`Type1C` or `CIDFontType0C`) font program.
pub fn parse_cff(data: &[u8], limits: &Limits) -> Option<CffOrType1Font> {
    if data.len() < 4 {
        return None;
    }
    let hdr_size = data[2] as usize;
    if hdr_size < 4 || hdr_size >= data.len() {
        return None;
    }
    let (_names, after_names) = read_cff_index(data, hdr_size)?;
    let (top_dicts, after_top) = read_cff_index(data, after_names)?;
    let (strings, after_strings) = read_cff_index(data, after_top)?;
    let (gsubrs, _) = read_cff_index(data, after_strings).unwrap_or((Vec::new(), after_strings));

    let top = top_dicts.first()?;
    let mut charset_off: usize = 0; // default ISOAdobe
    let mut encoding_off: usize = 0; // default StandardEncoding
    let mut charstrings_off: Option<usize> = None;
    let mut private_info: Option<(usize, usize)> = None;
    let mut matrix_scale = 0.001f64;
    let mut top_has_matrix = false;
    let mut is_cid = false;
    let mut fd_array_off: Option<usize> = None;
    let mut fd_select_off: Option<usize> = None;

    parse_cff_dict(top, |op, ops| match op {
        15 => {
            if let Some(&v) = ops.first() {
                charset_off = v.max(0.0) as usize;
            }
        }
        16 => {
            if let Some(&v) = ops.first() {
                encoding_off = v.max(0.0) as usize;
            }
        }
        17 => charstrings_off = ops.first().map(|&v| v.max(0.0) as usize),
        18 => {
            if ops.len() >= 2 {
                private_info = Some((ops[1].max(0.0) as usize, ops[0].max(0.0) as usize));
            }
        }
        1207 => {
            // FontMatrix (12, 7)
            if let Some(&sx) = ops.first() {
                if sx.abs() > 1e-9 && sx.is_finite() {
                    matrix_scale = sx;
                    top_has_matrix = true;
                }
            }
        }
        1230 => is_cid = true, // ROS (12, 30)
        1236 => fd_array_off = ops.first().map(|&v| v.max(0.0) as usize), // FDArray (12, 36)
        1237 => fd_select_off = ops.first().map(|&v| v.max(0.0) as usize), // FDSelect (12, 37)
        _ => {}
    });

    let cs_off = charstrings_off?;
    let (charstrings, _) = read_cff_index(data, cs_off)?;
    let n_glyphs = charstrings.len();

    let (default_local_subrs, default_wx, nominal_wx) = read_private_dict(data, private_info);
    let mut fd_infos: Vec<FontDictInfo<'_>> = Vec::new();
    let mut gid_to_fd: Vec<usize> = Vec::new();

    if is_cid {
        if let Some(fda_off) = fd_array_off {
            if let Some((fds, _)) = read_cff_index(data, fda_off) {
                for fd_bytes in fds {
                    let mut pinfo = None;
                    let mut fd_scale = matrix_scale;
                    parse_cff_dict(fd_bytes, |op, ops| match op {
                        18 => {
                            if ops.len() >= 2 {
                                pinfo = Some((ops[1].max(0.0) as usize, ops[0].max(0.0) as usize));
                            }
                        }
                        1207 => {
                            if let Some(&sx) = ops.first() {
                                if sx.abs() > 1e-9 && sx.is_finite() {
                                    // Per Adobe CFF Spec §18, FDArray FontMatrix concatenates with Top DICT FontMatrix.
                                    let prod = matrix_scale * sx;
                                    fd_scale = if top_has_matrix && prod.abs() >= 1e-5 { prod } else { sx };
                                }
                            }
                        }
                        _ => {}
                    });
                    let (local_subrs, _, _) = read_private_dict(data, pinfo);
                    fd_infos.push(FontDictInfo {
                        local_subrs,
                        scale: fd_scale,
                    });
                }
            }
        }
        if let Some(fds_off) = fd_select_off {
            gid_to_fd = parse_fd_select(data, fds_off, n_glyphs);
        }
    }

    let get_str = |sid: u16| -> String {
        if (sid as usize) >= 391 {
            let idx = sid as usize - 391;
            strings
                .get(idx)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default()
        } else {
            std_string(sid).unwrap_or("").to_string()
        }
    };

    // Parse charset (GID -> SID for non-CID, or GID -> CID for CID-keyed CFF).
    let gid_to_sid = parse_cff_charset(data, charset_off, n_glyphs);

    let mut font = CffOrType1Font {
        is_cid,
        scale: matrix_scale,
        ..Default::default()
    };

    // Charstrings are independent, so large fonts run them in parallel.
    let run = |(gid, cs): (usize, &&[u8])| -> Option<(Path, Option<f64>, Option<SeacReq>)> {
        let (lsubrs, scale) = if is_cid && !fd_infos.is_empty() {
            let fd_idx = gid_to_fd.get(gid).copied().unwrap_or(0);
            if let Some(info) = fd_infos.get(fd_idx) {
                (info.local_subrs.as_slice(), info.scale)
            } else {
                (default_local_subrs.as_slice(), matrix_scale)
            }
        } else {
            (default_local_subrs.as_slice(), matrix_scale)
        };
        let mut runner = CharStringRunner {
            path: Path::new(),
            x: 0.0,
            y: 0.0,
            scale,
            stack: Vec::with_capacity(48),
            ps_stack: Vec::with_capacity(8),
            transient: [0.0; 32],
            flex_pts: Vec::new(),
            in_flex: false,
            n_stems: 0,
            has_width: false,
            glyph_width: None,
            ops: 0,
            seac: None,
            limits,
            local_subrs: lsubrs,
            global_subrs: &gsubrs,
        };
        runner.exec_type2(cs, 0)?;
        Some((runner.path, runner.glyph_width, runner.seac))
    };
    let glyphs: Vec<_> = if charstrings.len() >= 64 {
        use rayon::prelude::*;
        charstrings.par_iter().enumerate().map(run).collect()
    } else {
        charstrings.iter().enumerate().map(run).collect()
    };
    let mut seac_fixups: Vec<(usize, SeacReq)> = Vec::new();
    for (gid, glyph) in glyphs.into_iter().enumerate() {
        let Some((path, glyph_width, seac)) = glyph else {
            font.glyphs_by_gid.push(Path::new());
            continue;
        };
        if let Some(req) = seac {
            seac_fixups.push((gid, req));
        }
        if is_cid {
            let cid = gid_to_sid.get(gid).copied().unwrap_or(gid as u16);
            font.glyphs_by_cid.insert(cid, path.clone());
        } else if let Some(&sid) = gid_to_sid.get(gid) {
            let name = get_str(sid);
            if !name.is_empty() {
                let wx = glyph_width
                    .map(|d| nominal_wx + d)
                    .unwrap_or(default_wx);
                if wx > 0.0 || default_wx > 0.0 || nominal_wx > 0.0 {
                    font.glyph_widths_by_name
                        .insert(name.clone(), wx * matrix_scale * 1000.0);
                }
                font.glyphs_by_name.insert(name, path.clone());
            }
        }
        font.glyphs_by_gid.push(path);
    }

    // Parse built-in encoding for non-CID CFF fonts.
    if !is_cid {
        match encoding_off {
            0 => {
                for (code, name) in crate::font::standard_encoding_names() {
                    font.builtin_encoding.insert(code, name.to_string());
                }
            }
            1 => {
                for &(code, sid) in EXPERT_ENCODING {
                    if let Some(name) = std_string(sid) {
                        font.builtin_encoding.insert(code, name.to_string());
                    }
                }
            }
            off if off > 1 && off < data.len() => {
                let raw_fmt = data[off];
                let fmt = raw_fmt & 0x7F;
                let has_supp = (raw_fmt & 0x80) != 0;
                let mut p = off + 1;
                if fmt == 0 && p < data.len() {
                    let n_codes = data[p] as usize;
                    p += 1;
                    for k in 0..n_codes {
                        if p >= data.len() {
                            break;
                        }
                        let code = data[p];
                        p += 1;
                        let gid = k + 1;
                        if let Some(&sid) = gid_to_sid.get(gid) {
                            let name = get_str(sid);
                            if !name.is_empty() {
                                font.builtin_encoding.insert(code, name);
                            }
                        }
                    }
                } else if fmt == 1 && p < data.len() {
                    let n_ranges = data[p] as usize;
                    p += 1;
                    let mut gid = 1usize;
                    for _ in 0..n_ranges {
                        if p + 1 >= data.len() {
                            break;
                        }
                        let first = data[p];
                        let n_left = data[p + 1] as usize;
                        p += 2;
                        for k in 0..=n_left {
                            if gid >= n_glyphs {
                                break;
                            }
                            if let Some(code) = first.checked_add(k as u8) {
                                if let Some(&sid) = gid_to_sid.get(gid) {
                                    let name = get_str(sid);
                                    if !name.is_empty() {
                                        font.builtin_encoding.insert(code, name);
                                    }
                                }
                            }
                            gid += 1;
                        }
                    }
                }
                if has_supp && p < data.len() {
                    let n_sups = data[p] as usize;
                    p += 1;
                    for _ in 0..n_sups {
                        if p + 2 >= data.len() {
                            break;
                        }
                        let code = data[p];
                        let sid = u16::from_be_bytes([data[p + 1], data[p + 2]]);
                        p += 3;
                        let name = get_str(sid);
                        if !name.is_empty() {
                            font.builtin_encoding.insert(code, name);
                        }
                    }
                }
            }
            _ => {}
        }

        // Apply Type 2 `seac` composite accents.
        for (gid, req) in seac_fixups {
            if let Some(mut comp) = build_seac_path(&font.glyphs_by_name, req, matrix_scale) {
                if let Some(slot) = font.glyphs_by_gid.get_mut(gid) {
                    *slot = comp.clone();
                }
                if let Some(&sid) = gid_to_sid.get(gid) {
                    let name = get_str(sid);
                    if !name.is_empty() {
                        font.glyphs_by_name.insert(name, std::mem::take(&mut comp));
                    }
                }
            }
        }
    }

    Some(font)
}

fn read_private_dict<'a>(
    data: &'a [u8],
    private_info: Option<(usize, usize)>,
) -> (Vec<&'a [u8]>, f64, f64) {
    let Some((poff, psize)) = private_info else {
        return (Vec::new(), 0.0, 0.0);
    };
    if poff.saturating_add(psize) > data.len() {
        return (Vec::new(), 0.0, 0.0);
    }
    let pdict = &data[poff..poff + psize];
    let mut subr_rel = None;
    let mut default_wx = 0.0f64;
    let mut nominal_wx = 0.0f64;
    parse_cff_dict(pdict, |op, ops| match op {
        19 => {
            subr_rel = ops.first().map(|&v| v.max(0.0) as usize);
        }
        20 => {
            if let Some(&v) = ops.first() {
                default_wx = v;
            }
        }
        21 => {
            if let Some(&v) = ops.first() {
                nominal_wx = v;
            }
        }
        _ => {}
    });
    let subrs = subr_rel
        .and_then(|rel| read_cff_index(data, poff.saturating_add(rel)))
        .map(|(ls, _)| ls)
        .unwrap_or_default();
    (subrs, default_wx, nominal_wx)
}

fn parse_fd_select(data: &[u8], off: usize, n_glyphs: usize) -> Vec<usize> {
    if off >= data.len() {
        return vec![0; n_glyphs];
    }
    let fmt = data[off];
    let mut out = vec![0usize; n_glyphs];
    match fmt {
        0 => {
            let avail = (data.len() - (off + 1)).min(n_glyphs);
            for gid in 0..avail {
                out[gid] = data[off + 1 + gid] as usize;
            }
        }
        3 => {
            if off + 3 > data.len() {
                return out;
            }
            let n_ranges = u16::from_be_bytes([data[off + 1], data[off + 2]]) as usize;
            let mut p = off + 3;
            for _ in 0..n_ranges {
                if p + 5 > data.len() {
                    break;
                }
                let first = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
                let fd = data[p + 2] as usize;
                let next_first = u16::from_be_bytes([data[p + 3], data[p + 4]]) as usize;
                p += 3;
                let lo = first.min(n_glyphs);
                let hi = next_first.min(n_glyphs);
                for slot in &mut out[lo..hi] {
                    *slot = fd;
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_cff_charset(data: &[u8], charset_off: usize, n_glyphs: usize) -> Vec<u16> {
    let mut gid_to_sid = vec![0u16; n_glyphs];
    if n_glyphs == 0 {
        return gid_to_sid;
    }
    match charset_off {
        0 => {
            // ISOAdobe predefined charset (SIDs 1..=228)
            for gid in 1..n_glyphs.min(229) {
                gid_to_sid[gid] = gid as u16;
            }
        }
        1 => {
            for (i, &sid) in EXPERT_CHARSET.iter().enumerate() {
                let gid = i + 1;
                if gid >= n_glyphs {
                    break;
                }
                gid_to_sid[gid] = sid;
            }
        }
        2 => {
            for (i, &sid) in EXPERT_SUBSET_CHARSET.iter().enumerate() {
                let gid = i + 1;
                if gid >= n_glyphs {
                    break;
                }
                gid_to_sid[gid] = sid;
            }
        }
        off if off > 2 && off < data.len() => {
            let fmt = data[off];
            let mut p = off + 1;
            let mut gid = 1usize;
            match fmt {
                0 => {
                    while gid < n_glyphs && p + 1 < data.len() {
                        gid_to_sid[gid] = u16::from_be_bytes([data[p], data[p + 1]]);
                        gid += 1;
                        p += 2;
                    }
                }
                1 => {
                    while gid < n_glyphs && p + 2 < data.len() {
                        let sid = u16::from_be_bytes([data[p], data[p + 1]]);
                        let n_left = data[p + 2] as usize;
                        p += 3;
                        for k in 0..=n_left {
                            if gid >= n_glyphs {
                                break;
                            }
                            gid_to_sid[gid] = sid.saturating_add(k as u16);
                            gid += 1;
                        }
                    }
                }
                2 => {
                    while gid < n_glyphs && p + 3 < data.len() {
                        let sid = u16::from_be_bytes([data[p], data[p + 1]]);
                        let n_left = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
                        p += 4;
                        for k in 0..=n_left {
                            if gid >= n_glyphs {
                                break;
                            }
                            gid_to_sid[gid] = sid.saturating_add(k as u16);
                            gid += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    gid_to_sid
}

fn build_seac_path(glyphs: &HashMap<String, Path>, req: SeacReq, scale: f64) -> Option<Path> {
    let bname = crate::font::standard_encoding_name(req.bchar)?;
    let aname = crate::font::standard_encoding_name(req.achar)?;
    let base = glyphs.get(bname)?;
    let accent = glyphs.get(aname)?;
    let mut out = base.clone();
    let shifted = accent.transform([1.0, 0.0, 0.0, 1.0, req.adx * scale, req.ady * scale]);
    out.append(&shifted);
    Some(out)
}

fn read_cff_index(data: &[u8], offset: usize) -> Option<(Vec<&[u8]>, usize)> {
    if offset + 2 > data.len() {
        return None;
    }
    let count = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
    if count == 0 {
        return Some((Vec::new(), offset + 2));
    }
    if offset + 3 > data.len() {
        return None;
    }
    let off_size = data[offset + 2] as usize;
    if off_size == 0 || off_size > 4 {
        return None;
    }
    let offs_start = offset + 3;
    let offs_bytes = (count + 1).checked_mul(off_size)?;
    if offs_start + offs_bytes > data.len() {
        return None;
    }
    let read_off = |idx: usize| -> usize {
        let p = offs_start + idx * off_size;
        let mut v = 0usize;
        for i in 0..off_size {
            v = (v << 8) | data[p + i] as usize;
        }
        v
    };
    let data_base = offs_start + offs_bytes - 1;
    let mut items = Vec::with_capacity(count.min(65535));
    let mut end_pos = data_base + 1;
    for i in 0..count {
        let a = read_off(i);
        let b = read_off(i + 1);
        if a > b || data_base + b > data.len() {
            return None;
        }
        items.push(&data[data_base + a..data_base + b]);
        end_pos = data_base + b;
    }
    Some((items, end_pos))
}

fn parse_cff_dict(bytes: &[u8], mut on_op: impl FnMut(u16, &[f64])) {
    let mut ops: Vec<f64> = Vec::with_capacity(16);
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            0..=21 => {
                i += 1;
                let op = if b == 12 {
                    if i >= bytes.len() {
                        break;
                    }
                    let b2 = bytes[i];
                    i += 1;
                    1200 + b2 as u16
                } else {
                    b as u16
                };
                on_op(op, &ops);
                ops.clear();
            }
            28 => {
                if i + 3 > bytes.len() {
                    break;
                }
                let v = i16::from_be_bytes([bytes[i + 1], bytes[i + 2]]) as f64;
                ops.push(v);
                i += 3;
            }
            29 => {
                if i + 5 > bytes.len() {
                    break;
                }
                let v = i32::from_be_bytes([bytes[i + 1], bytes[i + 2], bytes[i + 3], bytes[i + 4]])
                    as f64;
                ops.push(v);
                i += 5;
            }
            30 => {
                i += 1;
                let mut s = String::new();
                'nib: while i < bytes.len() {
                    let byte = bytes[i];
                    i += 1;
                    for nib in [byte >> 4, byte & 0x0F] {
                        match nib {
                            0..=9 => s.push((b'0' + nib) as char),
                            0xA => s.push('.'),
                            0xB => s.push('E'),
                            0xC => s.push_str("E-"),
                            0xE => s.push('-'),
                            0xF => break 'nib,
                            _ => {}
                        }
                    }
                }
                ops.push(s.parse::<f64>().unwrap_or(0.0));
            }
            32..=246 => {
                ops.push((b as i32 - 139) as f64);
                i += 1;
            }
            247..=250 => {
                if i + 2 > bytes.len() {
                    break;
                }
                let v = (b as i32 - 247) * 256 + bytes[i + 1] as i32 + 108;
                ops.push(v as f64);
                i += 2;
            }
            251..=254 => {
                if i + 2 > bytes.len() {
                    break;
                }
                let v = -((b as i32 - 251) * 256) - bytes[i + 1] as i32 - 108;
                ops.push(v as f64);
                i += 2;
            }
            _ => i += 1,
        }
    }
}

struct CharStringRunner<'a> {
    path: Path,
    x: f64,
    y: f64,
    scale: f64,
    stack: Vec<f64>,
    ps_stack: Vec<f64>,
    /// Type 2 transient array (`put` / `get`).
    transient: [f64; 32],
    flex_pts: Vec<(f64, f64)>,
    in_flex: bool,
    n_stems: usize,
    has_width: bool,
    glyph_width: Option<f64>,
    ops: usize,
    seac: Option<SeacReq>,
    limits: &'a Limits,
    local_subrs: &'a [&'a [u8]],
    global_subrs: &'a [&'a [u8]],
}

impl<'a> CharStringRunner<'a> {
    fn rmove(&mut self, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
        if self.in_flex {
            self.flex_pts.push((self.x, self.y));
        } else {
            self.path.move_to(self.x * self.scale, self.y * self.scale);
        }
    }

    fn rline(&mut self, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
        let _ = self
            .path
            .line_to(self.x * self.scale, self.y * self.scale, self.limits);
    }

    fn rcurve(&mut self, dx1: f64, dy1: f64, dx2: f64, dy2: f64, dx3: f64, dy3: f64) {
        let x1 = self.x + dx1;
        let y1 = self.y + dy1;
        let x2 = x1 + dx2;
        let y2 = y1 + dy2;
        let x3 = x2 + dx3;
        let y3 = y2 + dy3;
        self.x = x3;
        self.y = y3;
        let _ = self.path.cubic_to(
            x1 * self.scale,
            y1 * self.scale,
            x2 * self.scale,
            y2 * self.scale,
            x3 * self.scale,
            y3 * self.scale,
            0.0015,
            self.limits,
        );
    }

    #[inline]
    fn strip_opt_width(&mut self, odd_means_width: bool) -> usize {
        if !self.has_width {
            self.has_width = true;
            let has = if odd_means_width {
                self.stack.len() % 2 == 1
            } else {
                self.stack.len() % 2 == 0
            };
            if has && !self.stack.is_empty() {
                self.glyph_width = Some(self.stack[0]);
                return 1;
            }
        }
        0
    }

    fn exec_type2(&mut self, cs: &[u8], depth: usize) -> Option<()> {
        if depth > MAX_CS_DEPTH {
            return None;
        }
        let mut i = 0;
        while i < cs.len() {
            self.ops += 1;
            if self.ops > MAX_CS_OPS {
                return None;
            }
            let b = cs[i];
            match b {
                1 | 3 | 18 | 23 => {
                    // hstem / vstem / hstemhm / vstemhm
                    let start = self.strip_opt_width(true);
                    self.n_stems += self.stack.len().saturating_sub(start) / 2;
                    self.stack.clear();
                    i += 1;
                }
                19 | 20 => {
                    // hintmask / cntrmask
                    let start = self.strip_opt_width(true);
                    self.n_stems += self.stack.len().saturating_sub(start) / 2;
                    self.stack.clear();
                    i += 1 + (self.n_stems + 7) / 8;
                }
                4 => {
                    // vmoveto: optional width at stack[0], dy is always at stack top.
                    let _ = self.strip_opt_width(false);
                    if let Some(&dy) = self.stack.last() {
                        self.rmove(0.0, dy);
                    }
                    self.stack.clear();
                    i += 1;
                }
                5 => {
                    // rlineto
                    let mut k = 0;
                    while k + 1 < self.stack.len() {
                        self.rline(self.stack[k], self.stack[k + 1]);
                        k += 2;
                    }
                    self.stack.clear();
                    i += 1;
                }
                6 | 7 => {
                    // hlineto / vlineto
                    let mut horiz = b == 6;
                    let vals = std::mem::take(&mut self.stack);
                    for v in vals {
                        if horiz {
                            self.rline(v, 0.0);
                        } else {
                            self.rline(0.0, v);
                        }
                        horiz = !horiz;
                    }
                    i += 1;
                }
                8 => {
                    // rrcurveto
                    let mut k = 0;
                    while k + 5 < self.stack.len() {
                        self.rcurve(
                            self.stack[k],
                            self.stack[k + 1],
                            self.stack[k + 2],
                            self.stack[k + 3],
                            self.stack[k + 4],
                            self.stack[k + 5],
                        );
                        k += 6;
                    }
                    self.stack.clear();
                    i += 1;
                }
                10 => {
                    if let Some(idx) = self.stack.pop() {
                        let bias = subr_bias(self.local_subrs.len());
                        let real = (idx as isize).checked_add(bias)?;
                        if let Some(subr) = self.local_subrs.get(real as usize) {
                            self.exec_type2(subr, depth + 1)?;
                        }
                    }
                    i += 1;
                }
                11 => return Some(()),
                12 => {
                    let sub = cs.get(i + 1).copied().unwrap_or(0);
                    i += 2;
                    match sub {
                        // Arithmetic, logic and storage operators (Adobe TN 5177, §4.5-4.6).
                        3 | 4 | 10 | 11 | 12 | 15 | 24 => {
                            let rhs = self.stack.pop()?;
                            let lhs = self.stack.last_mut()?;
                            *lhs = match sub {
                                3 => f64::from(u8::from(*lhs != 0.0 && rhs != 0.0)),
                                4 => f64::from(u8::from(*lhs != 0.0 || rhs != 0.0)),
                                10 => *lhs + rhs,
                                11 => *lhs - rhs,
                                12 => *lhs / rhs,
                                15 => f64::from(u8::from(*lhs == rhs)),
                                _ => *lhs * rhs,
                            };
                            if !lhs.is_finite() {
                                return None;
                            }
                        }
                        5 | 9 | 14 | 26 => {
                            let v = self.stack.last_mut()?;
                            *v = match sub {
                                5 => f64::from(u8::from(*v == 0.0)),
                                9 => v.abs(),
                                14 => -*v,
                                _ => v.max(0.0).sqrt(),
                            };
                        }
                        18 => {
                            self.stack.pop()?;
                        }
                        20 => {
                            let idx = self.stack.pop()?;
                            let val = self.stack.pop()?;
                            if let Some(slot) = self.transient.get_mut(idx as usize) {
                                *slot = val;
                            }
                        }
                        21 => {
                            let idx = self.stack.pop()?;
                            self.stack.push(self.transient.get(idx as usize).copied().unwrap_or(0.0));
                        }
                        22 => {
                            let v2 = self.stack.pop()?;
                            let v1 = self.stack.pop()?;
                            let s2 = self.stack.pop()?;
                            let s1 = self.stack.last_mut()?;
                            if v1 > v2 {
                                *s1 = s2;
                            }
                        }
                        23 => {
                            // `random`: any value in (0, 1]; keep rendering deterministic.
                            self.stack.push(0.5);
                        }
                        27 => {
                            let v = *self.stack.last()?;
                            self.stack.push(v);
                        }
                        28 => {
                            let n = self.stack.len();
                            if n < 2 {
                                return None;
                            }
                            self.stack.swap(n - 1, n - 2);
                        }
                        29 => {
                            let i = self.stack.pop()?.max(0.0) as usize;
                            let n = self.stack.len();
                            let v = *self.stack.get(n.checked_sub(i + 1)?)?;
                            self.stack.push(v);
                        }
                        30 => {
                            let j = self.stack.pop()?;
                            let n = self.stack.pop()?;
                            if n > 0.0 {
                                let n = n as usize;
                                let len = self.stack.len();
                                let start = len.checked_sub(n)?;
                                let k = (j as i64).rem_euclid(n as i64) as usize;
                                self.stack[start..].rotate_right(k);
                            }
                        }
                        34 if self.stack.len() >= 7 => {
                            // hflex
                            let s = std::mem::take(&mut self.stack);
                            self.rcurve(s[0], 0.0, s[1], s[2], s[3], 0.0);
                            self.rcurve(s[4], 0.0, s[5], -s[2], s[6], 0.0);
                        }
                        35 if self.stack.len() >= 12 => {
                            // flex
                            let s = std::mem::take(&mut self.stack);
                            self.rcurve(s[0], s[1], s[2], s[3], s[4], s[5]);
                            self.rcurve(s[6], s[7], s[8], s[9], s[10], s[11]);
                        }
                        36 if self.stack.len() >= 9 => {
                            // hflex1
                            let s = std::mem::take(&mut self.stack);
                            let dy_end = -(s[1] + s[3] + s[7]);
                            self.rcurve(s[0], s[1], s[2], s[3], s[4], 0.0);
                            self.rcurve(s[5], 0.0, s[6], s[7], s[8], dy_end);
                        }
                        37 if self.stack.len() >= 11 => {
                            // flex1
                            let s = std::mem::take(&mut self.stack);
                            let dx_sum = s[0] + s[2] + s[4] + s[6] + s[8];
                            let dy_sum = s[1] + s[3] + s[5] + s[7] + s[9];
                            let (dx6, dy6) = if dx_sum.abs() > dy_sum.abs() {
                                (s[10], -dy_sum)
                            } else {
                                (-dx_sum, s[10])
                            };
                            self.rcurve(s[0], s[1], s[2], s[3], s[4], s[5]);
                            self.rcurve(s[6], s[7], s[8], s[9], dx6, dy6);
                        }
                        _ => {
                            self.stack.clear();
                        }
                    }
                }
                14 => {
                    // endchar (optional width + optional seac 4 args)
                    let rem_len = self.stack.len();
                    let start = if !self.has_width && (rem_len == 1 || rem_len == 5) {
                        self.has_width = true;
                        self.glyph_width = Some(self.stack[0]);
                        1
                    } else {
                        0
                    };
                    if rem_len >= start + 4 {
                        self.seac = Some(SeacReq {
                            adx: self.stack[start],
                            ady: self.stack[start + 1],
                            bchar: self.stack[start + 2] as u8,
                            achar: self.stack[start + 3] as u8,
                        });
                    }
                    self.path.close();
                    return Some(());
                }
                21 => {
                    // rmoveto: optional width at stack[0], (dx, dy) are always at stack top.
                    let _ = self.strip_opt_width(true);
                    let n = self.stack.len();
                    if n >= 2 {
                        self.rmove(self.stack[n - 2], self.stack[n - 1]);
                    }
                    self.stack.clear();
                    i += 1;
                }
                22 => {
                    // hmoveto: optional width at stack[0], dx is always at stack top.
                    let _ = self.strip_opt_width(false);
                    if let Some(&dx) = self.stack.last() {
                        self.rmove(dx, 0.0);
                    }
                    self.stack.clear();
                    i += 1;
                }
                24 => {
                    // rcurveline
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    while k + 7 < s.len() {
                        self.rcurve(s[k], s[k + 1], s[k + 2], s[k + 3], s[k + 4], s[k + 5]);
                        k += 6;
                    }
                    if k + 1 < s.len() {
                        self.rline(s[k], s[k + 1]);
                    }
                    i += 1;
                }
                25 => {
                    // rlinecurve
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    while k + 7 < s.len() {
                        self.rline(s[k], s[k + 1]);
                        k += 2;
                    }
                    if k + 5 < s.len() {
                        self.rcurve(s[k], s[k + 1], s[k + 2], s[k + 3], s[k + 4], s[k + 5]);
                    }
                    i += 1;
                }
                26 => {
                    // vvcurveto
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    let mut dx1 = if s.len() % 4 == 1 {
                        k = 1;
                        s[0]
                    } else {
                        0.0
                    };
                    while k + 3 < s.len() {
                        self.rcurve(dx1, s[k], s[k + 1], s[k + 2], 0.0, s[k + 3]);
                        dx1 = 0.0;
                        k += 4;
                    }
                    i += 1;
                }
                27 => {
                    // hhcurveto
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    let mut dy1 = if s.len() % 4 == 1 {
                        k = 1;
                        s[0]
                    } else {
                        0.0
                    };
                    while k + 3 < s.len() {
                        self.rcurve(s[k], dy1, s[k + 1], s[k + 2], s[k + 3], 0.0);
                        dy1 = 0.0;
                        k += 4;
                    }
                    i += 1;
                }
                28 => {
                    if i + 3 > cs.len() {
                        break;
                    }
                    let v = i16::from_be_bytes([cs[i + 1], cs[i + 2]]) as f64;
                    self.stack.push(v);
                    i += 3;
                }
                29 => {
                    if let Some(idx) = self.stack.pop() {
                        let bias = subr_bias(self.global_subrs.len());
                        let real = (idx as isize).checked_add(bias)?;
                        if let Some(subr) = self.global_subrs.get(real as usize) {
                            self.exec_type2(subr, depth + 1)?;
                        }
                    }
                    i += 1;
                }
                30 | 31 => {
                    // vhcurveto (30) / hvcurveto (31)
                    let s = std::mem::take(&mut self.stack);
                    let mut k = 0;
                    let mut horiz = b == 31;
                    while k + 3 < s.len() {
                        let extra = if k + 5 == s.len() { s[k + 4] } else { 0.0 };
                        if horiz {
                            self.rcurve(s[k], 0.0, s[k + 1], s[k + 2], extra, s[k + 3]);
                        } else {
                            self.rcurve(0.0, s[k], s[k + 1], s[k + 2], s[k + 3], extra);
                        }
                        horiz = !horiz;
                        k += if k + 5 == s.len() { 5 } else { 4 };
                    }
                    i += 1;
                }
                32..=246 => {
                    self.stack.push((b as i32 - 139) as f64);
                    i += 1;
                }
                247..=250 => {
                    if i + 2 > cs.len() {
                        break;
                    }
                    let v = (b as i32 - 247) * 256 + cs[i + 1] as i32 + 108;
                    self.stack.push(v as f64);
                    i += 2;
                }
                251..=254 => {
                    if i + 2 > cs.len() {
                        break;
                    }
                    let v = -((b as i32 - 251) * 256) - cs[i + 1] as i32 - 108;
                    self.stack.push(v as f64);
                    i += 2;
                }
                255 => {
                    if i + 5 > cs.len() {
                        break;
                    }
                    let raw = i32::from_be_bytes([cs[i + 1], cs[i + 2], cs[i + 3], cs[i + 4]]);
                    self.stack.push(raw as f64 / 65536.0);
                    i += 5;
                }
                _ => i += 1,
            }
        }
        Some(())
    }

    fn exec_type1(&mut self, cs: &[u8], depth: usize) -> Option<()> {
        if depth > MAX_CS_DEPTH {
            return None;
        }
        let mut i = 0;
        while i < cs.len() {
            self.ops += 1;
            if self.ops > MAX_CS_OPS {
                return None;
            }
            let b = cs[i];
            match b {
                1 | 3 => {
                    self.stack.clear();
                    i += 1;
                }
                4 => {
                    if let Some(&dy) = self.stack.last() {
                        self.rmove(0.0, dy);
                    }
                    self.stack.clear();
                    i += 1;
                }
                5 => {
                    if self.stack.len() >= 2 {
                        self.rline(self.stack[0], self.stack[1]);
                    }
                    self.stack.clear();
                    i += 1;
                }
                6 => {
                    if let Some(&dx) = self.stack.first() {
                        self.rline(dx, 0.0);
                    }
                    self.stack.clear();
                    i += 1;
                }
                7 => {
                    if let Some(&dy) = self.stack.first() {
                        self.rline(0.0, dy);
                    }
                    self.stack.clear();
                    i += 1;
                }
                8 => {
                    if self.stack.len() >= 6 {
                        self.rcurve(
                            self.stack[0],
                            self.stack[1],
                            self.stack[2],
                            self.stack[3],
                            self.stack[4],
                            self.stack[5],
                        );
                    }
                    self.stack.clear();
                    i += 1;
                }
                9 => {
                    self.path.close();
                    self.stack.clear();
                    i += 1;
                }
                10 => {
                    if let Some(idx) = self.stack.pop() {
                        let k = idx as isize;
                        if k >= 0 && (k as usize) < self.local_subrs.len() {
                            self.exec_type1(self.local_subrs[k as usize], depth + 1);
                        }
                    }
                    i += 1;
                }
                11 => return Some(()),
                12 => {
                    let sub = cs.get(i + 1).copied().unwrap_or(0);
                    i += 2;
                    match sub {
                        0 | 1 | 2 => {
                            // dotsection / vstem3 / hstem3
                            self.stack.clear();
                        }
                        6 => {
                            // seac: asb adx ady bchar achar
                            if self.stack.len() >= 5 {
                                let n = self.stack.len();
                                self.seac = Some(SeacReq {
                                    adx: self.stack[n - 4] - self.stack[n - 5],
                                    ady: self.stack[n - 3],
                                    bchar: self.stack[n - 2] as u8,
                                    achar: self.stack[n - 1] as u8,
                                });
                            }
                            self.stack.clear();
                        }
                        7 => {
                            // sbw: sbx sby wx wy
                            if self.stack.len() >= 4 {
                                self.x = self.stack[0];
                                self.y = self.stack[1];
                                self.glyph_width = Some(self.stack[2]);
                            }
                            self.stack.clear();
                        }
                        12 => {
                            // div
                            if let (Some(bv), Some(av)) = (self.stack.pop(), self.stack.pop()) {
                                self.stack.push(if bv != 0.0 { av / bv } else { 0.0 });
                            }
                        }
                        16 => {
                            // callothersubr: arg1..argN n othersubr#
                            if self.stack.len() >= 2 {
                                let othersubr = self.stack.pop().unwrap_or(0.0) as i32;
                                let n_args = (self.stack.pop().unwrap_or(0.0) as usize)
                                    .min(self.stack.len());
                                let start = self.stack.len() - n_args;
                                let args: Vec<f64> = self.stack.drain(start..).collect();
                                match othersubr {
                                    1 => {
                                        self.in_flex = true;
                                        self.flex_pts.clear();
                                    }
                                    2 => {
                                        // Flex point captured by preceding rmoveto
                                    }
                                    0 => {
                                        self.in_flex = false;
                                        if self.flex_pts.len() >= 7 {
                                            let p = &self.flex_pts;
                                            self.path.cubic_to(
                                                p[1].0 * self.scale,
                                                p[1].1 * self.scale,
                                                p[2].0 * self.scale,
                                                p[2].1 * self.scale,
                                                p[3].0 * self.scale,
                                                p[3].1 * self.scale,
                                                0.008,
                                                self.limits,
                                            ).ok();
                                            self.path.cubic_to(
                                                p[4].0 * self.scale,
                                                p[4].1 * self.scale,
                                                p[5].0 * self.scale,
                                                p[5].1 * self.scale,
                                                p[6].0 * self.scale,
                                                p[6].1 * self.scale,
                                                0.008,
                                                self.limits,
                                            ).ok();
                                            self.x = p[6].0;
                                            self.y = p[6].1;
                                        }
                                        self.flex_pts.clear();
                                        // Push final x, y onto ps_stack in reverse for subsequent pops
                                        if args.len() >= 3 {
                                            self.ps_stack.push(args[2]);
                                            self.ps_stack.push(args[1]);
                                        }
                                    }
                                    3 => {
                                        // Hint replacement: push 3
                                        self.ps_stack.push(3.0);
                                    }
                                    _ => {
                                        for v in args.into_iter().rev() {
                                            self.ps_stack.push(v);
                                        }
                                    }
                                }
                            }
                        }
                        17 => {
                            // pop
                            let v = self.ps_stack.pop().unwrap_or(0.0);
                            self.stack.push(v);
                        }
                        33 => {
                            // setcurrentpoint
                            if self.stack.len() >= 2 {
                                self.x = self.stack[self.stack.len() - 2];
                                self.y = self.stack[self.stack.len() - 1];
                            }
                            self.stack.clear();
                        }
                        _ => {}
                    }
                }
                13 => {
                    // hsbw (sbx, wx)
                    if self.stack.len() >= 2 {
                        self.x = self.stack[0];
                        self.y = 0.0;
                        self.glyph_width = Some(self.stack[1]);
                    } else if !self.stack.is_empty() {
                        self.x = self.stack[0];
                        self.y = 0.0;
                    }
                    self.stack.clear();
                    i += 1;
                }
                14 => {
                    self.path.close();
                    return Some(());
                }
                21 => {
                    if self.stack.len() >= 2 {
                        self.rmove(self.stack[0], self.stack[1]);
                    }
                    self.stack.clear();
                    i += 1;
                }
                22 => {
                    if let Some(&dx) = self.stack.first() {
                        self.rmove(dx, 0.0);
                    }
                    self.stack.clear();
                    i += 1;
                }
                30 => {
                    // vhcurveto: dy1 dx2 dy2 dx3
                    if self.stack.len() >= 4 {
                        self.rcurve(0.0, self.stack[0], self.stack[1], self.stack[2], self.stack[3], 0.0);
                    }
                    self.stack.clear();
                    i += 1;
                }
                31 => {
                    // hvcurveto: dx1 dx2 dy2 dy3
                    if self.stack.len() >= 4 {
                        self.rcurve(self.stack[0], 0.0, self.stack[1], self.stack[2], 0.0, self.stack[3]);
                    }
                    self.stack.clear();
                    i += 1;
                }
                32..=246 => {
                    self.stack.push((b as i32 - 139) as f64);
                    i += 1;
                }
                247..=250 => {
                    if i + 2 > cs.len() {
                        break;
                    }
                    let v = (b as i32 - 247) * 256 + cs[i + 1] as i32 + 108;
                    self.stack.push(v as f64);
                    i += 2;
                }
                251..=254 => {
                    if i + 2 > cs.len() {
                        break;
                    }
                    let v = -((b as i32 - 251) * 256) - cs[i + 1] as i32 - 108;
                    self.stack.push(v as f64);
                    i += 2;
                }
                255 => {
                    if i + 5 > cs.len() {
                        break;
                    }
                    let v = i32::from_be_bytes([cs[i + 1], cs[i + 2], cs[i + 3], cs[i + 4]]) as f64;
                    self.stack.push(v);
                    i += 5;
                }
                _ => i += 1,
            }
        }
        Some(())
    }
}

fn subr_bias(count: usize) -> isize {
    if count < 1240 {
        107
    } else if count < 33900 {
        1131
    } else {
        32768
    }
}

/// Unwrap PFB (Printer Font Binary) packets (`0x80 0x01`/`0x02`/`0x03`) into flat Type 1 bytes.
fn unwrap_pfb(data: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    if data.len() < 6 || data[0] != 0x80 || data[1] != 0x01 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0usize;
    let mut len1 = 0usize;
    let mut len2 = 0usize;
    while pos + 2 <= data.len() && data[pos] == 0x80 {
        let seg_type = data[pos + 1];
        if seg_type == 0x03 {
            break;
        }
        if pos + 6 > data.len() {
            break;
        }
        let seg_len = u32::from_le_bytes([
            data[pos + 2],
            data[pos + 3],
            data[pos + 4],
            data[pos + 5],
        ]) as usize;
        pos += 6;
        let end = pos.saturating_add(seg_len).min(data.len());
        let chunk = &data[pos..end];
        if seg_type == 0x01 && len2 == 0 {
            len1 += chunk.len();
        } else if seg_type == 0x02 {
            len2 += chunk.len();
        }
        out.extend_from_slice(chunk);
        pos = end;
    }
    (!out.is_empty()).then_some((out, len1, len2))
}

/// Decrypt and parse a Type 1 (`FontFile`) font program with `eexec` decryption.
pub fn parse_type1(data: &[u8], len1: usize, len2: usize, limits: &Limits) -> Option<CffOrType1Font> {
    let pfb_unwrapped = unwrap_pfb(data);
    let (data, len1, len2) = match pfb_unwrapped {
        Some((ref buf, l1, l2)) => (buf.as_slice(), l1, l2),
        None => (data, len1, len2),
    };
    // Prefer explicit `eexec` marker over Length1, since some encoders miscount Length1.
    let eexec_start = find_subslice(data, b"eexec")
        .map(|p| p + 5)
        .or_else(|| (len1 > 0 && len1 < data.len()).then_some(len1))?;
    let header = &data[..eexec_start.min(data.len())];
    let font_mat = parse_type1_font_matrix(header).unwrap_or([0.001, 0.0, 0.0, 0.001, 0.0, 0.0]);
    let scale = font_mat[0].abs().max(1e-9);
    let needs_mat_xform = font_mat[1].abs() > 1e-9
        || font_mat[2].abs() > 1e-9
        || (font_mat[0] - font_mat[3]).abs() > 1e-9
        || font_mat[4].abs() > 1e-9
        || font_mat[5].abs() > 1e-9;
    let extra_mat = [
        font_mat[0] / scale,
        font_mat[1] / scale,
        font_mat[2] / scale,
        font_mat[3] / scale,
        font_mat[4],
        font_mat[5],
    ];
    let builtin_encoding = parse_type1_encoding(header);

    let eexec_end = if len2 > 0 && eexec_start + len2 <= data.len() {
        eexec_start + len2
    } else {
        data.len()
    };
    let mut enc = &data[eexec_start..eexec_end];
    while !enc.is_empty() && matches!(enc[0], b' ' | b'\t' | b'\r' | b'\n') {
        enc = &enc[1..];
    }

    // Detect ASCII-hex vs binary eexec.
    let raw_enc: Vec<u8> = if enc.len() >= 8 && enc[..8].iter().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(enc.len() / 2);
        let mut hi: Option<u8> = None;
        for &b in enc {
            if let Some(v) = crate::lexer::hex_val(b) {
                if let Some(h) = hi.take() {
                    out.push((h << 4) | v);
                } else {
                    hi = Some(v);
                }
            }
        }
        out
    } else {
        enc.to_vec()
    };

    let dec = decrypt_type1(&raw_enc, 55665);
    if dec.len() <= 4 {
        return None;
    }
    let body = &dec[4..]; // skip 4 random eexec prefix bytes

    let len_iv = find_int_after(body, b"/lenIV").unwrap_or(4).max(0) as usize;

    // Extract /Subrs if present (stop before /CharStrings, duplicate /Subrs, or `noaccess`).
    let mut subrs_owned: Vec<Vec<u8>> = Vec::new();
    if let Some(sp) = find_subslice(body, b"/Subrs") {
        let rest = &body[sp..];
        let after_hdr = 6.min(rest.len());
        let mut sub_end = rest.len();
        if let Some(pos) = find_subslice(&rest[after_hdr..], b"/CharStrings") {
            sub_end = sub_end.min(after_hdr + pos);
        }
        if let Some(pos) = find_subslice(&rest[after_hdr..], b"/Subrs") {
            sub_end = sub_end.min(after_hdr + pos);
        }
        if let Some(pos) = find_subslice(&rest[after_hdr..], b"noaccess") {
            sub_end = sub_end.min(after_hdr + pos);
        }
        let slice = &rest[..sub_end];
        let count = find_int_after(slice, b"/Subrs").unwrap_or(0).clamp(0, 4096) as usize;
        subrs_owned.resize(count, Vec::new());
        let mut p = 0;
        while let Some(dup) = find_subslice(&slice[p..], b"dup ") {
            let start = p + dup + 4;
            if start >= slice.len() {
                break;
            }
            if let Some((idx, n_bytes, bin_start)) = parse_rd_entry(&slice[start..]) {
                let abs = start + bin_start;
                if idx < subrs_owned.len() && abs + n_bytes <= slice.len() {
                    let dec_cs = decrypt_type1(&slice[abs..abs + n_bytes], 4330);
                    if len_iv <= dec_cs.len() {
                        subrs_owned[idx] = dec_cs[len_iv..].to_vec();
                    }
                    p = abs + n_bytes;
                    continue;
                }
            }
            p = start;
        }
    }
    let subr_refs: Vec<&[u8]> = subrs_owned.iter().map(|v| v.as_slice()).collect();

    // Extract /CharStrings dictionary entries: `/name <len> RD <bytes>`
    let cs_pos = find_subslice(body, b"/CharStrings")?;
    let cs_slice = &body[cs_pos..];
    let mut font = CffOrType1Font {
        builtin_encoding,
        scale,
        ..Default::default()
    };
    let mut seac_fixups: Vec<(String, SeacReq)> = Vec::new();

    let mut i = 0;
    while i < cs_slice.len() {
        if cs_slice[i] == b'/' {
            let name_start = i + 1;
            let mut j = name_start;
            while j < cs_slice.len() && !matches!(cs_slice[j], b' ' | b'\t' | b'\r' | b'\n' | b'/') {
                j += 1;
            }
            let name = String::from_utf8_lossy(&cs_slice[name_start..j]).into_owned();
            if name != "CharStrings" && name != "Subrs" {
                let rest = &cs_slice[j..];
                if let Some((n_bytes, bin_off)) = parse_name_rd(rest) {
                    let abs = j + bin_off;
                    if abs + n_bytes <= cs_slice.len() {
                        let dec_cs = decrypt_type1(&cs_slice[abs..abs + n_bytes], 4330);
                        if len_iv <= dec_cs.len() {
                            let mut runner = CharStringRunner {
                                path: Path::new(),
                                x: 0.0,
                                y: 0.0,
                                scale: font.scale,
                                stack: Vec::with_capacity(32),
                                ps_stack: Vec::with_capacity(8),
                                transient: [0.0; 32],
                                flex_pts: Vec::new(),
                                in_flex: false,
                                n_stems: 0,
                                has_width: false,
                                glyph_width: None,
                                ops: 0,
                                seac: None,
                                limits,
                                local_subrs: &subr_refs,
                                global_subrs: &[],
                            };
                            let _ = runner.exec_type1(&dec_cs[len_iv..], 0);
                            if let Some(req) = runner.seac {
                                seac_fixups.push((name.clone(), req));
                            }
                            let path = if needs_mat_xform {
                                runner.path.transform(extra_mat)
                            } else {
                                runner.path
                            };
                            if let Some(cid) = parse_cid_glyph_name(&name) {
                                font.glyphs_by_cid.insert(cid, path.clone());
                            }
                            if let Some(wx) = runner.glyph_width {
                                font.glyph_widths_by_name
                                    .insert(name.clone(), wx * font.scale * 1000.0);
                            }
                            font.glyphs_by_gid.push(path.clone());
                            font.glyphs_by_name.insert(name, path);
                        }
                        i = abs + n_bytes;
                        continue;
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }

    for (name, req) in seac_fixups {
        if let Some(comp) = build_seac_path(&font.glyphs_by_name, req, font.scale) {
            font.glyphs_by_name.insert(name, comp);
        }
    }

    (!font.glyphs_by_name.is_empty()).then_some(font)
}

fn parse_cid_glyph_name(name: &str) -> Option<u16> {
    let rest = name
        .strip_prefix("cid")
        .or_else(|| name.strip_prefix("gid"))
        .or_else(|| name.strip_prefix('g'))
        .or_else(|| name.strip_prefix('C'))?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        rest.parse::<u16>().ok()
    } else {
        None
    }
}

fn parse_type1_font_matrix(header: &[u8]) -> Option<[f64; 6]> {
    let pos = find_subslice(header, b"/FontMatrix")?;
    let rest = &header[pos + 11..];
    let lb = rest.iter().position(|&b| b == b'[' || b == b'{')?;
    let rb = rest[lb + 1..].iter().position(|&b| b == b']' || b == b'}')?;
    let inside = std::str::from_utf8(&rest[lb + 1..lb + 1 + rb]).ok()?;
    let nums: Vec<f64> = inside
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() >= 6 && nums[0].abs() > 1e-9 && nums.iter().all(|v| v.is_finite()) {
        Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]])
    } else if let Some(&sx) = nums.first() {
        (sx.abs() > 1e-9 && sx.is_finite()).then_some([sx, 0.0, 0.0, sx, 0.0, 0.0])
    } else {
        None
    }
}

fn parse_type1_encoding(header: &[u8]) -> HashMap<u8, String> {
    let mut map = HashMap::new();
    let Some(pos) = find_subslice(header, b"/Encoding") else {
        return map;
    };
    let rest = &header[pos + 9..];
    let text = String::from_utf8_lossy(&rest[..rest.len().min(32 * 1024)]);
    if text.contains("StandardEncoding") {
        for (code, name) in crate::font::standard_encoding_names() {
            map.insert(code, name.to_string());
        }
        return map;
    }
    let mut toks = text.split_whitespace();
    while let Some(tok) = toks.next() {
        if tok == "dup" {
            if let (Some(code_s), Some(name_s), Some(put_s)) =
                (toks.next(), toks.next(), toks.next())
            {
                if put_s == "put" && name_s.starts_with('/') {
                    if let Ok(code) = code_s.parse::<u16>() {
                        if code < 256 {
                            map.insert(code as u8, name_s[1..].to_string());
                        }
                    }
                }
            }
        } else if tok == "readonly" || tok == "def" {
            if !map.is_empty() {
                break;
            }
        }
    }
    map
}

fn decrypt_type1(data: &[u8], mut r: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for &cipher in data {
        let plain = cipher ^ ((r >> 8) as u8);
        r = (cipher as u16).wrapping_add(r).wrapping_mul(52845).wrapping_add(22719);
        out.push(plain);
    }
    out
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn find_int_after(hay: &[u8], key: &[u8]) -> Option<i32> {
    let pos = find_subslice(hay, key)? + key.len();
    let rest = &hay[pos..];
    let mut i = 0;
    while i < rest.len() && rest[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    if i < rest.len() && rest[i] == b'-' {
        i += 1;
    }
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    std::str::from_utf8(&rest[start..i]).ok()?.parse().ok()
}

fn parse_rd_entry(s: &[u8]) -> Option<(usize, usize, usize)> {
    let mut i = 0;
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    let a0 = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    let idx: usize = std::str::from_utf8(&s[a0..i]).ok()?.parse().ok()?;
    let (n_bytes, off) = parse_name_rd(&s[i..])?;
    Some((idx, n_bytes, i + off))
}

fn parse_name_rd(s: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < s.len() && s[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let n_bytes: usize = std::str::from_utf8(&s[start..i]).ok()?.parse().ok()?;
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    let kw_start = i;
    while i < s.len() && !s[i].is_ascii_whitespace() {
        i += 1;
    }
    let kw = &s[kw_start..i];
    if kw != b"RD" && kw != b"-|" {
        return None;
    }
    if i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    Some((n_bytes, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cid_keyed_cff_does_not_treat_an_unmapped_cid_as_a_gid() {
        let mut glyph = Path::new();
        glyph.move_to(0.0, 0.0);
        let _ = glyph.line_to(1.0, 1.0, &Limits::default());
        let font = CffOrType1Font {
            is_cid: true,
            glyphs_by_cid: HashMap::from([(0, Path::new()), (300, glyph.clone())]),
            glyphs_by_gid: vec![Path::new(), glyph],
            ..Default::default()
        };
        assert!(!font.outline_cid(300).unwrap().is_empty());
        assert!(font.outline_cid(1).unwrap().is_empty());
    }

    #[test]
    fn type2_arithmetic_preserves_earlier_path_operands() {
        let limits = Limits::default();
        let mut runner = CharStringRunner {
            path: Path::new(),
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            stack: Vec::new(),
            ps_stack: Vec::new(),
            transient: [0.0; 32],
            flex_pts: Vec::new(),
            in_flex: false,
            n_stems: 0,
            has_width: false,
            glyph_width: None,
            ops: 0,
            seac: None,
            limits: &limits,
            local_subrs: &[],
            global_subrs: &[],
        };
        let cs = [
            139, 139, 21, // 0 0 rmoveto
            153, 143, 12, 11, 160, 142, 12, 12, 5, // (14 - 4) (21 / 3) rlineto
            142, 12, 14, 141, 5, // -3 2 rlineto
            14,
        ];
        assert_eq!(runner.exec_type2(&cs, 0), Some(()));
        assert_eq!((runner.x, runner.y), (7.0, 9.0));
        assert!(runner.path.total_points() >= 3);
        assert!(runner.exec_type2(&[140, 139, 12, 12], 0).is_none());
    }

    #[test]
    fn type2_storage_and_stack_operators() {
        let limits = Limits::default();
        let mut runner = CharStringRunner {
            path: Path::new(),
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            stack: Vec::new(),
            ps_stack: Vec::new(),
            transient: [0.0; 32],
            flex_pts: Vec::new(),
            in_flex: false,
            n_stems: 0,
            has_width: false,
            glyph_width: None,
            ops: 0,
            seac: None,
            limits: &limits,
            local_subrs: &[],
            global_subrs: &[],
        };
        let cs = [
            139, 139, 21, // 0 0 rmoveto
            144, 139, 12, 20, // 5 0 put
            139, 12, 21, 141, 12, 24, // 0 get 2 mul -> 10
            140, 141, 142, 142, 140, 12, 30, // 1 2 3  3 1 roll -> 10 3 1 2
            12, 18, 12, 18, 12, 28, // drop drop exch -> 3 10
            140, 12, 29, 140, 12, 22, // 1 index 1 ifelse -> 10
            135, 12, 9, 5, // -4 abs rlineto
            14,
        ];
        assert_eq!(runner.exec_type2(&cs, 0), Some(()));
        assert_eq!((runner.x, runner.y), (10.0, 4.0));
    }
}
