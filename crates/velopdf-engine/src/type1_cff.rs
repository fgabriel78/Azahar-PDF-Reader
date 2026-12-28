//! Pure-Rust CFF (Type1C) and Type 1 (`eexec`) font outline parsers.
//!
//! Extracts glyph outlines from `/FontFile3 /Subtype /Type1C` and `/FontFile` streams
//! into `Path`, with strict recursion/operator limits for hostile PDF safety.

use std::collections::HashMap;

use crate::limits::Limits;
use crate::path::Path;

const MAX_CS_DEPTH: usize = 16;
const MAX_CS_OPS: usize = 10_000;

/// Standard CFF strings table (partial common prefix; indices >= 391 come from String INDEX).
fn std_string(sid: u16) -> Option<&'static str> {
    const TABLE: &[&str] = &[
        ".notdef", "space", "exclam", "quotedbl", "numbersign", "dollar", "percent",
        "ampersand", "quoteright", "parenleft", "parenright", "asterisk", "plus", "comma",
        "hyphen", "period", "slash", "zero", "one", "two", "three", "four", "five", "six",
        "seven", "eight", "nine", "colon", "semicolon", "less", "equal", "greater", "question",
        "at", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
        "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "bracketleft", "backslash",
        "bracketright", "asciicircum", "underscore", "quoteleft", "a", "b", "c", "d", "e", "f",
        "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w",
        "x", "y", "z",
    ];
    TABLE.get(sid as usize).copied()
}

/// Parsed bare CFF or Type 1 font holding glyph outlines indexed by glyph name and GID.
#[derive(Debug, Clone, Default)]
pub struct CffOrType1Font {
    pub glyphs_by_name: HashMap<String, Path>,
    pub glyphs_by_gid: Vec<Path>,
    pub scale: f64,
}

impl CffOrType1Font {
    pub fn outline(&self, name: Option<&str>, code: u16, limits: &Limits) -> Option<Path> {
        let _ = limits;
        if let Some(n) = name {
            if let Some(p) = self.glyphs_by_name.get(n) {
                return Some(p.clone());
            }
        }
        self.glyphs_by_gid.get(code as usize).cloned()
    }
}

/// Parse a bare CFF (`Type1C`) font program.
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
    let mut charset_off: Option<usize> = None;
    let mut charstrings_off: Option<usize> = None;
    let mut private_info: Option<(usize, usize)> = None;
    let mut matrix_scale = 0.001f64;

    parse_cff_dict(top, |op, ops| match op {
        15 => charset_off = ops.first().map(|&v| v as usize),
        17 => charstrings_off = ops.first().map(|&v| v as usize),
        18 => {
            if ops.len() >= 2 {
                private_info = Some((ops[1] as usize, ops[0] as usize));
            }
        }
        1207 => {
            // FontMatrix (12, 7)
            if let Some(&sx) = ops.first() {
                if sx.abs() > 1e-9 && sx.is_finite() {
                    matrix_scale = sx;
                }
            }
        }
        _ => {}
    });

    let cs_off = charstrings_off?;
    let (charstrings, _) = read_cff_index(data, cs_off)?;
    let n_glyphs = charstrings.len();

    let mut local_subrs: Vec<&[u8]> = Vec::new();
    if let Some((poff, psize)) = private_info {
        if poff + psize <= data.len() {
            let pdict = &data[poff..poff + psize];
            let mut subr_rel = None;
            parse_cff_dict(pdict, |op, ops| {
                if op == 19 {
                    subr_rel = ops.first().map(|&v| v as usize);
                }
            });
            if let Some(rel) = subr_rel {
                if let Some((ls, _)) = read_cff_index(data, poff.saturating_add(rel)) {
                    local_subrs = ls;
                }
            }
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

    let mut gid_to_name: Vec<String> = vec![String::new(); n_glyphs];
    if n_glyphs > 0 {
        gid_to_name[0] = ".notdef".to_string();
    }
    if let Some(off) = charset_off {
        if off > 2 && off < data.len() {
            let fmt = data[off];
            let mut p = off + 1;
            let mut gid = 1usize;
            match fmt {
                0 => {
                    while gid < n_glyphs && p + 1 < data.len() {
                        let sid = u16::from_be_bytes([data[p], data[p + 1]]);
                        gid_to_name[gid] = get_str(sid);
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
                            gid_to_name[gid] = get_str(sid.saturating_add(k as u16));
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
                            gid_to_name[gid] = get_str(sid.saturating_add(k as u16));
                            gid += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut font = CffOrType1Font {
        scale: matrix_scale,
        ..Default::default()
    };
    for (gid, cs) in charstrings.iter().enumerate() {
        let mut runner = CharStringRunner {
            path: Path::new(),
            x: 0.0,
            y: 0.0,
            scale: matrix_scale,
            stack: Vec::with_capacity(48),
            n_stems: 0,
            ops: 0,
            limits,
            local_subrs: &local_subrs,
            global_subrs: &gsubrs,
        };
        let _ = runner.exec_type2(cs, 0);
        if gid < gid_to_name.len() && !gid_to_name[gid].is_empty() {
            font.glyphs_by_name
                .insert(gid_to_name[gid].clone(), runner.path.clone());
        }
        font.glyphs_by_gid.push(runner.path);
    }
    Some(font)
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
                // Real number nibbles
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
    n_stems: usize,
    ops: usize,
    limits: &'a Limits,
    local_subrs: &'a [&'a [u8]],
    global_subrs: &'a [&'a [u8]],
}

impl<'a> CharStringRunner<'a> {
    fn rmove(&mut self, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
        self.path.move_to(self.x * self.scale, self.y * self.scale);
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
            0.008,
            self.limits,
        );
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
                    self.n_stems += self.stack.len() / 2;
                    self.stack.clear();
                    i += 1;
                }
                19 | 20 => {
                    // hintmask / cntrmask
                    self.n_stems += self.stack.len() / 2;
                    self.stack.clear();
                    i += 1 + (self.n_stems + 7) / 8;
                }
                4 => {
                    // vmoveto
                    let n = self.stack.len();
                    let dy = self.stack.get(n.saturating_sub(1)).copied().unwrap_or(0.0);
                    self.rmove(0.0, dy);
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
                6 => {
                    // hlineto
                    let mut horiz = true;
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
                7 => {
                    // vlineto
                    let mut horiz = false;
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
                    // callsubr
                    if let Some(idx) = self.stack.pop() {
                        let bias = subr_bias(self.local_subrs.len());
                        let real = idx as isize + bias;
                        if real >= 0 && (real as usize) < self.local_subrs.len() {
                            self.exec_type2(self.local_subrs[real as usize], depth + 1);
                        }
                    }
                    i += 1;
                }
                11 => return Some(()), // return
                14 => {
                    self.path.close();
                    return Some(()); // endchar
                }
                21 => {
                    // rmoveto
                    let n = self.stack.len();
                    if n >= 2 {
                        self.rmove(self.stack[n - 2], self.stack[n - 1]);
                    }
                    self.stack.clear();
                    i += 1;
                }
                22 => {
                    // hmoveto
                    let n = self.stack.len();
                    let dx = self.stack.get(n.saturating_sub(1)).copied().unwrap_or(0.0);
                    self.rmove(dx, 0.0);
                    self.stack.clear();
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
                    // callgsubr
                    if let Some(idx) = self.stack.pop() {
                        let bias = subr_bias(self.global_subrs.len());
                        let real = idx as isize + bias;
                        if real >= 0 && (real as usize) < self.global_subrs.len() {
                            self.exec_type2(self.global_subrs[real as usize], depth + 1);
                        }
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
                    // 16.16 fixed point
                    if i + 5 > cs.len() {
                        break;
                    }
                    let raw = i32::from_be_bytes([cs[i + 1], cs[i + 2], cs[i + 3], cs[i + 4]]);
                    self.stack.push(raw as f64 / 65536.0);
                    i += 5;
                }
                12 => {
                    i += 2;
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
                    let dy = self.stack.last().copied().unwrap_or(0.0);
                    self.rmove(0.0, dy);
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
                    let dx = self.stack.first().copied().unwrap_or(0.0);
                    self.rline(dx, 0.0);
                    self.stack.clear();
                    i += 1;
                }
                7 => {
                    let dy = self.stack.first().copied().unwrap_or(0.0);
                    self.rline(0.0, dy);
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
                        7 => {
                            // sbw
                            self.stack.clear();
                        }
                        12 => {
                            // div
                            if let (Some(b_v), Some(a_v)) = (self.stack.pop(), self.stack.pop()) {
                                self.stack.push(if b_v != 0.0 { a_v / b_v } else { 0.0 });
                            }
                        }
                        _ => {}
                    }
                }
                13 => {
                    // hsbw (lsb, wx)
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
                    let dx = self.stack.first().copied().unwrap_or(0.0);
                    self.rmove(dx, 0.0);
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

/// Decrypt and parse a Type 1 (`FontFile`) font program with `eexec` decryption.
pub fn parse_type1(data: &[u8], len1: usize, len2: usize, limits: &Limits) -> Option<CffOrType1Font> {
    let eexec_start = if len1 > 0 && len1 < data.len() {
        len1
    } else {
        find_subslice(data, b"eexec").map(|p| p + 5)?
    };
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

    // Parse /lenIV (default 4)
    let len_iv = find_int_after(body, b"/lenIV").unwrap_or(4).max(0) as usize;

    // Extract /Subrs if present
    let mut subrs_owned: Vec<Vec<u8>> = Vec::new();
    if let Some(sp) = find_subslice(body, b"/Subrs") {
        let slice = &body[sp..];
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
                    if len_iv < dec_cs.len() {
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
        scale: 0.001,
        ..Default::default()
    };

    let mut i = 0;
    while i < cs_slice.len() {
        if cs_slice[i] == b'/' && cs_slice[i..].starts_with(b"/") {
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
                                n_stems: 0,
                                ops: 0,
                                limits,
                                local_subrs: &subr_refs,
                                global_subrs: &[],
                            };
                            let _ = runner.exec_type1(&dec_cs[len_iv..], 0);
                            font.glyphs_by_name.insert(name, runner.path);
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

    (!font.glyphs_by_name.is_empty()).then_some(font)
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
