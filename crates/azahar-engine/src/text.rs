//! Pure-Rust PDF page text and glyph geometry extraction for search (`Ctrl+F`)
//! and interactive text selection / copy (`Ctrl+C`).
//!
//! Coordinates are normalized to `[0.0, 1.0] x [0.0, 1.0]` in unrotated rendered
//! page space (top-left origin, matching `Document::render_page_fit` at `extra_rotate_deg = 0`).

/// A single extracted character (or ligature) with its normalized page bounding box.
#[derive(Debug, Clone)]
pub struct TextGlyph {
    pub ch: String,
    /// Normalized `[x0, y0, x1, y1]` in `[0.0, 1.0]` (top-left origin).
    pub rect: [f32; 4],
    /// Start byte offset of `ch` within `PageText::text`.
    pub byte_start: usize,
    /// End byte offset (exclusive) of `ch` within `PageText::text`.
    pub byte_end: usize,
}

/// A search match within a page, with merged per-line highlight rectangles.
#[derive(Debug, Clone)]
pub struct TextMatch {
    pub byte_start: usize,
    pub byte_end: usize,
    /// Merged highlight rectangles in normalized `[0.0, 1.0]` page coordinates.
    pub rects: Vec<[f32; 4]>,
}

/// Options controlling how `PageText::find_matches_with` compares text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    /// Only match when the hit is not adjacent to other letters, digits, or `_`.
    pub whole_word: bool,
    /// Treat accented Latin letters as their base letter (`á` matches `a`).
    pub ignore_accents: bool,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

const ACCENT_FOLDS: &[(&str, char)] = &[
    ("ÀÁÂÃÄÅĀĂĄǍ", 'A'),
    ("àáâãäåāăąǎ", 'a'),
    ("ÇĆĈĊČ", 'C'),
    ("çćĉċč", 'c'),
    ("ĎĐ", 'D'),
    ("ďđ", 'd'),
    ("ÈÉÊËĒĔĖĘĚ", 'E'),
    ("èéêëēĕėęě", 'e'),
    ("ĜĞĠĢ", 'G'),
    ("ĝğġģ", 'g'),
    ("ĤĦ", 'H'),
    ("ĥħ", 'h'),
    ("ÌÍÎÏĨĪĬĮİǏ", 'I'),
    ("ìíîïĩīĭįıǐ", 'i'),
    ("Ĵ", 'J'),
    ("ĵ", 'j'),
    ("Ķ", 'K'),
    ("ķ", 'k'),
    ("ĹĻĽĿŁ", 'L'),
    ("ĺļľŀł", 'l'),
    ("ÑŃŅŇ", 'N'),
    ("ñńņň", 'n'),
    ("ÒÓÔÕÖØŌŎŐǑ", 'O'),
    ("òóôõöøōŏőǒ", 'o'),
    ("ŔŖŘ", 'R'),
    ("ŕŗř", 'r'),
    ("ŚŜŞŠȘ", 'S'),
    ("śŝşšș", 's'),
    ("ŢŤŦȚ", 'T'),
    ("ţťŧț", 't'),
    ("ÙÚÛÜŨŪŬŮŰŲǓ", 'U'),
    ("ùúûüũūŭůűųǔ", 'u'),
    ("Ŵ", 'W'),
    ("ŵ", 'w'),
    ("ÝŶŸ", 'Y'),
    ("ýÿŷ", 'y'),
    ("ŹŻŽ", 'Z'),
    ("źżž", 'z'),
];

fn strip_accent(c: char) -> Option<char> {
    if c.is_ascii() {
        return Some(c);
    }
    // Combining diacritical marks (decomposed accents) disappear entirely.
    if ('\u{0300}'..='\u{036F}').contains(&c) {
        return None;
    }
    Some(
        ACCENT_FOLDS
            .iter()
            .find(|(set, _)| set.contains(c))
            .map_or(c, |&(_, base)| base),
    )
}

/// Emit the search-normalized form of `c` (zero or more chars) according to `opts`.
fn fold_char(c: char, opts: SearchOptions, mut emit: impl FnMut(char)) {
    let c = if opts.ignore_accents {
        match strip_accent(c) {
            Some(b) => b,
            None => return,
        }
    } else {
        c
    };
    if opts.case_sensitive {
        emit(c);
    } else {
        for lc in c.to_lowercase() {
            emit(lc);
        }
    }
}

/// Extracted reading-order Unicode text and character bounding boxes for a single PDF page.
#[derive(Debug, Clone, Default)]
pub struct PageText {
    pub text: String,
    pub glyphs: Vec<TextGlyph>,
}

impl PageText {
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// Find all non-overlapping matches of `query` on this page.
    pub fn find_matches(&self, query: &str, case_sensitive: bool) -> Vec<TextMatch> {
        self.find_matches_with(
            query,
            SearchOptions {
                case_sensitive,
                ..SearchOptions::default()
            },
        )
    }

    /// Find all non-overlapping matches of `query` on this page using `opts`.
    pub fn find_matches_with(&self, query: &str, opts: SearchOptions) -> Vec<TextMatch> {
        let q = query.trim();
        if q.is_empty() || self.text.is_empty() || self.glyphs.is_empty() {
            return Vec::new();
        }
        let mut needle = String::with_capacity(q.len());
        for ch in q.chars() {
            fold_char(ch, opts, |c| needle.push(c));
        }
        if needle.is_empty() {
            return Vec::new();
        }

        // Folded haystack plus, for every folded byte, the original char's byte span.
        let mut hay = String::with_capacity(self.text.len());
        let mut orig_start_for_byte: Vec<usize> = Vec::with_capacity(self.text.len());
        let mut orig_end_for_byte: Vec<usize> = Vec::with_capacity(self.text.len());
        for (orig_b, ch) in self.text.char_indices() {
            let orig_e = orig_b + ch.len_utf8();
            fold_char(ch, opts, |c| {
                hay.push(c);
                for _ in 0..c.len_utf8() {
                    orig_start_for_byte.push(orig_b);
                    orig_end_for_byte.push(orig_e);
                }
            });
        }

        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut offset = 0;
        while let Some(pos) = hay[offset..].find(&needle) {
            let s = offset + pos;
            let e = s + needle.len();
            let bs = orig_start_for_byte[s];
            let be = orig_end_for_byte[e - 1];
            if opts.whole_word && !self.is_whole_word(bs, be) {
                offset = s + hay[s..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            if bs < be {
                ranges.push((bs, be));
            }
            offset = e;
        }

        let mut matches = Vec::with_capacity(ranges.len());
        for (bs, be) in ranges {
            let rects = self.rects_for_byte_range(bs, be);
            if !rects.is_empty() {
                matches.push(TextMatch {
                    byte_start: bs,
                    byte_end: be,
                    rects,
                });
            }
        }
        matches
    }

    fn is_whole_word(&self, bs: usize, be: usize) -> bool {
        let before = self.text[..bs].chars().next_back();
        let after = self.text[be..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    }

    /// Compute merged highlight boxes and extracted text for a drag selection between two
    /// normalized page points `a` and `b` (`[x, y]` in `[0.0, 1.0]`).
    pub fn selection_between(&self, a: [f32; 2], b: [f32; 2]) -> Option<(Vec<[f32; 4]>, String)> {
        if self.glyphs.is_empty() {
            return None;
        }
        let ia = self.nearest_glyph(a)?;
        let ib = self.nearest_glyph(b)?;
        let (lo, hi) = if ia <= ib { (ia, ib) } else { (ib, ia) };
        let slice = &self.glyphs[lo..=hi];
        let bs = slice.first()?.byte_start;
        let be = slice.last()?.byte_end;
        let selected = self.text.get(bs..be)?.trim_matches('\0').to_string();
        if selected.is_empty() {
            return None;
        }
        let rects = merge_glyph_rects(slice);
        Some((rects, selected))
    }

    /// Select the word under normalized page point `pt` (for double-click selection).
    pub fn word_at(&self, pt: [f32; 2]) -> Option<(Vec<[f32; 4]>, String)> {
        if self.glyphs.is_empty() {
            return None;
        }
        let center = self.nearest_glyph(pt)?;
        let g = &self.glyphs[center];
        let pad = 0.025;
        if pt[0] < g.rect[0] - pad
            || pt[0] > g.rect[2] + pad
            || pt[1] < g.rect[1] - pad
            || pt[1] > g.rect[3] + pad
        {
            return None;
        }
        let is_word_glyph = |idx: usize| -> bool {
            self.glyphs[idx]
                .ch
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '\'')
        };
        if !is_word_glyph(center) {
            let text = g.ch.clone();
            return Some((vec![g.rect], text));
        }
        let mut lo = center;
        while lo > 0 && is_word_glyph(lo - 1) {
            // Stop at inferred space/newline between glyphs
            let gap = &self.text[self.glyphs[lo - 1].byte_end..self.glyphs[lo].byte_start];
            if !gap.is_empty() {
                break;
            }
            lo -= 1;
        }
        let mut hi = center;
        while hi + 1 < self.glyphs.len() && is_word_glyph(hi + 1) {
            let gap = &self.text[self.glyphs[hi].byte_end..self.glyphs[hi + 1].byte_start];
            if !gap.is_empty() {
                break;
            }
            hi += 1;
        }
        let slice = &self.glyphs[lo..=hi];
        let bs = slice.first()?.byte_start;
        let be = slice.last()?.byte_end;
        let selected = self.text.get(bs..be)?.to_string();
        Some((merge_glyph_rects(slice), selected))
    }

    fn rects_for_byte_range(&self, byte_start: usize, byte_end: usize) -> Vec<[f32; 4]> {
        // Binary search for the first glyph whose `byte_end > byte_start`.
        let start_idx = self.glyphs.partition_point(|g| g.byte_end <= byte_start);
        let mut end_idx = start_idx;
        while end_idx < self.glyphs.len() && self.glyphs[end_idx].byte_start < byte_end {
            end_idx += 1;
        }
        if start_idx >= end_idx {
            return Vec::new();
        }
        merge_glyph_rects(&self.glyphs[start_idx..end_idx])
    }

    fn nearest_glyph(&self, pt: [f32; 2]) -> Option<usize> {
        let mut best_idx = None;
        let mut best_score = f32::INFINITY;
        for (i, g) in self.glyphs.iter().enumerate() {
            let dx = if pt[0] < g.rect[0] {
                g.rect[0] - pt[0]
            } else if pt[0] > g.rect[2] {
                pt[0] - g.rect[2]
            } else {
                0.0
            };
            let dy = if pt[1] < g.rect[1] {
                g.rect[1] - pt[1]
            } else if pt[1] > g.rect[3] {
                pt[1] - g.rect[3]
            } else {
                0.0
            };
            // Weight vertical distance higher so horizontal drag stays locked to the cursor's line.
            let score = dx * dx + (dy * 4.5) * (dy * 4.5);
            if score < best_score {
                best_score = score;
                best_idx = Some(i);
            }
        }
        best_idx
    }
}

/// Merge contiguous glyph boxes on the same text line into smooth highlight rectangles.
pub fn merge_glyph_rects(glyphs: &[TextGlyph]) -> Vec<[f32; 4]> {
    let mut out: Vec<[f32; 4]> = Vec::new();
    for g in glyphs {
        let r = g.rect;
        if let Some(last) = out.last_mut() {
            let lh = (last[3] - last[1]).max(0.004);
            let rh = (r[3] - r[1]).max(0.004);
            let max_h = lh.max(rh);
            let last_cy = (last[1] + last[3]) * 0.5;
            let r_cy = (r[1] + r[3]) * 0.5;
            let same_line = (last_cy - r_cy).abs() <= max_h * 0.6;
            let close_x = r[0] >= last[0] - max_h * 0.5 && r[0] <= last[2] + max_h * 1.4;
            if same_line && close_x {
                last[0] = last[0].min(r[0]);
                last[1] = last[1].min(r[1]);
                last[2] = last[2].max(r[2]);
                last[3] = last[3].max(r[3]);
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// Streaming collector used by the PDF interpreter in text-extraction mode.
pub(crate) struct TextCollector {
    inv_w: f64,
    inv_h: f64,
    text: String,
    glyphs: Vec<TextGlyph>,
    last_baseline_y: Option<f64>,
    last_end_x: f64,
    last_font_h: f64,
    max_glyphs: usize,
}

impl TextCollector {
    pub(crate) fn new(page_w_pt: f64, page_h_pt: f64) -> Self {
        Self {
            inv_w: 1.0 / page_w_pt.max(1e-6),
            inv_h: 1.0 / page_h_pt.max(1e-6),
            text: String::new(),
            glyphs: Vec::new(),
            last_baseline_y: None,
            last_end_x: 0.0,
            last_font_h: 0.0,
            max_glyphs: 120_000,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_char(
        &mut self,
        ch: char,
        x0_pt: f64,
        y0_pt: f64,
        x1_pt: f64,
        y1_pt: f64,
        baseline_y_pt: f64,
        start_x_pt: f64,
        end_x_pt: f64,
        font_h_pt: f64,
    ) {
        if self.glyphs.len() >= self.max_glyphs || ch == '\0' {
            return;
        }
        if !x0_pt.is_finite() || !y0_pt.is_finite() || !x1_pt.is_finite() || !y1_pt.is_finite() {
            return;
        }

        let fh = font_h_pt.abs().max(2.0);
        if let Some(prev_y) = self.last_baseline_y {
            let ref_h = fh.max(self.last_font_h).max(2.0);
            let dy = (baseline_y_pt - prev_y).abs();
            if dy > ref_h * 0.48 {
                if !self.text.is_empty() && !self.text.ends_with('\n') {
                    self.text.push('\n');
                }
            } else {
                let dx = start_x_pt - self.last_end_x;
                if dx > ref_h * 0.22
                    && !ch.is_whitespace()
                    && !self.text.is_empty()
                    && !self.text.ends_with(|c: char| c.is_whitespace())
                {
                    self.text.push(' ');
                }
            }
        }
        self.last_baseline_y = Some(baseline_y_pt);
        self.last_end_x = end_x_pt;
        self.last_font_h = fh;

        let nx0 = (x0_pt.min(x1_pt) * self.inv_w).clamp(0.0, 1.0) as f32;
        let ny0 = (y0_pt.min(y1_pt) * self.inv_h).clamp(0.0, 1.0) as f32;
        let nx1 = (x0_pt.max(x1_pt) * self.inv_w).clamp(0.0, 1.0) as f32;
        let ny1 = (y0_pt.max(y1_pt) * self.inv_h).clamp(0.0, 1.0) as f32;

        if ch.is_whitespace() {
            if !self.text.is_empty() && !self.text.ends_with(|c: char| c.is_whitespace()) {
                let bs = self.text.len();
                self.text.push(' ');
                let be = self.text.len();
                self.glyphs.push(TextGlyph {
                    ch: " ".to_string(),
                    rect: [nx0, ny0, nx1, ny1],
                    byte_start: bs,
                    byte_end: be,
                });
            }
            return;
        }

        let bs = self.text.len();
        self.text.push(ch);
        let be = self.text.len();
        self.glyphs.push(TextGlyph {
            ch: ch.to_string(),
            rect: [nx0, ny0, nx1, ny1],
            byte_start: bs,
            byte_end: be,
        });
    }

    pub(crate) fn finish(self) -> PageText {
        PageText {
            text: self.text,
            glyphs: self.glyphs,
        }
    }
}

/// Transform a normalized rect `[x0, y0, x1, y1]` from unrotated page space (`extra_rot = 0`)
/// into the displayed page space after clockwise UI rotation `extra_rot_deg` (`0, 90, 180, 270`).
pub fn rotate_norm_rect(r: [f32; 4], extra_rot_deg: i32) -> [f32; 4] {
    let rot = ((extra_rot_deg % 360) + 360) % 360;
    match rot {
        90 => [1.0 - r[3], r[0], 1.0 - r[1], r[2]],
        180 => [1.0 - r[2], 1.0 - r[3], 1.0 - r[0], 1.0 - r[1]],
        270 => [r[1], 1.0 - r[2], r[3], 1.0 - r[0]],
        _ => r,
    }
}

/// Inverse-transform a normalized pointer coordinate `[x, y]` from clockwise-rotated display
/// space (`extra_rot_deg`) back into unrotated page space (`extra_rot = 0`).
pub fn unrotate_norm_point(pt: [f32; 2], extra_rot_deg: i32) -> [f32; 2] {
    let rot = ((extra_rot_deg % 360) + 360) % 360;
    match rot {
        90 => [pt[1], 1.0 - pt[0]],
        180 => [1.0 - pt[0], 1.0 - pt[1]],
        270 => [1.0 - pt[1], pt[0]],
        _ => pt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> PageText {
        let glyphs = text
            .char_indices()
            .enumerate()
            .map(|(i, (b, c))| TextGlyph {
                ch: c.to_string(),
                rect: [i as f32 * 0.01, 0.1, (i + 1) as f32 * 0.01, 0.12],
                byte_start: b,
                byte_end: b + c.len_utf8(),
            })
            .collect();
        PageText {
            text: text.to_string(),
            glyphs,
        }
    }

    fn hits<'a>(pt: &'a PageText, q: &str, opts: SearchOptions) -> Vec<&'a str> {
        pt.find_matches_with(q, opts)
            .iter()
            .map(|m| &pt.text[m.byte_start..m.byte_end])
            .collect()
    }

    #[test]
    fn whole_word_and_accent_folding() {
        let pt = page("Canción cancion CANCIONES e\u{301}xito exito");
        let plain = SearchOptions::default();
        assert_eq!(hits(&pt, "cancion", plain), ["cancion", "CANCION"]);

        let accents = SearchOptions {
            ignore_accents: true,
            ..plain
        };
        assert_eq!(hits(&pt, "cancion", accents), ["Canción", "cancion", "CANCION"]);
        assert_eq!(hits(&pt, "éxito", accents), ["e\u{301}xito", "exito"]);

        let whole = SearchOptions {
            whole_word: true,
            ignore_accents: true,
            ..plain
        };
        assert_eq!(hits(&pt, "cancion", whole), ["Canción", "cancion"]);

        let strict = SearchOptions {
            case_sensitive: true,
            whole_word: true,
            ignore_accents: false,
        };
        assert_eq!(hits(&pt, "cancion", strict), ["cancion"]);
    }
}
