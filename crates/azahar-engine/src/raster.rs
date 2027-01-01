use std::sync::Arc;

use rayon::prelude::*;

use crate::color::{blend_pixel, BlendMode};
use crate::object::{mat_invert, mat_transform_point};
use crate::path::{FillRule, Path};

/// Compact 8-bit coverage bitmap for a subpixel-quantized glyph outline.
#[derive(Debug, Clone)]
pub struct CachedGlyphMask {
    pub ox: i32,
    pub oy: i32,
    pub w: u16,
    pub h: u16,
    pub alpha: Vec<u8>,
}

impl CachedGlyphMask {
    pub fn empty() -> Self {
        Self {
            ox: 0,
            oy: 0,
            w: 0,
            h: 0,
            alpha: Vec::new(),
        }
    }

    /// Rasterize a glyph `outline` under linear transform `lin = [a, b, c, d]` at 4x4 subpixel
    /// phase `(sub_x, sub_y)` in `0..4`. Returns `None` if the glyph exceeds the cache tile size
    /// (`160x160` px or `16_384` pixels total), signaling the caller to rasterize directly.
    pub fn rasterize(outline: &Path, lin: [f64; 4], sub_x: u8, sub_y: u8) -> Option<Self> {
        let ctm = [
            lin[0],
            lin[1],
            lin[2],
            lin[3],
            (sub_x as f64 + 0.5) * 0.25,
            (sub_y as f64 + 0.5) * 0.25,
        ];
        Self::rasterize_ctm(outline, ctm)
    }

    /// Rasterize a path already in local pixel coordinates (e.g. a stroked glyph outline)
    /// into a compact 8-bit coverage mask.
    pub fn rasterize_ctm(outline: &Path, ctm: [f64; 6]) -> Option<Self> {
        Self::rasterize_ctm_rule(outline, ctm, FillRule::NonZero)
    }

    pub fn rasterize_ctm_rule(outline: &Path, ctm: [f64; 6], rule: FillRule) -> Option<Self> {
        let Some((edges, ox, oy, gw, gh)) = glyph_edges(outline, ctm) else {
            return Some(Self::empty());
        };
        if gw > 160 || gh > 160 || gw * gh > 16_384 {
            return None;
        }
        let mut alpha = vec![0u8; gw * gh];
        let mut cov = vec![0.0f32; gw];
        let mut xings = Vec::with_capacity(32);
        let order = ActiveEdges::sorted_order(&edges);
        let mut active = ActiveEdges::new(&edges, &order, 0);
        for y in 0..gh {
            cov.fill(0.0);
            rasterize_row_coverage_indexed(&edges, active.advance(y), y, 0, gw, rule, &mut cov, &mut xings);
            let row = &mut alpha[y * gw..(y + 1) * gw];
            for (dst, &c) in row.iter_mut().zip(cov.iter()) {
                if c > 0.0 {
                    *dst = (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
            }
        }
        Some(Self {
            ox,
            oy,
            w: gw as u16,
            h: gh as u16,
            alpha,
        })
    }
}

const HUGE_FILL_EDGES: usize = 262_144;
const SUB_Y_HUGE: usize = 16;

fn fill_uses_fine(n_edges: usize, rows: usize) -> bool {
    n_edges >= 2048 && rows >= 8
}

fn fill_is_big(rows: usize, cols: usize) -> bool {
    rows >= 48 && rows.saturating_mul(cols) >= 32_768
}

const fn u8_unit_table() -> [f32; 256] {
    let mut t = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = i as f32 / 255.0;
        i += 1;
    }
    t
}

/// `v as f32 / 255.0` for every byte, so hot loops avoid a float division per sample.
static U8_UNIT: [f32; 256] = u8_unit_table();

/// Coverage of a small path fill computed by [`Pixmap::prepare_small_fill`], possibly on another
/// thread, to be composited later in painting order.
pub enum PreparedFill {
    /// Nothing to paint.
    Skip,
    /// Not a small fill: paint it with [`Pixmap::fill_path_transformed`].
    Direct,
    Coverage { x_min: usize, y_min: usize, cols: usize, cov: Vec<f32> },
}

/// Device-space edges of `user_path` under `ctm` that reach the rows `clip_y0..clip_y1`, with their
/// bounding box `[min_x, min_y, max_x, max_y]`.
/// `s` over `d` with coverage `a` (0..=255), rounded; a pixel still short of `s` moves at least one
/// level, so many overlapping faint paints of one colour converge to it instead of stalling.
#[inline]
fn over_u8(s: u32, d: u8, a: u32) -> u8 {
    let v = ((s * a + d as u32 * (255 - a) + 127) / 255) as u8;
    if v != d || a == 0 {
        v
    } else if s > d as u32 {
        d + 1
    } else if s < d as u32 {
        d - 1
    } else {
        d
    }
}

#[inline]
fn over_f32(c: f32, d: u8, a: f32) -> u8 {
    let s = (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    let v = (c * 255.0 * a + d as f32 * (1.0 - a) + 0.5).clamp(0.0, 255.0) as u8;
    if v != d || a <= 0.0 {
        v
    } else if s > d {
        d + 1
    } else if s < d {
        d - 1
    } else {
        d
    }
}

fn transformed_edges(user_path: &Path, ctm: [f64; 6], clip_y0: f64, clip_y1: f64) -> (Vec<Edge>, [f64; 4]) {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut edges = Vec::with_capacity(user_path.total_points().min(8_000_000));
    for (sp_pts, _) in user_path.iter_subpaths() {
        let n = sp_pts.len();
        if n < 2 {
            continue;
        }
        let first = mat_transform_point(ctm, sp_pts[0].0, sp_pts[0].1);
        let mut prev = first;
        for i in 0..n {
            let next = if i + 1 < n {
                mat_transform_point(ctm, sp_pts[i + 1].0, sp_pts[i + 1].1)
            } else {
                first
            };
            let (mut x0, mut y0, mut x1, mut y1) = (prev.0, prev.1, next.0, next.1);
            prev = next;
            if (y1 - y0).abs() < 1e-12 {
                continue;
            }
            let dir = if y1 > y0 {
                1
            } else {
                std::mem::swap(&mut x0, &mut x1);
                std::mem::swap(&mut y0, &mut y1);
                -1
            };
            if y1 <= clip_y0 || y0 >= clip_y1 {
                continue;
            }
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
            min_y = min_y.min(y0);
            max_y = max_y.max(y1);
            edges.push(Edge {
                x0,
                y0,
                y1,
                dir,
                inv_slope: (x1 - x0) / (y1 - y0),
            });
        }
    }
    (edges, [min_x, min_y, max_x, max_y])
}

/// Edges of `outline` under `ctm`, shifted so the pixel box `(ox, oy, w, h)` they span starts at 0;
/// `None` when nothing is covered.
fn glyph_edges(outline: &Path, ctm: [f64; 6]) -> Option<(Vec<Edge>, i32, i32, usize, usize)> {
    if outline.is_empty() {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut edges = Vec::with_capacity(outline.total_points().min(4096));
    for (sp_pts, _) in outline.iter_subpaths() {
        let n = sp_pts.len();
        if n < 2 {
            continue;
        }
        let first = mat_transform_point(ctm, sp_pts[0].0, sp_pts[0].1);
        let mut prev = first;
        for i in 0..n {
            let next = if i + 1 < n {
                mat_transform_point(ctm, sp_pts[i + 1].0, sp_pts[i + 1].1)
            } else {
                first
            };
            let (mut x0, mut y0, mut x1, mut y1) = (prev.0, prev.1, next.0, next.1);
            prev = next;
            if (y1 - y0).abs() < 1e-12 {
                continue;
            }
            let dir = if y1 > y0 {
                1
            } else {
                std::mem::swap(&mut x0, &mut x1);
                std::mem::swap(&mut y0, &mut y1);
                -1
            };
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
            min_y = min_y.min(y0);
            max_y = max_y.max(y1);
            edges.push(Edge {
                x0,
                y0,
                y1,
                dir,
                inv_slope: (x1 - x0) / (y1 - y0),
            });
        }
    }
    if edges.is_empty() || !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let ox = min_x.floor() as i32;
    let oy = min_y.floor() as i32;
    let x1_i = max_x.ceil() as i32;
    let y1_i = max_y.ceil() as i32;
    let gw = (i64::from(x1_i) - i64::from(ox)).max(0) as usize;
    let gh = (i64::from(y1_i) - i64::from(oy)).max(0) as usize;
    if gw == 0 || gh == 0 {
        return None;
    }
    let ox_f = ox as f64;
    let oy_f = oy as f64;
    for e in &mut edges {
        e.x0 -= ox_f;
        e.y0 -= oy_f;
        e.y1 -= oy_f;
    }
    Some((edges, ox, oy, gw, gh))
}

/// RGBA8 straight-alpha pixmap used for rendering pages and isolated transparency groups.
#[derive(Debug, Clone)]
pub struct Pixmap {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>, // 4 bytes per pixel: R, G, B, A
}

impl Pixmap {
    pub fn new_white(width: u32, height: u32) -> Option<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        Some(Self {
            width,
            height,
            data: vec![255u8; len],
        })
    }

    pub fn new_transparent(width: u32, height: u32) -> Option<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        Some(Self {
            width,
            height,
            data: vec![0u8; len],
        })
    }

    /// Extract tightly packed RGB8 bytes (compositing any remaining alpha over white).
    pub fn to_rgb_bytes(&self) -> Vec<u8> {
        let n = (self.width as usize) * (self.height as usize);
        let mut rgb = vec![255u8; n * 3];
        let convert_chunk = |(dst, src): (&mut [u8], &[u8])| {
            for (out, px) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                let a = px[3] as u32;
                if a == 255 {
                    out[0] = px[0];
                    out[1] = px[1];
                    out[2] = px[2];
                } else if a > 0 {
                    let bg = 255 * (255 - a) + 127;
                    out[0] = ((px[0] as u32 * a + bg) / 255) as u8;
                    out[1] = ((px[1] as u32 * a + bg) / 255) as u8;
                    out[2] = ((px[2] as u32 * a + bg) / 255) as u8;
                }
            }
        };
        if n >= 32_768 {
            const CHUNK_PX: usize = 16_384;
            rgb.par_chunks_mut(CHUNK_PX * 3)
                .zip(self.data.par_chunks(CHUNK_PX * 4))
                .for_each(convert_chunk);
        } else {
            convert_chunk((&mut rgb, &self.data));
        }
        rgb
    }

    pub fn get_pixel(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [255, 255, 255, 255];
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.data[idx],
            self.data[idx + 1],
            self.data[idx + 2],
            self.data[idx + 3],
        ]
    }

    /// Zero-allocation exact 4×4 subpixel disk rasterizer for zero-length round-cap strokes
    /// (`x y m h S` / `x y m x y l S`, ISO 32000 §8.5.3.2).
    #[allow(clippy::too_many_arguments)]
    pub fn splat_round_dot(
        &mut self,
        cx: f64,
        cy: f64,
        r: f64,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        if r <= 0.0 || alpha <= 0.0 || !cx.is_finite() || !cy.is_finite() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let mut x0 = (cx - r).floor().max(0.0) as isize;
        let mut x1 = (cx + r).ceil().min(w as f64) as isize;
        let mut y0 = (cy - r).floor().max(0.0) as isize;
        let mut y1 = (cy + r).ceil().min(h as f64) as isize;
        if let Some(c) = clip {
            x0 = x0.max(c.bx0 as isize);
            x1 = x1.min(c.bx1 as isize);
            y0 = y0.max(c.by0 as isize);
            y1 = y1.min(c.by1 as isize);
        }
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let r2 = r * r;
        let r_in = (r - 0.7072).max(0.0);
        let r_in2 = r_in * r_in;
        let r_out = r + 0.7072;
        let r_out2 = r_out * r_out;
        let clip_ref = clip.map_or(ClipRef::None, |c| {
            c.clip_ref(x0 as usize, y0 as usize, x1 as usize, y1 as usize)
        });
        let fast_opaque = blend_mode == BlendMode::Normal && alpha >= 0.999;
        let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;

        for y in y0 as usize..y1 as usize {
            let row_off = y * w;
            let py_c = y as f64 + 0.5 - cy;
            let py_c2 = py_c * py_c;
            for x in x0 as usize..x1 as usize {
                let ca_u8 = clip_ref.at(row_off, x, y);
                if ca_u8 == 0 {
                    continue;
                }
                let off = (row_off + x) * 4;
                // Mathematical identity: Normal blend of [sr,sg,sb,a] over opaque [sr,sg,sb,255] is a no-op.
                if blend_mode == BlendMode::Normal
                    && self.data[off + 3] == 255
                    && self.data[off] == sr
                    && self.data[off + 1] == sg
                    && self.data[off + 2] == sb
                {
                    continue;
                }
                let px_c = x as f64 + 0.5 - cx;
                let d2 = px_c * px_c + py_c2;
                if d2 >= r_out2 {
                    continue;
                }
                let cov = if r_in > 0.0 && d2 <= r_in2 {
                    1.0f32
                } else {
                    let mut hits = 0u32;
                    let base_y = y as f64 - cy;
                    let base_x = x as f64 - cx;
                    for sy in 0..4 {
                        let dy = base_y + (sy as f64 + 0.5) * 0.25;
                        let dy2 = dy * dy;
                        for sx in 0..4 {
                            let dx = base_x + (sx as f64 + 0.5) * 0.25;
                            if dx * dx + dy2 <= r2 {
                                hits += 1;
                            }
                        }
                    }
                    if hits == 0 {
                        continue;
                    }
                    hits as f32 * (1.0 / 16.0)
                };

                if fast_opaque && cov >= 0.999 && ca_u8 == 255 {
                    self.data[off] = sr;
                    self.data[off + 1] = sg;
                    self.data[off + 2] = sb;
                    self.data[off + 3] = 255;
                    continue;
                }
                let eff_a = cov * alpha * (ca_u8 as f32 / 255.0);
                if eff_a <= 0.0005 {
                    continue;
                }
                if blend_mode == BlendMode::Normal {
                    let da = self.data[off + 3];
                    if da == 255 {
                        let a = eff_a;
                        self.data[off] = over_f32(color_rgb[0], self.data[off], a);
                        self.data[off + 1] = over_f32(color_rgb[1], self.data[off + 1], a);
                        self.data[off + 2] = over_f32(color_rgb[2], self.data[off + 2], a);
                        continue;
                    }
                }
                let bd = [
                    self.data[off] as f32 / 255.0,
                    self.data[off + 1] as f32 / 255.0,
                    self.data[off + 2] as f32 / 255.0,
                    self.data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, color_rgb, eff_a, blend_mode);
                self.data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// Zero-allocation exact analytical box-coverage rasterizer for small axis-aligned filled
    /// rectangles (e.g. AutoCAD hatch squares in `helipuerto` or 1M buildings in `abismo`).
    #[allow(clippy::too_many_arguments)]
    pub fn splat_rect(
        &mut self,
        rx0: f64,
        ry0: f64,
        rx1: f64,
        ry1: f64,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        if alpha <= 0.0 || rx1 <= rx0 || ry1 <= ry0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let mut x0 = (rx0.floor() as isize).max(0);
        let mut x1 = (rx1.ceil() as isize).min(w as isize);
        let mut y0 = (ry0.floor() as isize).max(0);
        let mut y1 = (ry1.ceil() as isize).min(h as isize);
        if let Some(c) = clip {
            x0 = x0.max(c.bx0 as isize);
            x1 = x1.min(c.bx1 as isize);
            y0 = y0.max(c.by0 as isize);
            y1 = y1.min(c.by1 as isize);
        }
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let clip_ref = clip.map_or(ClipRef::None, |c| {
            c.clip_ref(x0 as usize, y0 as usize, x1 as usize, y1 as usize)
        });
        let fast_opaque = blend_mode == BlendMode::Normal && alpha >= 0.999;
        let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sr_u32 = sr as u32;
        let sg_u32 = sg as u32;
        let sb_u32 = sb as u32;

        // Fast integer fixed-point Normal blend span path for wide axis-aligned rects/strokes
        // (e.g. `guiones` 1000-px wide dashed strokes, table rules, filled backgrounds).
        let x0_u = x0 as usize;
        let x1_u = x1 as usize;
        let y0_u = y0 as usize;
        let y1_u = y1 as usize;
        let ix0 = (rx0.ceil() as isize).clamp(x0, x1) as usize;
        let ix1 = (rx1.floor() as isize).clamp(ix0 as isize, x1) as usize;

        // Parallel fast path for large Normal-blend rectangles (e.g. full-page 4K backgrounds).
        if blend_mode == BlendMode::Normal
            && ix0 < ix1
            && (y1_u - y0_u) >= 32
            && (x1_u - x0_u).saturating_mul(y1_u - y0_u) >= 32_768
        {
            let slice = &mut self.data[y0_u * w * 4..y1_u * w * 4];
            let rgba_opaque = [sr, sg, sb, 255];
            let clip_is_none = clip_ref.is_none();
            slice
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row_data)| {
                    let y = y0_u + dy;
                    let cy0 = (y as f64).max(ry0);
                    let cy1 = (y as f64 + 1.0).min(ry1);
                    let cov_y = (cy1 - cy0) as f32;
                    if cov_y <= 0.0 {
                        return;
                    }
                    let row_off = y * w;
                    let base_a = (cov_y * alpha * 255.0 + 0.5) as u32;
                    let paint_edge = |row: &mut [u8], r_start: usize, r_end: usize| {
                        for x in r_start..r_end {
                            let ca_u8 = if clip_is_none { 255 } else { clip_ref.at(row_off, x, y) };
                            if ca_u8 == 0 {
                                continue;
                            }
                            let off = x * 4;
                            let cx0 = (x as f64).max(rx0);
                            let cx1 = (x as f64 + 1.0).min(rx1);
                            let cov = (cx1 - cx0) as f32 * cov_y;
                            let a_u32 = ((cov * alpha * ca_u8 as f32) + 0.5) as u32;
                            if a_u32 == 0 {
                                continue;
                            }
                            if a_u32 >= 255 {
                                row[off..off + 4].copy_from_slice(&rgba_opaque);
                            } else {
                                let da = row[off + 3] as u32;
                                if da == 255 {
                                    row[off] = over_u8(sr_u32, row[off], a_u32);
                                    row[off + 1] = over_u8(sg_u32, row[off + 1], a_u32);
                                    row[off + 2] = over_u8(sb_u32, row[off + 2], a_u32);
                                } else if da == 0 {
                                    row[off] = sr;
                                    row[off + 1] = sg;
                                    row[off + 2] = sb;
                                    row[off + 3] = a_u32 as u8;
                                } else {
                                    let dw = (da * (255 - a_u32) + 127) / 255;
                                    let out_a = (a_u32 + dw).max(1);
                                    let half = out_a >> 1;
                                    row[off] = ((sr_u32 * a_u32 + row[off] as u32 * dw + half) / out_a).min(255) as u8;
                                    row[off + 1] = ((sg_u32 * a_u32 + row[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                    row[off + 2] = ((sb_u32 * a_u32 + row[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                    row[off + 3] = out_a.min(255) as u8;
                                }
                            }
                        }
                    };
                    if x0_u < ix0 {
                        paint_edge(row_data, x0_u, ix0);
                    }
                    if base_a > 0 {
                        if clip_is_none && base_a >= 255 {
                            for px in row_data[ix0 * 4..ix1 * 4].chunks_exact_mut(4) {
                                px.copy_from_slice(&rgba_opaque);
                            }
                        } else if clip_is_none {
                            let inv = 255 - base_a;
                            let sr_a = sr_u32 * base_a + 127;
                            let sg_a = sg_u32 * base_a + 127;
                            let sb_a = sb_u32 * base_a + 127;
                            for px in row_data[ix0 * 4..ix1 * 4].chunks_exact_mut(4) {
                                let da = px[3] as u32;
                                if da == 255 {
                                    px[0] = ((sr_a + px[0] as u32 * inv) / 255) as u8;
                                    px[1] = ((sg_a + px[1] as u32 * inv) / 255) as u8;
                                    px[2] = ((sb_a + px[2] as u32 * inv) / 255) as u8;
                                } else if da == 0 {
                                    px[0] = sr;
                                    px[1] = sg;
                                    px[2] = sb;
                                    px[3] = base_a as u8;
                                } else {
                                    let dw = (da * inv + 127) / 255;
                                    let out_a = (base_a + dw).max(1);
                                    let half = out_a >> 1;
                                    px[0] = ((sr_u32 * base_a + px[0] as u32 * dw + half) / out_a).min(255) as u8;
                                    px[1] = ((sg_u32 * base_a + px[1] as u32 * dw + half) / out_a).min(255) as u8;
                                    px[2] = ((sb_u32 * base_a + px[2] as u32 * dw + half) / out_a).min(255) as u8;
                                    px[3] = out_a.min(255) as u8;
                                }
                            }
                        } else {
                            for x in ix0..ix1 {
                                let ca_u8 = clip_ref.at(row_off, x, y);
                                if ca_u8 == 0 {
                                    continue;
                                }
                                let a_u32 = (base_a * ca_u8 as u32 + 127) / 255;
                                if a_u32 == 0 {
                                    continue;
                                }
                                let off = x * 4;
                                if a_u32 >= 255 {
                                    row_data[off..off + 4].copy_from_slice(&rgba_opaque);
                                } else {
                                    let da = row_data[off + 3] as u32;
                                    if da == 255 {
                                        row_data[off] = over_u8(sr_u32, row_data[off], a_u32);
                                        row_data[off + 1] = over_u8(sg_u32, row_data[off + 1], a_u32);
                                        row_data[off + 2] = over_u8(sb_u32, row_data[off + 2], a_u32);
                                    } else if da == 0 {
                                        row_data[off] = sr;
                                        row_data[off + 1] = sg;
                                        row_data[off + 2] = sb;
                                        row_data[off + 3] = a_u32 as u8;
                                    } else {
                                        let dw = (da * (255 - a_u32) + 127) / 255;
                                        let out_a = (a_u32 + dw).max(1);
                                        let half = out_a >> 1;
                                        row_data[off] = ((sr_u32 * a_u32 + row_data[off] as u32 * dw + half) / out_a).min(255) as u8;
                                        row_data[off + 1] = ((sg_u32 * a_u32 + row_data[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                        row_data[off + 2] = ((sb_u32 * a_u32 + row_data[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                        row_data[off + 3] = out_a.min(255) as u8;
                                    }
                                }
                            }
                        }
                    }
                    if ix1 < x1_u {
                        paint_edge(row_data, ix1, x1_u);
                    }
                });
            return;
        }

        for y in y0_u..y1_u {
            let cy0 = (y as f64).max(ry0);
            let cy1 = (y as f64 + 1.0).min(ry1);
            let cov_y = (cy1 - cy0) as f32;
            if cov_y <= 0.0 {
                continue;
            }
            let row_off = y * w;
            if blend_mode == BlendMode::Normal && ix0 < ix1 {
                // Fast interior span [ix0..ix1) where cov_x == 1.0
                let base_a = (cov_y * alpha * 255.0 + 0.5) as u32;
                let paint_range = |pixmap_data: &mut [u8], r_start: usize, r_end: usize| {
                    for x in r_start..r_end {
                        let ca_u8 = clip_ref.at(row_off, x, y);
                        if ca_u8 == 0 {
                            continue;
                        }
                        let off = (row_off + x) * 4;
                        if pixmap_data[off + 3] == 255
                            && pixmap_data[off] == sr
                            && pixmap_data[off + 1] == sg
                            && pixmap_data[off + 2] == sb
                        {
                            continue;
                        }
                        let cx0 = (x as f64).max(rx0);
                        let cx1 = (x as f64 + 1.0).min(rx1);
                        let cov = (cx1 - cx0) as f32 * cov_y;
                        if cov <= 0.0 {
                            continue;
                        }
                        let a_u32 = ((cov * alpha * ca_u8 as f32) + 0.5) as u32;
                        if a_u32 == 0 {
                            continue;
                        }
                        if a_u32 >= 255 {
                            pixmap_data[off] = sr;
                            pixmap_data[off + 1] = sg;
                            pixmap_data[off + 2] = sb;
                            pixmap_data[off + 3] = 255;
                        } else {
                            let da = pixmap_data[off + 3] as u32;
                            if da == 255 {
                                pixmap_data[off] = over_u8(sr_u32, pixmap_data[off], a_u32);
                                pixmap_data[off + 1] = over_u8(sg_u32, pixmap_data[off + 1], a_u32);
                                pixmap_data[off + 2] = over_u8(sb_u32, pixmap_data[off + 2], a_u32);
                            } else if da == 0 {
                                pixmap_data[off] = sr;
                                pixmap_data[off + 1] = sg;
                                pixmap_data[off + 2] = sb;
                                pixmap_data[off + 3] = a_u32 as u8;
                            } else {
                                let dw = (da * (255 - a_u32) + 127) / 255;
                                let out_a = (a_u32 + dw).max(1);
                                let half = out_a >> 1;
                                pixmap_data[off] = ((sr_u32 * a_u32 + pixmap_data[off] as u32 * dw + half) / out_a).min(255) as u8;
                                pixmap_data[off + 1] = ((sg_u32 * a_u32 + pixmap_data[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                pixmap_data[off + 2] = ((sb_u32 * a_u32 + pixmap_data[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                pixmap_data[off + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                };
                if x0_u < ix0 {
                    paint_range(&mut self.data, x0_u, ix0);
                }
                if base_a > 0 {
                    if clip_ref.is_none() && base_a >= 255 {
                        let rgba = [sr, sg, sb, 255];
                        for px in self.data[(row_off + ix0) * 4..(row_off + ix1) * 4].chunks_exact_mut(4) {
                            px.copy_from_slice(&rgba);
                        }
                    } else if clip_ref.is_none() {
                        let inv = 255 - base_a;
                        let sr_a = sr_u32 * base_a + 127;
                        let sg_a = sg_u32 * base_a + 127;
                        let sb_a = sb_u32 * base_a + 127;
                        for px in self.data[(row_off + ix0) * 4..(row_off + ix1) * 4].chunks_exact_mut(4) {
                            let da = px[3] as u32;
                            if da == 255 {
                                px[0] = ((sr_a + px[0] as u32 * inv) / 255) as u8;
                                px[1] = ((sg_a + px[1] as u32 * inv) / 255) as u8;
                                px[2] = ((sb_a + px[2] as u32 * inv) / 255) as u8;
                            } else if da == 0 {
                                px[0] = sr;
                                px[1] = sg;
                                px[2] = sb;
                                px[3] = base_a as u8;
                            } else {
                                let dw = (da * inv + 127) / 255;
                                let out_a = (base_a + dw).max(1);
                                let half = out_a >> 1;
                                px[0] = ((sr_u32 * base_a + px[0] as u32 * dw + half) / out_a).min(255) as u8;
                                px[1] = ((sg_u32 * base_a + px[1] as u32 * dw + half) / out_a).min(255) as u8;
                                px[2] = ((sb_u32 * base_a + px[2] as u32 * dw + half) / out_a).min(255) as u8;
                                px[3] = out_a.min(255) as u8;
                            }
                        }
                    } else {
                        for x in ix0..ix1 {
                            let ca_u8 = clip_ref.at(row_off, x, y);
                            if ca_u8 == 0 {
                                continue;
                            }
                            let a_u32 = (base_a * ca_u8 as u32 + 127) / 255;
                            if a_u32 == 0 {
                                continue;
                            }
                            let off = (row_off + x) * 4;
                            if a_u32 >= 255 {
                                self.data[off] = sr;
                                self.data[off + 1] = sg;
                                self.data[off + 2] = sb;
                                self.data[off + 3] = 255;
                            } else {
                                let da = self.data[off + 3] as u32;
                                if da == 255 {
                                    let inv = 255 - a_u32;
                                    self.data[off] = ((sr_u32 * a_u32 + self.data[off] as u32 * inv + 127) / 255) as u8;
                                    self.data[off + 1] = ((sg_u32 * a_u32 + self.data[off + 1] as u32 * inv + 127) / 255) as u8;
                                    self.data[off + 2] = ((sb_u32 * a_u32 + self.data[off + 2] as u32 * inv + 127) / 255) as u8;
                                } else if da == 0 {
                                    self.data[off] = sr;
                                    self.data[off + 1] = sg;
                                    self.data[off + 2] = sb;
                                    self.data[off + 3] = a_u32 as u8;
                                } else {
                                    let dw = (da * (255 - a_u32) + 127) / 255;
                                    let out_a = (a_u32 + dw).max(1);
                                    let half = out_a >> 1;
                                    self.data[off] = ((sr_u32 * a_u32 + self.data[off] as u32 * dw + half) / out_a).min(255) as u8;
                                    self.data[off + 1] = ((sg_u32 * a_u32 + self.data[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                    self.data[off + 2] = ((sb_u32 * a_u32 + self.data[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                    self.data[off + 3] = out_a.min(255) as u8;
                                }
                            }
                        }
                    }
                }
                if ix1 < x1_u {
                    paint_range(&mut self.data, ix1, x1_u);
                }
                continue;
            }
            for x in x0_u..x1_u {
                let ca_u8 = clip_ref.at(row_off, x, y);
                if ca_u8 == 0 {
                    continue;
                }
                let off = (row_off + x) * 4;
                if blend_mode == BlendMode::Normal
                    && self.data[off + 3] == 255
                    && self.data[off] == sr
                    && self.data[off + 1] == sg
                    && self.data[off + 2] == sb
                {
                    continue;
                }
                let cx0 = (x as f64).max(rx0);
                let cx1 = (x as f64 + 1.0).min(rx1);
                let cov = (cx1 - cx0) as f32 * cov_y;
                if cov <= 0.0 {
                    continue;
                }
                if fast_opaque && cov >= 0.999 && ca_u8 == 255 {
                    self.data[off] = sr;
                    self.data[off + 1] = sg;
                    self.data[off + 2] = sb;
                    self.data[off + 3] = 255;
                    continue;
                }
                let eff_a = cov * alpha * (ca_u8 as f32 / 255.0);
                if eff_a <= 0.0005 {
                    continue;
                }
                if blend_mode == BlendMode::Normal && self.data[off + 3] == 255 {
                    let inv = 1.0 - eff_a;
                    self.data[off] = (color_rgb[0] * 255.0 * eff_a + self.data[off] as f32 * inv + 0.5).clamp(0.0, 255.0) as u8;
                    self.data[off + 1] = (color_rgb[1] * 255.0 * eff_a + self.data[off + 1] as f32 * inv + 0.5).clamp(0.0, 255.0) as u8;
                    self.data[off + 2] = (color_rgb[2] * 255.0 * eff_a + self.data[off + 2] as f32 * inv + 0.5).clamp(0.0, 255.0) as u8;
                    continue;
                }
                let bd = [
                    self.data[off] as f32 / 255.0,
                    self.data[off + 1] as f32 / 255.0,
                    self.data[off + 2] as f32 / 255.0,
                    self.data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, color_rgb, eff_a, blend_mode);
                self.data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// Zero-heap-allocation exact 4×-supersampled scanline rasterizer for small single-subpath
    /// filled polygons (`<= 32` vertices, transformed bbox `<= 16×16` px) or off-screen culling.
    /// Returns `true` if handled (either culled off-screen/outside-clip or rasterized on stack).
    #[allow(clippy::too_many_arguments)]
    pub fn splat_small_poly(
        &mut self,
        pts: &[(f64, f64)],
        ctm: [f64; 6],
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
    ) -> bool {
        let n = pts.len();
        if n < 2 || n > 32 {
            return false;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (cx0, cy0, cx1, cy1) = if let Some(c) = clip {
            if c.is_empty() {
                return true;
            }
            (c.bx0, c.by0, c.bx1, c.by1)
        } else {
            (0, 0, w, h)
        };
        let mut tpts = [(0.0f64, 0.0f64); 32];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for i in 0..n {
            let p = mat_transform_point(ctm, pts[i].0, pts[i].1);
            tpts[i] = p;
            min_x = min_x.min(p.0);
            min_y = min_y.min(p.1);
            max_x = max_x.max(p.0);
            max_y = max_y.max(p.1);
        }
        let x0 = (min_x.floor() as isize).max(cx0 as isize);
        let x1 = (max_x.ceil() as isize).min(cx1 as isize);
        let y0 = (min_y.floor() as isize).max(cy0 as isize);
        let y1 = (max_y.ceil() as isize).min(cy1 as isize);
        if x0 >= x1 || y0 >= y1 {
            return true;
        }
        let x0 = x0 as usize;
        let x1 = x1 as usize;
        let y0 = y0 as usize;
        let y1 = y1 as usize;
        let span_w = x1 - x0;
        let span_h = y1 - y0;
        if span_w > 16 || span_h > 16 {
            return false;
        }
        if alpha <= 0.0 {
            return true;
        }

        let clip_y0 = y0 as f64;
        let clip_y1 = y1 as f64;
        let mut edges = [Edge {
            x0: 0.0,
            y0: 0.0,
            y1: 0.0,
            dir: 1,
            inv_slope: 0.0,
        }; 32];
        let mut ne = 0usize;
        for i in 0..n {
            let (mut ax, mut ay) = tpts[i];
            let (mut bx, mut by) = tpts[if i + 1 < n { i + 1 } else { 0 }];
            if (by - ay).abs() < 1e-12 {
                continue;
            }
            let dir = if by > ay {
                1
            } else {
                std::mem::swap(&mut ax, &mut bx);
                std::mem::swap(&mut ay, &mut by);
                -1
            };
            if by <= clip_y0 || ay >= clip_y1 {
                continue;
            }
            edges[ne] = Edge {
                x0: ax,
                y0: ay,
                y1: by,
                dir,
                inv_slope: (bx - ax) / (by - ay),
            };
            ne += 1;
        }
        if ne == 0 {
            return true;
        }

        let clip_slice = clip.map_or(ClipRef::None, |c| c.clip_ref(x0, y0, x1, y1));
        let mut cov = [0.0f32; 16];
        let mut xings = [(0.0f64, 0i32); 32];

        // Each edge's sub-scanline range as integers, so the per-sub-scanline scan below is
        // branch-free; `fy_of` is the exact sample height the range was derived from.
        let n_sub = span_h * 4;
        let fy_of = |k: usize| (y0 + k / 4) as f64 + ((k % 4) as f64 + 0.5) * 0.25;
        let mut krange = [(0u32, 0u32); 32];
        for (e, kr) in edges[..ne].iter().zip(krange.iter_mut()) {
            let first = |lim: f64, strict: bool| {
                let mut k = ((lim - y0 as f64) * 4.0 - 0.5).ceil().clamp(0.0, n_sub as f64) as usize;
                let below = |fy: f64| if strict { fy < lim } else { fy <= lim };
                while k > 0 && !below(fy_of(k - 1)) {
                    k -= 1;
                }
                while k < n_sub && below(fy_of(k)) {
                    k += 1;
                }
                k as u32
            };
            // Active where `e.y0 <= fy < e.y1`.
            *kr = (first(e.y0, true), first(e.y1, true));
        }

        for y in y0..y1 {
            let cov_slice = &mut cov[..span_w];
            cov_slice.fill(0.0);
            for sy in 0..4 {
                let k = (y - y0) * 4 + sy;
                let fy = fy_of(k);
                let kk = k as u32;
                let mut nx = 0usize;
                for (e, &(ks, ke)) in edges[..ne].iter().zip(krange.iter()) {
                    xings[nx] = (e.x0 + (fy - e.y0) * e.inv_slope, e.dir);
                    nx += usize::from(kk >= ks && kk < ke);
                }
                if nx > 0 {
                    accumulate_xings(&mut xings[..nx], x0, x1, rule, cov_slice, 0.25);
                }
            }
            for c in cov_slice.iter_mut() {
                if *c > 1.0 {
                    *c = 1.0;
                }
            }
            let row_data = &mut self.data[y * w * 4..(y + 1) * w * 4];
            composite_row_cov(
                y,
                w,
                x0,
                cov_slice,
                row_data,
                clip_slice,
                color_rgb,
                alpha,
                blend_mode,
                false,
                None,
                None,
                None,
            );
        }
        true
    }

    /// Direct zero-`Subpath`-allocation stroke rasterizer for massive thin vector paths
    /// (e.g. `abismo` quadtree with > 1M stroked rectangles): expands segments straight into a
    /// flat `Vec<Edge>` in device space and runs the parallel `O(E + W)` 4×4 prefix-sum rasterizer.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_thin_path_direct(
        &mut self,
        user_path: &Path,
        ctm: [f64; 6],
        half_w: f64,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
    ) {
        if alpha <= 0.0 || user_path.is_empty() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (x_min, y_min, x_max, y_max) = if let Some(c) = clip {
            (c.bx0, c.by0, c.bx1, c.by1)
        } else {
            (0, 0, w, h)
        };
        if x_min >= x_max || y_min >= y_max {
            return;
        }
        let x0_f = x_min as f64;
        let x1_f = x_max as f64;
        let y0_f = y_min as f64;
        let y1_f = y_max as f64;

        // Ultra-fast parallel 4×4 subpixel bitmask rasterizer (`u16` per pixel = 2 MB for
        // 1008×1008): because every thin-stroke quad has positive orientation, NonZero union
        // is mathematically identical to bitwise OR on the 4×4 subpixel grid, completely
        // eliminating multi-gigabyte `Vec<Edge>` allocations on `abismo` (millions of rects).
        let sw = x_max - x_min;
        let sh = y_max - y_min;
        if sw * sh <= 4_000_000 && user_path.subpath_count() >= 10_000 {
            let axis_ctm = (ctm[1].abs() < 1e-12 && ctm[2].abs() < 1e-12)
                || (ctm[0].abs() < 1e-12 && ctm[3].abs() < 1e-12);
            let hw_x = if ctm[1].abs() < 1e-12 && ctm[2].abs() < 1e-12 {
                half_w * ctm[0].abs()
            } else {
                half_w * ctm[2].abs()
            };
            let hw_y = if ctm[1].abs() < 1e-12 && ctm[2].abs() < 1e-12 {
                half_w * ctm[3].abs()
            } else {
                half_w * ctm[1].abs()
            };
            let pts_all = &user_path.points;
            let spans = &user_path.spans;
            let x_min_f = x_min as f64;
            let y_min_f = y_min as f64;
            let max_sx = (sw * 4) as i32;
            let max_sy = (sh * 4) as i32;
            let n_px = sw * sh;
            let chunk_size = (spans.len() / (rayon::current_num_threads() * 2).max(1)).max(4096);

            let stamp_aabb = |mask: &mut [u16], ax0: f64, ay0: f64, ax1: f64, ay1: f64| {
                let sy0 = ((ay0 - y_min_f) * 4.0 - 0.5).ceil() as i32;
                let sy1 = ((ay1 - y_min_f) * 4.0 - 0.5).ceil() as i32;
                if sy1 <= 0 || sy0 >= max_sy {
                    return;
                }
                let sx0 = ((ax0 - x_min_f) * 4.0 - 0.5).ceil() as i32;
                let sx1 = ((ax1 - x_min_f) * 4.0 - 0.5).ceil() as i32;
                if sx1 <= 0 || sx0 >= max_sx {
                    return;
                }
                let sy0 = sy0.max(0) as usize;
                let sy1 = sy1.min(max_sy) as usize;
                let sx0 = sx0.max(0) as usize;
                let sx1 = sx1.min(max_sx) as usize;
                if sy0 >= sy1 || sx0 >= sx1 {
                    return;
                }
                let py0 = sy0 >> 2;
                let py1 = (sy1 - 1) >> 2;
                let px0 = sx0 >> 2;
                let px1 = (sx1 - 1) >> 2;
                for py in py0..=py1 {
                    let sub_y0 = if py == py0 { sy0 & 3 } else { 0 };
                    let sub_y1 = if py == py1 { ((sy1 - 1) & 3) + 1 } else { 4 };
                    let mut y_bits = 0u16;
                    for ry in sub_y0..sub_y1 {
                        y_bits |= 0xFu16 << (ry * 4);
                    }
                    let row_base = py * sw;
                    if px0 == px1 {
                        let bx0 = sx0 & 3;
                        let bx1 = ((sx1 - 1) & 3) + 1;
                        let x_nibble = ((1u16 << (bx1 - bx0)) - 1) << bx0;
                        let x_rep = x_nibble | (x_nibble << 4) | (x_nibble << 8) | (x_nibble << 12);
                        mask[row_base + px0] |= y_bits & x_rep;
                    } else {
                        let bx0 = sx0 & 3;
                        let left_n = ((1u16 << (4 - bx0)) - 1) << bx0;
                        let left_rep = left_n | (left_n << 4) | (left_n << 8) | (left_n << 12);
                        mask[row_base + px0] |= y_bits & left_rep;
                        for px in (px0 + 1)..px1 {
                            mask[row_base + px] |= y_bits;
                        }
                        let bx1 = ((sx1 - 1) & 3) + 1;
                        let right_n = (1u16 << bx1) - 1;
                        let right_rep = right_n | (right_n << 4) | (right_n << 8) | (right_n << 12);
                        mask[row_base + px1] |= y_bits & right_rep;
                    }
                }
            };

            let stamp_quad = |mask: &mut [u16], q: [(f64, f64); 4]| {
                let min_x = q[0].0.min(q[1].0).min(q[2].0).min(q[3].0);
                let max_x = q[0].0.max(q[1].0).max(q[2].0).max(q[3].0);
                let min_y = q[0].1.min(q[1].1).min(q[2].1).min(q[3].1);
                let max_y = q[0].1.max(q[1].1).max(q[2].1).max(q[3].1);
                if max_x <= x0_f || min_x >= x1_f || max_y <= y0_f || min_y >= y1_f {
                    return;
                }
                let sy0 = (((min_y - y_min_f) * 4.0 - 0.5).ceil() as i32).max(0) as usize;
                let sy1 = (((max_y - y_min_f) * 4.0 - 0.5).ceil() as i32).min(max_sy) as usize;
                if sy0 >= sy1 {
                    return;
                }
                for sy in sy0..sy1 {
                    let fy = y_min_f + (sy as f64 + 0.5) * 0.25;
                    let mut xs = [0.0f64; 4];
                    let mut nx = 0usize;
                    for e in 0..4 {
                        let a = q[e];
                        let b = q[(e + 1) & 3];
                        let (y0, y1, x0, x1) = if a.1 < b.1 {
                            (a.1, b.1, a.0, b.0)
                        } else {
                            (b.1, a.1, b.0, a.0)
                        };
                        if fy >= y0 && fy < y1 {
                            xs[nx] = x0 + (fy - y0) * ((x1 - x0) / (y1 - y0));
                            nx += 1;
                        }
                    }
                    if nx >= 2 {
                        let (mut xl, mut xr) = (xs[0], xs[1]);
                        if xl > xr {
                            std::mem::swap(&mut xl, &mut xr);
                        }
                        if nx == 4 {
                            xl = xl.min(xs[2]).min(xs[3]);
                            xr = xr.max(xs[2]).max(xs[3]);
                        }
                        let sx0 = (((xl - x_min_f) * 4.0 - 0.5).ceil() as i32).max(0) as usize;
                        let sx1 = (((xr - x_min_f) * 4.0 - 0.5).ceil() as i32).min(max_sx) as usize;
                        if sx0 < sx1 {
                            let py = sy >> 2;
                            let ry_shift = (sy & 3) * 4;
                            let row_base = py * sw;
                            let px0 = sx0 >> 2;
                            let px1 = (sx1 - 1) >> 2;
                            if px0 == px1 {
                                let bx0 = sx0 & 3;
                                let bx1 = ((sx1 - 1) & 3) + 1;
                                let bits = (((1u16 << (bx1 - bx0)) - 1) << bx0) << ry_shift;
                                mask[row_base + px0] |= bits;
                            } else {
                                let bx0 = sx0 & 3;
                                let left = (((1u16 << (4 - bx0)) - 1) << bx0) << ry_shift;
                                mask[row_base + px0] |= left;
                                let full = 0xFu16 << ry_shift;
                                for px in (px0 + 1)..px1 {
                                    mask[row_base + px] |= full;
                                }
                                let bx1 = ((sx1 - 1) & 3) + 1;
                                let right = ((1u16 << bx1) - 1) << ry_shift;
                                mask[row_base + px1] |= right;
                            }
                        }
                    }
                }
            };

            let combined_mask: Vec<u16> = spans
                .par_chunks(chunk_size)
                .map(|span_chunk| {
                    let mut mask = vec![0u16; n_px];
                    for sp in span_chunk {
                        let n = sp.len;
                        if n < 2 {
                            continue;
                        }
                        let sp_pts = &pts_all[sp.start..sp.start + n];
                        let seg_count = if sp.closed { n } else { n - 1 };
                        for i in 0..seg_count {
                            let p0 = sp_pts[i];
                            let p1 = sp_pts[(i + 1) % n];
                            let dx = p1.0 - p0.0;
                            let dy = p1.1 - p0.1;
                            if axis_ctm && (dx.abs() < 1e-9 || dy.abs() < 1e-9) {
                                if dx.abs() < 1e-9 && dy.abs() < 1e-9 {
                                    continue;
                                }
                                let d0 = mat_transform_point(ctm, p0.0, p0.1);
                                let d1 = mat_transform_point(ctm, p1.0, p1.1);
                                if (d0.0 - d1.0).abs() < 1e-9 {
                                    // Vertical segment in device space
                                    let ay0 = d0.1.min(d1.1);
                                    let ay1 = d0.1.max(d1.1);
                                    stamp_aabb(&mut mask, d0.0 - hw_x, ay0, d0.0 + hw_x, ay1);
                                } else {
                                    // Horizontal segment in device space
                                    let ax0 = d0.0.min(d1.0);
                                    let ax1 = d0.0.max(d1.0);
                                    stamp_aabb(&mut mask, ax0, d0.1 - hw_y, ax1, d0.1 + hw_y);
                                }
                                continue;
                            }
                            let len = dx.hypot(dy);
                            if len < 1e-9 {
                                continue;
                            }
                            let nx = -dy * (half_w / len);
                            let ny = dx * (half_w / len);
                            let q0 = mat_transform_point(ctm, p0.0 + nx, p0.1 + ny);
                            let q1 = mat_transform_point(ctm, p1.0 + nx, p1.1 + ny);
                            let q2 = mat_transform_point(ctm, p1.0 - nx, p1.1 - ny);
                            let q3 = mat_transform_point(ctm, p0.0 - nx, p0.1 - ny);
                            stamp_quad(&mut mask, [q0, q1, q2, q3]);
                        }
                    }
                    mask
                })
                .reduce(
                    || vec![0u16; n_px],
                    |mut a, b| {
                        for (da, sb) in a.iter_mut().zip(b.iter()) {
                            *da |= *sb;
                        }
                        a
                    },
                );

            let clip_slice = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_max, y_max));
            let slice = &mut self.data[y_min * w * 4..y_max * w * 4];
            slice
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row_data)| {
                    let mrow = &combined_mask[dy * sw..(dy + 1) * sw];
                    let mut cov = vec![0.0f32; sw];
                    let mut any = false;
                    for (px, &bits) in mrow.iter().enumerate() {
                        if bits != 0 {
                            cov[px] = bits.count_ones() as f32 * (1.0 / 16.0);
                            any = true;
                        }
                    }
                    if any {
                        composite_row_cov(
                            y_min + dy,
                            w,
                            x_min,
                            &cov,
                            row_data,
                            clip_slice,
                            color_rgb,
                            alpha,
                            blend_mode,
                            knockout,
                            None,
                            None,
                            None,
                        );
                    }
                });
            return;
        }

        let mut edges: Vec<Edge> =
            Vec::with_capacity(user_path.subpath_count().saturating_mul(8).min(8_000_000));
        let push_edge = |edges: &mut Vec<Edge>, mut ax: f64, mut ay: f64, mut bx: f64, mut by: f64| {
            if (by - ay).abs() < 1e-12 {
                return;
            }
            let dir = if by > ay {
                1
            } else {
                std::mem::swap(&mut ax, &mut bx);
                std::mem::swap(&mut ay, &mut by);
                -1
            };
            if by <= y0_f || ay >= y1_f {
                return;
            }
            edges.push(Edge {
                x0: ax,
                y0: ay,
                y1: by,
                dir,
                inv_slope: (bx - ax) / (by - ay),
            });
        };

        for (sp_pts, sp_closed) in user_path.iter_subpaths() {
            let n = sp_pts.len();
            if n < 2 {
                continue;
            }
            let seg_count = if sp_closed { n } else { n - 1 };
            for i in 0..seg_count {
                let p0 = sp_pts[i];
                let p1 = sp_pts[(i + 1) % n];
                let dx = p1.0 - p0.0;
                let dy = p1.1 - p0.1;
                let len = dx.hypot(dy);
                if len < 1e-9 {
                    continue;
                }
                let nx = -dy * (half_w / len);
                let ny = dx * (half_w / len);
                let q0 = mat_transform_point(ctm, p0.0 + nx, p0.1 + ny);
                let q1 = mat_transform_point(ctm, p1.0 + nx, p1.1 + ny);
                let q2 = mat_transform_point(ctm, p1.0 - nx, p1.1 - ny);
                let q3 = mat_transform_point(ctm, p0.0 - nx, p0.1 - ny);
                let min_x = q0.0.min(q1.0).min(q2.0).min(q3.0);
                let max_x = q0.0.max(q1.0).max(q2.0).max(q3.0);
                let min_y = q0.1.min(q1.1).min(q2.1).min(q3.1);
                let max_y = q0.1.max(q1.1).max(q2.1).max(q3.1);
                if max_x <= x0_f || min_x >= x1_f || max_y <= y0_f || min_y >= y1_f {
                    continue;
                }
                // Enforce consistent positive orientation in device space for NonZero union.
                let area2 = (q1.0 - q0.0) * (q2.1 - q0.1) - (q1.1 - q0.1) * (q2.0 - q0.0);
                if area2 >= 0.0 {
                    push_edge(&mut edges, q0.0, q0.1, q1.0, q1.1);
                    push_edge(&mut edges, q1.0, q1.1, q2.0, q2.1);
                    push_edge(&mut edges, q2.0, q2.1, q3.0, q3.1);
                    push_edge(&mut edges, q3.0, q3.1, q0.0, q0.1);
                } else {
                    push_edge(&mut edges, q0.0, q0.1, q3.0, q3.1);
                    push_edge(&mut edges, q3.0, q3.1, q2.0, q2.1);
                    push_edge(&mut edges, q2.0, q2.1, q1.0, q1.1);
                    push_edge(&mut edges, q1.0, q1.1, q0.0, q0.1);
                }
            }
        }
        if edges.is_empty() {
            return;
        }

        const STRIP_H: usize = 8;
        const SUB_X: usize = 4;
        const SUB_Y: usize = 4;
        let sw = x_max - x_min;
        let stride = sw * SUB_X + 1;
        let start_byte = y_min * w * 4;
        let end_byte = y_max * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        let x_min_f = x_min as f64;
        let max_sx_f = (sw * SUB_X) as f64;
        let clip_slice = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_max, y_max));

        // Bucket edges by strip first so each worker thread only touches edges overlapping its 8-row strip!
        let n_strips = ((y_max - y_min) + STRIP_H - 1) / STRIP_H;
        let mut strip_edges: Vec<Vec<u32>> = vec![Vec::new(); n_strips];
        for (ei, e) in edges.iter().enumerate() {
            let s0 = ((e.y0.floor() as isize - y_min as isize).max(0) as usize) / STRIP_H;
            let s1 = (((e.y1.ceil() as isize - 1 - y_min as isize).max(0) as usize) / STRIP_H)
                .min(n_strips - 1);
            for slot in &mut strip_edges[s0.min(n_strips - 1)..=s1] {
                slot.push(ei as u32);
            }
        }

        slice
            .par_chunks_mut(w * 4 * STRIP_H)
            .enumerate()
            .for_each(|(si, strip_data)| {
                let idxs = &strip_edges[si];
                if idxs.is_empty() {
                    return;
                }
                let sy0 = y_min + si * STRIP_H;
                let sh = strip_data.len() / (w * 4);
                let sy0_f = sy0 as f64;
                let sy1_f = (sy0 + sh) as f64;
                let total_sub_y = sh * SUB_Y;
                let mut wind = vec![0i32; total_sub_y * stride];
                let mut cov = vec![0.0f32; sw];

                for &ei in idxs {
                    let e = &edges[ei as usize];
                    if e.y1 <= sy0_f || e.y0 >= sy1_f {
                        continue;
                    }
                    let e_sy0 = ((e.y0 - sy0_f) * 4.0 - 0.5).ceil().max(0.0) as usize;
                    let e_sy1 = ((e.y1 - sy0_f) * 4.0 - 0.5)
                        .ceil()
                        .clamp(0.0, total_sub_y as f64)
                        as usize;
                    if e_sy0 >= e_sy1 {
                        continue;
                    }
                    let fy0 = sy0_f + (e_sy0 as f64 + 0.5) * 0.25;
                    let mut x = e.x0 + (fy0 - e.y0) * e.inv_slope;
                    let dx = e.inv_slope * 0.25;
                    let dir = e.dir;
                    for s in e_sy0..e_sy1 {
                        let rel = (x - x_min_f) * 4.0 + 0.5;
                        if rel < max_sx_f {
                            let sx = if rel <= 0.0 { 0 } else { rel as usize };
                            wind[s * stride + sx] += dir;
                        }
                        x += dx;
                    }
                }
                for dy in 0..sh {
                    cov.fill(0.0);
                    for sub_y in 0..SUB_Y {
                        let srow = &wind[(dy * SUB_Y + sub_y) * stride
                            ..(dy * SUB_Y + sub_y + 1) * stride];
                        let mut w_acc = 0i32;
                        for px in 0..sw {
                            let base = px * SUB_X;
                            w_acc += srow[base];
                            let mut hits = (w_acc != 0) as u32;
                            w_acc += srow[base + 1];
                            hits += (w_acc != 0) as u32;
                            w_acc += srow[base + 2];
                            hits += (w_acc != 0) as u32;
                            w_acc += srow[base + 3];
                            hits += (w_acc != 0) as u32;
                            if hits > 0 {
                                cov[px] += hits as f32 * (1.0 / 16.0);
                            }
                        }
                    }
                    let row_data = &mut strip_data[dy * w * 4..(dy + 1) * w * 4];
                    composite_row_cov(
                        sy0 + dy,
                        w,
                        x_min,
                        &cov,
                        row_data,
                        clip_slice,
                        color_rgb,
                        alpha,
                        blend_mode,
                        knockout,
                        None,
                        None,
                        None,
                    );
                }
            });
    }

    /// Fill a device-space path with analytic scanline supersampled coverage.
    pub fn fill_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        self.fill_path_knockout(path, rule, color_rgb, alpha, blend_mode, clip, false);
    }

    /// Extract a sub-rectangle `[x0..x0+w] x [y0..y0+h]` into a new `Pixmap`.
    pub fn crop(&self, x0: u32, y0: u32, w: u32, h: u32) -> Option<Pixmap> {
        let mut out = Pixmap::new_transparent(w, h)?;
        if x0 >= self.width || y0 >= self.height {
            return Some(out);
        }
        let copy_w = w.min(self.width - x0) as usize;
        let copy_h = h.min(self.height - y0) as usize;
        let sw = self.width as usize;
        let dw = w as usize;
        for row in 0..copy_h {
            let src_off = ((y0 as usize + row) * sw + x0 as usize) * 4;
            let dst_off = row * dw * 4;
            out.data[dst_off..dst_off + copy_w * 4]
                .copy_from_slice(&self.data[src_off..src_off + copy_w * 4]);
        }
        Some(out)
    }

    /// ISO 32000 §11.4.5: remove a non-isolated transparency group's initial backdrop `backdrop`
    /// using the accumulated group-only alpha `group_alpha` so the resulting `(C_g, alpha_g)`
    /// composites cleanly over the parent backdrop without double-counting it.
    pub fn remove_non_isolated_backdrop(&mut self, backdrop: &Pixmap, group_alpha: &[u8]) {
        let n = (self.width as usize) * (self.height as usize);
        if group_alpha.len() < n || backdrop.data.len() < n * 4 {
            return;
        }
        let process = |start_px: usize, dst: &mut [u8]| {
            let count = dst.len() / 4;
            let bd = &backdrop.data[start_px * 4..(start_px + count) * 4];
            let ga = &group_alpha[start_px..start_px + count];
            for i in 0..count {
                let off = i * 4;
                let ga_u8 = ga[i];
                if ga_u8 == 0 {
                    dst[off] = 0;
                    dst[off + 1] = 0;
                    dst[off + 2] = 0;
                    dst[off + 3] = 0;
                    continue;
                }
                let a0 = bd[off + 3];
                // With full group alpha the correction term is exactly zero.
                if a0 > 0 && ga_u8 != 255 {
                    let ag = ga_u8 as f32 / 255.0;
                    let a0_f = a0 as f32 / 255.0;
                    let k = a0_f / ag - a0_f;
                    for ch in 0..3 {
                        let cn = dst[off + ch] as f32 / 255.0;
                        let c0 = bd[off + ch] as f32 / 255.0;
                        let cg = (cn + (cn - c0) * k).clamp(0.0, 1.0);
                        dst[off + ch] = (cg * 255.0 + 0.5) as u8;
                    }
                }
                dst[off + 3] = ga_u8;
            }
        };
        if n >= 32_768 {
            const CHUNK_PX: usize = 4096;
            self.data
                .par_chunks_mut(CHUNK_PX * 4)
                .enumerate()
                .for_each(|(ci, chunk)| process(ci * CHUNK_PX, chunk));
        } else {
            process(0, &mut self.data[..n * 4]);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_path_knockout(
        &mut self,
        path: &Path,
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
    ) {
        self.fill_path_ex(
            path,
            rule,
            color_rgb,
            alpha,
            blend_mode,
            clip,
            knockout,
            None,
            None,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_path_ex(
        &mut self,
        path: &Path,
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
        backdrop: Option<&Pixmap>,
        group_alpha: Option<&mut [u8]>,
        group_shape: Option<&mut [u8]>,
    ) {
        if path.is_empty() || (!knockout && alpha <= 0.0 && group_shape.is_none()) {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let Some(bounds) = path.bounds() else {
            return;
        };
        let mut y_min = (bounds[1].floor() as isize).clamp(0, h as isize) as usize;
        let mut y_max = (bounds[3].ceil() as isize).clamp(0, h as isize) as usize;
        let mut x_min = (bounds[0].floor() as isize).clamp(0, w as isize) as usize;
        let mut x_max = (bounds[2].ceil() as isize).clamp(0, w as isize) as usize;
        if let Some(c) = clip {
            x_min = x_min.max(c.bx0);
            x_max = x_max.min(c.bx1);
            y_min = y_min.max(c.by0);
            y_max = y_max.min(c.by1);
        }
        if y_min >= y_max || x_min >= x_max {
            return;
        }

        let track_group = group_alpha.is_some() || group_shape.is_some();

        // Fast path: axis-aligned opaque rectangle covering [x_min..x_max] x [y_min..y_max].
        if !knockout
            && !track_group
            && blend_mode == BlendMode::Normal
            && alpha >= 0.999
            && path_covers_rect(path, x_min as f64, y_min as f64, x_max as f64, y_max as f64)
        {
            let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let px_rgba = [sr, sg, sb, 255u8];
            let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_max, y_max));
            let fill_row = |y: usize, dst_row: &mut [u8]| {
                if !clip_ref.is_none() {
                    let row_off = y * w;
                    for x in x_min..x_max {
                        let ca = clip_ref.at(row_off, x, y);
                        if ca == 0 {
                            continue;
                        }
                        let off = x * 4;
                        if ca == 255 {
                            dst_row[off..off + 4].copy_from_slice(&px_rgba);
                        } else {
                            let da = dst_row[off + 3] as u32;
                            if da == 255 {
                                let a = ca as u32;
                                let inv = 255 - a;
                                dst_row[off] = ((sr as u32 * a + dst_row[off] as u32 * inv + 127) / 255) as u8;
                                dst_row[off + 1] = ((sg as u32 * a + dst_row[off + 1] as u32 * inv + 127) / 255) as u8;
                                dst_row[off + 2] = ((sb as u32 * a + dst_row[off + 2] as u32 * inv + 127) / 255) as u8;
                                dst_row[off + 3] = 255;
                            } else if da == 0 {
                                dst_row[off] = sr;
                                dst_row[off + 1] = sg;
                                dst_row[off + 2] = sb;
                                dst_row[off + 3] = ca;
                            } else {
                                let a = ca as u32;
                                let dw = (da * (255 - a) + 127) / 255;
                                let out_a = (a + dw).max(1);
                                let half = out_a / 2;
                                dst_row[off] = ((sr as u32 * a + dst_row[off] as u32 * dw + half) / out_a).min(255) as u8;
                                dst_row[off + 1] = ((sg as u32 * a + dst_row[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                dst_row[off + 2] = ((sb as u32 * a + dst_row[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                dst_row[off + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                } else {
                    for chunk in dst_row[x_min * 4..x_max * 4].chunks_exact_mut(4) {
                        chunk.copy_from_slice(&px_rgba);
                    }
                }
            };
            let slice = &mut self.data[y_min * w * 4..y_max * w * 4];
            if (y_max - y_min) * (x_max - x_min) >= 262_144 && (y_max - y_min) >= 32 {
                slice
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(dy, dst_row)| fill_row(y_min + dy, dst_row));
            } else {
                for (dy, dst_row) in slice.chunks_mut(w * 4).enumerate() {
                    fill_row(y_min + dy, dst_row);
                }
            }
            return;
        }

        if !knockout && !track_group && blend_mode == BlendMode::Normal {
            if let Some([rx0, ry0, rx1, ry1]) =
                path_as_axis_rect_mat(path, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
            {
                self.fill_axis_rect_analytic(rx0, ry0, rx1, ry1, color_rgb, alpha, clip);
                return;
            }
        }

        let edges = build_edges_clipped(path, y_min as f64, y_max as f64);
        if edges.is_empty() {
            return;
        }
        let transpose = || build_edges_clipped(&path.transform([0.0, 1.0, 1.0, 0.0, 0.0, 0.0]), x_min as f64, x_max as f64);

        self.fill_edges_ex(
            &edges,
            x_min,
            x_max,
            y_min,
            y_max,
            rule,
            color_rgb,
            alpha,
            blend_mode,
            clip,
            knockout,
            backdrop,
            group_alpha,
            group_shape,
            Some(&transpose),
        );
    }

    /// Fast fixed-point integer Porter-Duff SrcOver blit for a cached 8-bit glyph coverage mask.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_glyph_mask(
        &mut self,
        mask: &CachedGlyphMask,
        origin_x: i32,
        origin_y: i32,
        color_rgb: [f32; 3],
        alpha: f32,
        clip: Option<&ClipMask>,
    ) {
        let gw = mask.w as i32;
        let gh = mask.h as i32;
        if gw == 0 || gh == 0 || alpha <= 0.0 {
            return;
        }
        let dst_x0 = origin_x + mask.ox;
        let dst_y0 = origin_y + mask.oy;
        let dst_x1 = dst_x0 + gw;
        let dst_y1 = dst_y0 + gh;

        let mut x0 = dst_x0.max(0);
        let mut y0 = dst_y0.max(0);
        let mut x1 = dst_x1.min(self.width as i32);
        let mut y1 = dst_y1.min(self.height as i32);
        if let Some(c) = clip {
            x0 = x0.max(c.bx0 as i32);
            y0 = y0.max(c.by0 as i32);
            x1 = x1.min(c.bx1 as i32);
            y1 = y1.min(c.by1 as i32);
        }
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let x0_u = x0 as usize;
        let y0_u = y0 as usize;
        let x1_u = x1 as usize;
        let y1_u = y1 as usize;
        let w = self.width as usize;
        let gw_u = mask.w as usize;
        let sx0 = (x0 - dst_x0) as usize;
        let sy0 = (y0 - dst_y0) as usize;
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(x0_u, y0_u, x1_u, y1_u));
        let clip_is_none = clip_ref.is_none();
        let full_alpha = alpha >= 0.999;
        let a_scale = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sr_u8 = sr as u8;
        let sg_u8 = sg as u8;
        let sb_u8 = sb as u8;
        let m_alpha = mask.alpha.as_slice();
        let span_w = x1_u - x0_u;

        if clip_is_none && full_alpha {
            for ry in 0..(y1_u - y0_u) {
                let y = y0_u + ry;
                let src_row = &m_alpha[(sy0 + ry) * gw_u + sx0..(sy0 + ry) * gw_u + sx0 + span_w];
                let dst_row = &mut self.data[(y * w + x0_u) * 4..(y * w + x1_u) * 4];
                for (dx, &ma) in src_row.iter().enumerate() {
                    if ma == 0 {
                        continue;
                    }
                    let off = dx * 4;
                    if ma == 255 {
                        dst_row[off] = sr_u8;
                        dst_row[off + 1] = sg_u8;
                        dst_row[off + 2] = sb_u8;
                        dst_row[off + 3] = 255;
                    } else {
                        let a = ma as u32;
                        let da = dst_row[off + 3] as u32;
                        if da == 255 {
                            let inv = 255 - a;
                            dst_row[off] = ((sr * a + dst_row[off] as u32 * inv + 127) / 255) as u8;
                            dst_row[off + 1] = ((sg * a + dst_row[off + 1] as u32 * inv + 127) / 255) as u8;
                            dst_row[off + 2] = ((sb * a + dst_row[off + 2] as u32 * inv + 127) / 255) as u8;
                        } else if da == 0 {
                            dst_row[off] = sr_u8;
                            dst_row[off + 1] = sg_u8;
                            dst_row[off + 2] = sb_u8;
                            dst_row[off + 3] = ma;
                        } else {
                            let dw_a = (da * (255 - a) + 127) / 255;
                            let out_a = (a + dw_a).max(1);
                            let half = out_a >> 1;
                            dst_row[off] = ((sr * a + dst_row[off] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[off + 1] = ((sg * a + dst_row[off + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[off + 2] = ((sb * a + dst_row[off + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[off + 3] = out_a.min(255) as u8;
                        }
                    }
                }
            }
            return;
        }

        for ry in 0..(y1_u - y0_u) {
            let y = y0_u + ry;
            let row_off = y * w;
            let src_row = &m_alpha[(sy0 + ry) * gw_u + sx0..(sy0 + ry) * gw_u + sx0 + span_w];
            let dst_row = &mut self.data[(row_off + x0_u) * 4..(row_off + x1_u) * 4];
            for (dx, &ma) in src_row.iter().enumerate() {
                if ma == 0 {
                    continue;
                }
                let x = x0_u + dx;
                let ca = if clip_is_none { 255u8 } else { clip_ref.at(row_off, x, y) };
                if ca == 0 {
                    continue;
                }
                let mut a = ma as u32;
                if !full_alpha {
                    a = (a * a_scale + 127) / 255;
                }
                if ca != 255 {
                    a = (a * ca as u32 + 127) / 255;
                }
                if a == 0 {
                    continue;
                }
                let off = dx * 4;
                if a >= 255 {
                    dst_row[off] = sr_u8;
                    dst_row[off + 1] = sg_u8;
                    dst_row[off + 2] = sb_u8;
                    dst_row[off + 3] = 255;
                } else {
                    let da = dst_row[off + 3] as u32;
                    if da == 255 {
                        let inv = 255 - a;
                        dst_row[off] = ((sr * a + dst_row[off] as u32 * inv + 127) / 255) as u8;
                        dst_row[off + 1] = ((sg * a + dst_row[off + 1] as u32 * inv + 127) / 255) as u8;
                        dst_row[off + 2] = ((sb * a + dst_row[off + 2] as u32 * inv + 127) / 255) as u8;
                    } else if da == 0 {
                        dst_row[off] = sr_u8;
                        dst_row[off + 1] = sg_u8;
                        dst_row[off + 2] = sb_u8;
                        dst_row[off + 3] = a as u8;
                    } else {
                        let dw_a = (da * (255 - a) + 127) / 255;
                        let out_a = (a + dw_a).max(1);
                        let half = out_a >> 1;
                        dst_row[off] = ((sr * a + dst_row[off] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[off + 1] = ((sg * a + dst_row[off + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[off + 2] = ((sb * a + dst_row[off + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[off + 3] = out_a.min(255) as u8;
                    }
                }
            }
        }
    }

    /// Computes the coverage of a nonzero/even-odd fill of `user_path` under `ctm` exactly as
    /// [`Self::fill_path_transformed`] does for a small shape with Normal blending and no
    /// knockout or group tracking, so [`Self::composite_prepared`] paints the same pixels.
    pub fn prepare_small_fill(
        &self,
        user_path: &Path,
        ctm: [f64; 6],
        rule: FillRule,
        alpha: f32,
        clip: Option<&ClipMask>,
    ) -> PreparedFill {
        if user_path.is_empty() || alpha <= 0.0 {
            return PreparedFill::Skip;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (mut x_min, mut y_min, mut x_max, mut y_max) =
            clip.map_or((0, 0, w, h), |c| (c.bx0, c.by0, c.bx1, c.by1));
        if x_min >= x_max || y_min >= y_max {
            return PreparedFill::Skip;
        }
        if path_as_axis_rect_mat(user_path, ctm).is_some() {
            return PreparedFill::Direct;
        }
        let (edges, [min_x, min_y, max_x, max_y]) =
            transformed_edges(user_path, ctm, y_min as f64, y_max as f64);
        if edges.is_empty() {
            return PreparedFill::Skip;
        }
        x_min = x_min.max((min_x.floor() as isize).clamp(0, w as isize) as usize);
        x_max = x_max.min((max_x.ceil() as isize).clamp(0, w as isize) as usize);
        y_min = y_min.max((min_y.floor() as isize).clamp(0, h as isize) as usize);
        y_max = y_max.min((max_y.ceil() as isize).clamp(0, h as isize) as usize);
        if x_min >= x_max || y_min >= y_max {
            return PreparedFill::Skip;
        }
        let (rows, cols) = (y_max - y_min, x_max - x_min);
        if fill_uses_fine(edges.len(), rows) || fill_is_big(rows, cols) {
            return PreparedFill::Direct;
        }
        let order = ActiveEdges::sorted_order(&edges);
        let mut active = ActiveEdges::new(&edges, &order, y_min);
        let mut xings = Vec::with_capacity(32);
        let mut cov = vec![0.0f32; rows * cols];
        for (dy, row) in cov.chunks_exact_mut(cols).enumerate() {
            let y = y_min + dy;
            rasterize_row_coverage_indexed(&edges, active.advance(y), y, x_min, x_max, rule, row, &mut xings);
        }
        PreparedFill::Coverage { x_min, y_min, cols, cov }
    }

    /// Paints coverage from [`Self::prepare_small_fill`] with Normal blending.
    pub fn composite_prepared(
        &mut self,
        fill: &PreparedFill,
        color_rgb: [f32; 3],
        alpha: f32,
        clip: Option<&ClipMask>,
    ) {
        let PreparedFill::Coverage { x_min, y_min, cols, cov } = fill else {
            return;
        };
        let (x_min, y_min, cols) = (*x_min, *y_min, *cols);
        let rows = cov.len() / cols;
        let w = self.width as usize;
        let clip_slice = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_min + cols, y_min + rows));
        for (dy, row_cov) in cov.chunks_exact(cols).enumerate() {
            let y = y_min + dy;
            composite_row_cov(
                y,
                w,
                x_min,
                row_cov,
                &mut self.data[y * w * 4..(y + 1) * w * 4],
                clip_slice,
                color_rgb,
                alpha,
                BlendMode::Normal,
                false,
                None,
                None,
                None,
            );
        }
    }

    /// Zero-`dev_path`-alloc transformed fill: builds clipped device-space edges directly
    /// from `user_path` + `ctm` and rasterizes via the strip-bucketed parallel rasterizer.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_path_transformed(
        &mut self,
        user_path: &Path,
        ctm: [f64; 6],
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
        backdrop: Option<&Pixmap>,
        group_alpha: Option<&mut [u8]>,
        group_shape: Option<&mut [u8]>,
    ) {
        if user_path.is_empty() || (!knockout && alpha <= 0.0 && group_shape.is_none()) {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (mut x_min, mut y_min, mut x_max, mut y_max) = if let Some(c) = clip {
            (c.bx0, c.by0, c.bx1, c.by1)
        } else {
            (0, 0, w, h)
        };
        if x_min >= x_max || y_min >= y_max {
            return;
        }
        let track_group = group_alpha.is_some() || group_shape.is_some();
        if !knockout && !track_group && blend_mode == BlendMode::Normal {
            if let Some([rx0, ry0, rx1, ry1]) = path_as_axis_rect_mat(user_path, ctm) {
                self.fill_axis_rect_analytic(rx0, ry0, rx1, ry1, color_rgb, alpha, clip);
                return;
            }
        }
        let (edges, [min_x, min_y, max_x, max_y]) =
            transformed_edges(user_path, ctm, y_min as f64, y_max as f64);
        if edges.is_empty() {
            return;
        }
        x_min = x_min.max((min_x.floor() as isize).clamp(0, w as isize) as usize);
        x_max = x_max.min((max_x.ceil() as isize).clamp(0, w as isize) as usize);
        y_min = y_min.max((min_y.floor() as isize).clamp(0, h as isize) as usize);
        y_max = y_max.min((max_y.ceil() as isize).clamp(0, h as isize) as usize);
        if x_min >= x_max || y_min >= y_max {
            return;
        }
        let swapped = [ctm[1], ctm[0], ctm[3], ctm[2], ctm[5], ctm[4]];
        let transpose = || transformed_edges(user_path, swapped, x_min as f64, x_max as f64).0;
        self.fill_edges_ex(
            &edges,
            x_min,
            x_max,
            y_min,
            y_max,
            rule,
            color_rgb,
            alpha,
            blend_mode,
            clip,
            knockout,
            backdrop,
            group_alpha,
            group_shape,
            Some(&transpose),
        );
    }


    /// Rasterizes massive paths by counting the exact winding number at 4 sample rows × 256 sample columns per
    /// pixel. Only the sample slots hit by a crossing are visited, so cost grows with crossings, not samples.
    #[allow(clippy::too_many_arguments)]
    fn fill_edges_fine(
        &mut self,
        edges: &[Edge],
        x_min: usize,
        x_max: usize,
        y_min: usize,
        y_max: usize,
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip_slice: ClipRef<'_>,
        knockout: bool,
        backdrop: Option<&Pixmap>,
        transpose: Option<&dyn Fn() -> Vec<Edge>>,
    ) {
        const STRIP_H: usize = 8;
        const SUB_X: usize = 256;
        // Hundreds of thousands of edges mean sub-pixel slivers piled on each other: a few scanlines per
        // pixel would see each one fully or not at all, so sample them much more densely.
        let sub_y = if edges.len() >= HUGE_FILL_EDGES { SUB_Y_HUGE } else { 4 };
        // Slivers nearly parallel to the sample rows are still seen by few of them; sample columns
        // see those well. Both estimates are kept and each pixel weighs them by the inverse of their
        // (locally smoothed) variance.
        let (sw, rows) = (x_max - x_min, y_max - y_min);
        if let Some(tr) = transpose.filter(|_| edges.len() >= HUGE_FILL_EDGES && sw * rows <= 1 << 22) {
            let (h_cov, h_var) = fine_coverage(edges, x_min, x_max, y_min, y_max, rule, sub_y);
            let t_edges = tr();
            let (t_cov, t_var) = fine_coverage(&t_edges, y_min, y_max, x_min, x_max, rule, sub_y);
            drop(t_edges);
            let h_var = box_mean_9(&h_var, sw, rows);
            let t_var = box_mean_9(&t_var, rows, sw);
            let w = self.width as usize;
            let slice = &mut self.data[y_min * w * 4..y_max * w * 4];
            slice.par_chunks_mut(w * 4).enumerate().for_each(|(dy, row_data)| {
                let cov: Vec<f32> = (0..sw)
                    .map(|dx| {
                        let (i, t) = (dy * sw + dx, dx * rows + dy);
                        let (vh, vt) = (h_var[i] + 1e-9, t_var[t] + 1e-9);
                        (h_cov[i] * vt + t_cov[t] * vh) / (vh + vt)
                    })
                    .collect();
                composite_row_cov(
                    y_min + dy, w, x_min, &cov, row_data, clip_slice, color_rgb, alpha, blend_mode, knockout,
                    backdrop, None, None,
                );
            });
            return;
        }
        let sub_x = SUB_X;
        let w = self.width as usize;
        let row_count = y_max - y_min;
        let sw = x_max - x_min;
        let n_strips = (row_count + STRIP_H - 1) / STRIP_H;
        let mut strip_edges: Vec<Vec<u32>> = vec![Vec::new(); n_strips];
        for (ei, e) in edges.iter().enumerate() {
            let s0 = ((e.y0.floor() as isize - y_min as isize).max(0) as usize) / STRIP_H;
            let s1 = (((e.y1.ceil() as isize - 1 - y_min as isize).max(0) as usize) / STRIP_H).min(n_strips - 1);
            for slot in &mut strip_edges[s0.min(n_strips - 1)..=s1] {
                slot.push(ei as u32);
            }
        }
        let x_min_f = x_min as f64;
        let sx_f = sub_x as f64;
        let max_rel = (sw * sub_x) as f64;
        let norm = 1.0 / (sub_x * sub_y) as f32;
        let even_odd = rule == FillRule::EvenOdd;
        let slice = &mut self.data[y_min * w * 4..y_max * w * 4];
        slice.par_chunks_mut(w * 4 * STRIP_H).enumerate().for_each(|(si, strip_data)| {
            let idxs = &strip_edges[si];
            if idxs.is_empty() {
                return;
            }
            let sy0 = y_min + si * STRIP_H;
            let sh = strip_data.len() / (w * 4);
            let words = sub_x.div_ceil(64);
            let mut deltas = vec![0i32; sw * sub_x];
            let mut mask = vec![0u64; sw * words];
            let mut touched = vec![false; sw];
            let mut cov = vec![0.0f32; sw];
            let on = |acc: i32| if even_odd { acc & 1 != 0 } else { acc != 0 };
            for dy in 0..sh {
                cov.fill(0.0);
                for k in 0..sub_y {
                    let y = (sy0 + dy) as f64 + (k as f64 + 0.5) / sub_y as f64;
                    for &ei in idxs {
                        let e = &edges[ei as usize];
                        if y < e.y0 || y >= e.y1 {
                            continue;
                        }
                        let rel = (e.x0 + (y - e.y0) * e.inv_slope - x_min_f) * sx_f + 0.5;
                        if rel < max_rel {
                            let slot = if rel <= 0.0 { 0 } else { rel as usize };
                            deltas[slot] += if even_odd { 1 } else { e.dir };
                            let px = slot / sub_x;
                            let local = slot - px * sub_x;
                            mask[px * words + local / 64] |= 1u64 << (local % 64);
                            touched[px] = true;
                        }
                    }
                    let mut acc = 0i32;
                    for px in 0..sw {
                        if !touched[px] {
                            if on(acc) {
                                cov[px] += sub_x as f32;
                            }
                            continue;
                        }
                        touched[px] = false;
                        let base = px * sub_x;
                        let mut pos = 0usize;
                        let mut hits = 0usize;
                        for wi in 0..words {
                            let mut bits = std::mem::take(&mut mask[px * words + wi]);
                            while bits != 0 {
                                let local = wi * 64 + bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                if on(acc) {
                                    hits += local - pos;
                                }
                                acc += std::mem::take(&mut deltas[base + local]);
                                pos = local;
                            }
                        }
                        if on(acc) {
                            hits += sub_x - pos;
                        }
                        cov[px] += hits as f32;
                    }
                }
                for c in cov.iter_mut() {
                    *c *= norm;
                }
                let row_data = &mut strip_data[dy * w * 4..(dy + 1) * w * 4];
                composite_row_cov(
                    sy0 + dy, w, x_min, &cov, row_data, clip_slice, color_rgb, alpha, blend_mode, knockout,
                    backdrop, None, None,
                );
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_edges_ex(
        &mut self,
        edges: &[Edge],
        x_min: usize,
        x_max: usize,
        y_min: usize,
        y_max: usize,
        rule: FillRule,
        color_rgb: [f32; 3],
        alpha: f32,
        blend_mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
        backdrop: Option<&Pixmap>,
        mut group_alpha: Option<&mut [u8]>,
        mut group_shape: Option<&mut [u8]>,
        transpose: Option<&dyn Fn() -> Vec<Edge>>,
    ) {
        let w = self.width as usize;
        let track_group = group_alpha.is_some() || group_shape.is_some();
        let row_count = y_max - y_min;
        let clip_slice = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_max, y_max));

        // Massive paths (e.g. millions of sub-pixel slivers): bucket edges into strips once and count the exact
        // winding at many samples per pixel, so overlapping or repeated subpaths still follow the fill rule.
        if !track_group && fill_uses_fine(edges.len(), row_count) {
            self.fill_edges_fine(
                edges, x_min, x_max, y_min, y_max, rule, color_rgb, alpha, blend_mode, clip_slice, knockout,
                backdrop, transpose,
            );
            return;
        }

        const BAND_H: usize = 16;
        let order = ActiveEdges::sorted_order(edges);

        let start_byte = y_min * w * 4;
        let end_byte = y_max * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        // With the active-edge list a row costs about its width plus the edges crossing it, so
        // small shapes (glyphs, stroked glyph outlines) finish faster than a thread-pool round trip.
        // Rows only visit the span their edges reach, so a long thin diagonal shape costs about its
        // area plus its edges' extent, not its bounding box.
        let big_enough = fill_is_big(row_count, x_max - x_min) && edges_work_estimate(edges) >= 32_768.0;
        let parallel = !track_group && big_enough;
        let group_fits = |g: &Option<&mut [u8]>| g.as_ref().map_or(true, |s| s.len() >= y_max * w);
        let parallel_group = track_group && big_enough && group_fits(&group_alpha) && group_fits(&group_shape);
        if parallel {
            slice
                .par_chunks_mut(w * 4 * BAND_H)
                .enumerate()
                .for_each(|(bi, band_data)| {
                    let mut cov = vec![0.0f32; x_max - x_min];
                    let mut xings = Vec::with_capacity(64);
                    let mut active = ActiveEdges::new(edges, &order, y_min + bi * BAND_H);
                    for (dy, row_data) in band_data.chunks_mut(w * 4).enumerate() {
                        let y = y_min + bi * BAND_H + dy;
                        let idx = active.advance(y);
                        let (lo, hi) = row_edge_span(edges, idx, y, x_min, x_max);
                        if lo >= hi {
                            continue;
                        }
                        let cov = &mut cov[lo - x_min..hi - x_min];
                        cov.fill(0.0);
                        rasterize_row_coverage_indexed(edges, idx, y, lo, hi, rule, cov, &mut xings);
                        composite_row_cov(
                            y,
                            w,
                            lo,
                            cov,
                            row_data,
                            clip_slice,
                            color_rgb,
                            alpha,
                            blend_mode,
                            knockout,
                            backdrop,
                            None,
                            None,
                        );
                    }
                });
        } else if parallel_group {
            fn bands(g: Option<&mut [u8]>, lo: usize, hi: usize, band: usize, n: usize) -> Vec<Option<&mut [u8]>> {
                match g {
                    Some(g) => g[lo..hi].chunks_mut(band).map(Some).collect(),
                    None => (0..n).map(|_| None).collect(),
                }
            }
            let n_bands = row_count.div_ceil(BAND_H);
            let ga_bands = bands(group_alpha.as_deref_mut(), y_min * w, y_max * w, w * BAND_H, n_bands);
            let gs_bands = bands(group_shape.as_deref_mut(), y_min * w, y_max * w, w * BAND_H, n_bands);
            slice
                .par_chunks_mut(w * 4 * BAND_H)
                .zip(ga_bands.into_par_iter())
                .zip(gs_bands.into_par_iter())
                .enumerate()
                .for_each(|(bi, ((band_data, mut ga_band), mut gs_band))| {
                    let mut cov = vec![0.0f32; x_max - x_min];
                    let mut xings = Vec::with_capacity(64);
                    let mut active = ActiveEdges::new(edges, &order, y_min + bi * BAND_H);
                    for (dy, row_data) in band_data.chunks_mut(w * 4).enumerate() {
                        let y = y_min + bi * BAND_H + dy;
                        let idx = active.advance(y);
                        let (lo, hi) = row_edge_span(edges, idx, y, x_min, x_max);
                        if lo >= hi {
                            continue;
                        }
                        let cov = &mut cov[lo - x_min..hi - x_min];
                        cov.fill(0.0);
                        rasterize_row_coverage_indexed(edges, idx, y, lo, hi, rule, cov, &mut xings);
                        let ga_row = ga_band.as_deref_mut().map(|g| &mut g[dy * w..(dy + 1) * w]);
                        let gs_row = gs_band.as_deref_mut().map(|g| &mut g[dy * w..(dy + 1) * w]);
                        composite_row_cov(
                            y,
                            w,
                            lo,
                            cov,
                            row_data,
                            clip_slice,
                            color_rgb,
                            alpha,
                            blend_mode,
                            knockout,
                            backdrop,
                            ga_row,
                            gs_row,
                        );
                    }
                });
        } else {
            let mut cov = vec![0.0f32; x_max - x_min];
            let mut xings = Vec::with_capacity(32);
            let mut active = ActiveEdges::new(edges, &order, y_min);
            for (dy, row_data) in slice.chunks_mut(w * 4).enumerate() {
                let y = y_min + dy;
                let row_off = y * w;
                let idx = active.advance(y);
                let (lo, hi) = row_edge_span(edges, idx, y, x_min, x_max);
                if lo >= hi {
                    continue;
                }
                let cov = &mut cov[lo - x_min..hi - x_min];
                cov.fill(0.0);
                rasterize_row_coverage_indexed(edges, idx, y, lo, hi, rule, cov, &mut xings);
                let ga_row = group_alpha
                    .as_deref_mut()
                    .and_then(|s| s.get_mut(row_off..row_off + w));
                let gs_row = group_shape
                    .as_deref_mut()
                    .and_then(|s| s.get_mut(row_off..row_off + w));
                composite_row_cov(
                    y,
                    w,
                    lo,
                    cov,
                    row_data,
                    clip_slice,
                    color_rgb,
                    alpha,
                    blend_mode,
                    knockout,
                    backdrop,
                    ga_row,
                    gs_row,
                );
            }
        }
    }

    /// Adds `src`, box-downsampled by `k` per axis, at `(x, y)` as premultiplied colour, for content
    /// whose coverage is disjoint from what is already there (abutting pattern cells): shared
    /// anti-aliased edges then sum to full coverage.
    pub fn add_disjoint_at(&mut self, src: &Pixmap, x: u32, y: u32, k: usize) {
        let k = k.max(1);
        let dw = self.width as usize;
        let sw = src.width as usize;
        let (x, y) = (x as usize, y as usize);
        let cols = (sw / k).min(dw.saturating_sub(x));
        let rows = (src.height as usize / k).min((self.height as usize).saturating_sub(y));
        let inv = 1.0 / (k * k) as f32;
        for r in 0..rows {
            let d_off = ((y + r) * dw + x) * 4;
            let d_row = &mut self.data[d_off..d_off + cols * 4];
            for (c, d) in d_row.chunks_exact_mut(4).enumerate() {
                let mut acc = [0.0f32; 4];
                for sy in r * k..(r + 1) * k {
                    let row = &src.data[(sy * sw + c * k) * 4..(sy * sw + (c + 1) * k) * 4];
                    for s in row.chunks_exact(4) {
                        let a = s[3] as f32;
                        acc[0] += s[0] as f32 * a;
                        acc[1] += s[1] as f32 * a;
                        acc[2] += s[2] as f32 * a;
                        acc[3] += a;
                    }
                }
                if acc[3] <= 0.0 {
                    continue;
                }
                let da = d[3] as f32;
                let sa = acc[3] * inv;
                let tot = sa + da;
                for i in 0..3 {
                    d[i] = ((acc[i] * inv + d[i] as f32 * da) / tot + 0.5).min(255.0) as u8;
                }
                d[3] = (tot + 0.5).min(255.0) as u8;
            }
        }
    }

    /// Composite another same-sized pixmap (e.g. an isolated transparency group) over `self`.
    pub fn composite_over(&mut self, src: &Pixmap, alpha: f32, mode: BlendMode, clip: Option<&ClipMask>) {
        if self.width != src.width || self.height != src.height {
            return;
        }
        self.composite_over_at(src, 0, 0, alpha, mode, clip);
    }

    /// Composite a smaller pixmap `src` onto `self` starting at `(dst_x, dst_y)`,
    /// clipping to `self` bounds and multiplying source alpha by `alpha` and `clip`.
    /// Parallel fixed-point integer Porter-Duff SrcOver tiling composite for non-overlapping
    /// integer-step patterns (`tw <= step_w && th <= step_h`, Normal blend, no knockout/group alpha).
    /// Composites `tile` directly onto `self` over `[mx0..mx1, my0..my1)` without allocating an
    /// intermediate full-ROI `Pixmap`.
    #[allow(clippy::too_many_arguments)]
    pub fn composite_tiled_integer_over(
        &mut self,
        tile: &Pixmap,
        bx0: i64,
        by0: i64,
        step_w: i64,
        step_h: i64,
        mx0: u32,
        my0: u32,
        mx1: u32,
        my1: u32,
        paint_alpha: f32,
        mask: &ClipMask,
    ) {
        if mx0 >= mx1 || my0 >= my1 || paint_alpha <= 0.0 || step_w <= 0 || step_h <= 0 {
            return;
        }
        let mx0_u = (mx0 as usize).min(self.width as usize);
        let my0_u = (my0 as usize).min(self.height as usize);
        let mx1_u = (mx1 as usize).min(self.width as usize);
        let my1_u = (my1 as usize).min(self.height as usize);
        if mx0_u >= mx1_u || my0_u >= my1_u {
            return;
        }
        let roi_w = mx1_u - mx0_u;
        let roi_h = my1_u - my0_u;
        let dw = self.width as usize;
        let tw = tile.width as usize;
        let th = tile.height as usize;
        let step_w_u = step_w as usize;
        let clip_ref = mask.clip_ref(mx0_u, my0_u, mx1_u, my1_u);
        let clip_is_none = clip_ref.is_none();
        let full_alpha = paint_alpha >= 0.999;
        let a_scale = (paint_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let tile_data = tile.data.as_slice();
        let tx_start = (mx0_u as i64 - bx0).rem_euclid(step_w) as usize;

        let blend_row = |ry: usize, dst_row: &mut [u8]| {
            let dy = my0_u + ry;
            let ty = (dy as i64 - by0).rem_euclid(step_h) as usize;
            if ty >= th {
                return;
            }
            let src_row_off = ty * tw;
            let dst_row_off = dy * dw;
            let mut tx = tx_start;
            for x in mx0_u..mx1_u {
                if tx < tw {
                    let soff = (src_row_off + tx) * 4;
                    let sa0 = tile_data[soff + 3];
                    if sa0 != 0 {
                        let ca = if clip_is_none {
                            255u8
                        } else {
                            clip_ref.at(dst_row_off, x, dy)
                        };
                        if ca != 0 {
                            let mut a = sa0 as u32;
                            if !full_alpha {
                                a = (a * a_scale + 127) / 255;
                            }
                            if ca != 255 {
                                a = (a * ca as u32 + 127) / 255;
                            }
                            if a != 0 {
                                let doff = x * 4;
                                if a >= 255 {
                                    dst_row[doff..doff + 4]
                                        .copy_from_slice(&tile_data[soff..soff + 4]);
                                    dst_row[doff + 3] = 255;
                                } else {
                                    let da = dst_row[doff + 3] as u32;
                                    if da == 255 {
                                        let inv = 255 - a;
                                        dst_row[doff] = ((tile_data[soff] as u32 * a
                                            + dst_row[doff] as u32 * inv
                                            + 127)
                                            / 255)
                                            as u8;
                                        dst_row[doff + 1] = ((tile_data[soff + 1] as u32 * a
                                            + dst_row[doff + 1] as u32 * inv
                                            + 127)
                                            / 255)
                                            as u8;
                                        dst_row[doff + 2] = ((tile_data[soff + 2] as u32 * a
                                            + dst_row[doff + 2] as u32 * inv
                                            + 127)
                                            / 255)
                                            as u8;
                                        dst_row[doff + 3] = 255;
                                    } else if da == 0 {
                                        dst_row[doff] = tile_data[soff];
                                        dst_row[doff + 1] = tile_data[soff + 1];
                                        dst_row[doff + 2] = tile_data[soff + 2];
                                        dst_row[doff + 3] = a as u8;
                                    } else {
                                        let dw_a = (da * (255 - a) + 127) / 255;
                                        let out_a = (a + dw_a).max(1);
                                        let half = out_a >> 1;
                                        dst_row[doff] = ((tile_data[soff] as u32 * a
                                            + dst_row[doff] as u32 * dw_a
                                            + half)
                                            / out_a)
                                            .min(255)
                                            as u8;
                                        dst_row[doff + 1] = ((tile_data[soff + 1] as u32 * a
                                            + dst_row[doff + 1] as u32 * dw_a
                                            + half)
                                            / out_a)
                                            .min(255)
                                            as u8;
                                        dst_row[doff + 2] = ((tile_data[soff + 2] as u32 * a
                                            + dst_row[doff + 2] as u32 * dw_a
                                            + half)
                                            / out_a)
                                            .min(255)
                                            as u8;
                                        dst_row[doff + 3] = out_a.min(255) as u8;
                                    }
                                }
                            }
                        }
                    }
                }
                tx += 1;
                if tx == step_w_u {
                    tx = 0;
                }
            }
        };

        let slice = &mut self.data[my0_u * dw * 4..my1_u * dw * 4];
        if roi_h >= 32 && roi_w * roi_h >= 16_384 {
            slice
                .par_chunks_mut(dw * 4)
                .enumerate()
                .for_each(|(ry, row)| blend_row(ry, row));
        } else {
            for (ry, row) in slice.chunks_mut(dw * 4).enumerate() {
                blend_row(ry, row);
            }
        }
    }

    /// Parallel fixed-point integer Porter-Duff SrcOver with two independent clips (e.g.
    /// `gstate.clip` + `gstate.smask`), avoiding full-page clip-mask intersection allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn composite_over_at_dual_clip(
        &mut self,
        src: &Pixmap,
        dst_x: u32,
        dst_y: u32,
        alpha: f32,
        clip1: Option<&ClipMask>,
        clip2: Option<&ClipMask>,
    ) {
        if dst_x >= self.width || dst_y >= self.height || alpha <= 0.0 {
            return;
        }
        let copy_w = src.width.min(self.width - dst_x) as usize;
        let copy_h = src.height.min(self.height - dst_y) as usize;
        let dw = self.width as usize;
        let sw = src.width as usize;
        let dx0 = dst_x as usize;
        let dy0 = dst_y as usize;
        let c1 = clip1.map_or(ClipRef::None, |c| c.clip_ref(dx0, dy0, dx0 + copy_w, dy0 + copy_h));
        let c2 = clip2.map_or(ClipRef::None, |c| c.clip_ref(dx0, dy0, dx0 + copy_w, dy0 + copy_h));
        let c1_none = c1.is_none();
        let c2_none = c2.is_none();
        let a_scale = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let full_alpha = alpha >= 0.999;
        let src_data = src.data.as_slice();
        let blend_row = |sy: usize, dst_row: &mut [u8]| {
            let dy = dy0 + sy;
            let dst_row_off = dy * dw;
            let src_row_off = sy * sw;
            for sx in 0..copy_w {
                let soff = (src_row_off + sx) * 4;
                let sa0 = src_data[soff + 3];
                if sa0 == 0 {
                    continue;
                }
                let dx = dx0 + sx;
                let ca1 = if c1_none { 255u8 } else { c1.at(dst_row_off, dx, dy) };
                if ca1 == 0 {
                    continue;
                }
                let ca2 = if c2_none { 255u8 } else { c2.at(dst_row_off, dx, dy) };
                if ca2 == 0 {
                    continue;
                }
                let mut a = sa0 as u32;
                if !full_alpha {
                    a = (a * a_scale + 127) / 255;
                }
                if ca1 != 255 {
                    a = (a * ca1 as u32 + 127) / 255;
                }
                if ca2 != 255 {
                    a = (a * ca2 as u32 + 127) / 255;
                }
                if a == 0 {
                    continue;
                }
                let doff = dx * 4;
                if a >= 255 {
                    dst_row[doff..doff + 4].copy_from_slice(&src_data[soff..soff + 4]);
                    dst_row[doff + 3] = 255;
                } else {
                    let da = dst_row[doff + 3] as u32;
                    if da == 255 {
                        let inv = 255 - a;
                        dst_row[doff] =
                            ((src_data[soff] as u32 * a + dst_row[doff] as u32 * inv + 127) / 255) as u8;
                        dst_row[doff + 1] =
                            ((src_data[soff + 1] as u32 * a + dst_row[doff + 1] as u32 * inv + 127) / 255) as u8;
                        dst_row[doff + 2] =
                            ((src_data[soff + 2] as u32 * a + dst_row[doff + 2] as u32 * inv + 127) / 255) as u8;
                        dst_row[doff + 3] = 255;
                    } else if da == 0 {
                        dst_row[doff] = src_data[soff];
                        dst_row[doff + 1] = src_data[soff + 1];
                        dst_row[doff + 2] = src_data[soff + 2];
                        dst_row[doff + 3] = a as u8;
                    } else {
                        let dw_a = (da * (255 - a) + 127) / 255;
                        let out_a = (a + dw_a).max(1);
                        let half = out_a >> 1;
                        dst_row[doff] =
                            ((src_data[soff] as u32 * a + dst_row[doff] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[doff + 1] =
                            ((src_data[soff + 1] as u32 * a + dst_row[doff + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[doff + 2] =
                            ((src_data[soff + 2] as u32 * a + dst_row[doff + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                        dst_row[doff + 3] = out_a.min(255) as u8;
                    }
                }
            }
        };
        let slice = &mut self.data[dy0 * dw * 4..(dy0 + copy_h) * dw * 4];
        if copy_h >= 32 && copy_w * copy_h >= 16_384 {
            slice
                .par_chunks_mut(dw * 4)
                .enumerate()
                .for_each(|(sy, row)| blend_row(sy, row));
        } else {
            for (sy, row) in slice.chunks_mut(dw * 4).enumerate() {
                blend_row(sy, row);
            }
        }
    }

    pub fn composite_over_at(
        &mut self,
        src: &Pixmap,
        dst_x: u32,
        dst_y: u32,
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        self.composite_over_at_ex(src, dst_x, dst_y, alpha, mode, clip, false, None, None, None, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn composite_over_at_ex(
        &mut self,
        src: &Pixmap,
        dst_x: u32,
        dst_y: u32,
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
        knockout: bool,
        backdrop: Option<&Pixmap>,
        src_shape: Option<&[u8]>,
        mut dst_group_alpha: Option<&mut [u8]>,
        mut dst_group_shape: Option<&mut [u8]>,
    ) {
        if dst_x >= self.width || dst_y >= self.height || (!knockout && alpha <= 0.0 && dst_group_shape.is_none()) {
            return;
        }
        let copy_w = src.width.min(self.width - dst_x) as usize;
        let copy_h = src.height.min(self.height - dst_y) as usize;
        let dw = self.width as usize;
        let sw = src.width as usize;
        let clip_ref = clip.map_or(ClipRef::None, |c| {
            c.clip_ref(
                dst_x as usize,
                dst_y as usize,
                dst_x as usize + copy_w,
                dst_y as usize + copy_h,
            )
        });

        // Fast parallel fixed-point integer Porter-Duff SrcOver for Normal blend groups/patterns.
        if !knockout
            && mode == BlendMode::Normal
            && dst_group_alpha.is_none()
            && dst_group_shape.is_none()
        {
            let a_scale = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let full_alpha = alpha >= 0.999;
            let src_data = src.data.as_slice();
            let dx0 = dst_x as usize;
            let dy0 = dst_y as usize;
            let blend_row = |sy: usize, dst_row: &mut [u8]| {
                let dy = dy0 + sy;
                let dst_row_off = dy * dw;
                let src_row_off = sy * sw;
                for sx in 0..copy_w {
                    let soff = (src_row_off + sx) * 4;
                    let sa0 = src_data[soff + 3];
                    if sa0 == 0 {
                        continue;
                    }
                    let dx = dx0 + sx;
                    let ca = clip_ref.at(dst_row_off, dx, dy);
                    if ca == 0 {
                        continue;
                    }
                    let mut a = sa0 as u32;
                    if !full_alpha {
                        a = (a * a_scale + 127) / 255;
                    }
                    if ca != 255 {
                        a = (a * ca as u32 + 127) / 255;
                    }
                    if a == 0 {
                        continue;
                    }
                    let doff = dx * 4;
                    if a >= 255 {
                        dst_row[doff..doff + 4].copy_from_slice(&src_data[soff..soff + 4]);
                        dst_row[doff + 3] = 255;
                    } else {
                        let da = dst_row[doff + 3] as u32;
                        if da == 255 {
                            let inv = 255 - a;
                            dst_row[doff] =
                                ((src_data[soff] as u32 * a + dst_row[doff] as u32 * inv + 127) / 255) as u8;
                            dst_row[doff + 1] =
                                ((src_data[soff + 1] as u32 * a + dst_row[doff + 1] as u32 * inv + 127) / 255) as u8;
                            dst_row[doff + 2] =
                                ((src_data[soff + 2] as u32 * a + dst_row[doff + 2] as u32 * inv + 127) / 255) as u8;
                            dst_row[doff + 3] = 255;
                        } else if da == 0 {
                            dst_row[doff] = src_data[soff];
                            dst_row[doff + 1] = src_data[soff + 1];
                            dst_row[doff + 2] = src_data[soff + 2];
                            dst_row[doff + 3] = a as u8;
                        } else {
                            let dw_a = (da * (255 - a) + 127) / 255;
                            let out_a = (a + dw_a).max(1);
                            let half = out_a >> 1;
                            dst_row[doff] =
                                ((src_data[soff] as u32 * a + dst_row[doff] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[doff + 1] =
                                ((src_data[soff + 1] as u32 * a + dst_row[doff + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[doff + 2] =
                                ((src_data[soff + 2] as u32 * a + dst_row[doff + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                            dst_row[doff + 3] = out_a.min(255) as u8;
                        }
                    }
                }
            };
            let slice = &mut self.data[dy0 * dw * 4..(dy0 + copy_h) * dw * 4];
            if copy_h >= 32 && copy_w * copy_h >= 16_384 {
                slice
                    .par_chunks_mut(dw * 4)
                    .enumerate()
                    .for_each(|(sy, row)| blend_row(sy, row));
            } else {
                for (sy, row) in slice.chunks_mut(dw * 4).enumerate() {
                    blend_row(sy, row);
                }
            }
            return;
        }

        let src_data = src.data.as_slice();
        let blend_row = |sy: usize,
                         dst_row: &mut [u8],
                         mut dga_row: Option<&mut [u8]>,
                         mut dgs_row: Option<&mut [u8]>| {
            let dy = dst_y as usize + sy;
            let dst_row_off = dy * dw;
            let src_row_off = sy * sw;
            for sx in 0..copy_w {
                let soff = (src_row_off + sx) * 4;
                let dx = dst_x as usize + sx;
                let ca = clip_ref.at(dst_row_off, dx, dy) as f32 / 255.0;
                if ca <= 0.0005 {
                    continue;
                }
                let shape_s = src_shape
                    .map(|s| s[src_row_off + sx] as f32 / 255.0)
                    .unwrap_or_else(|| src_data[soff + 3] as f32 / 255.0);
                let m = (shape_s * ca).clamp(0.0, 1.0);
                let sa = ((src_data[soff + 3] as f32 / 255.0) * alpha).clamp(0.0, 1.0);
                let eff_a = sa * ca;

                if m > 0.0005 {
                    if let Some(ref mut dgs) = dgs_row {
                        let idx = dx;
                        let old_f = dgs[idx] as f32 / 255.0;
                        let new_f = old_f + m - old_f * m;
                        dgs[idx] = (new_f * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }
                if eff_a > 0.0005 {
                    if let Some(ref mut dga) = dga_row {
                        let idx = dx;
                        let old_a = dga[idx] as f32 / 255.0;
                        let new_a = old_a + eff_a - old_a * eff_a;
                        dga[idx] = (new_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }

                let doff = dx * 4;
                let bdoff = (dst_row_off + dx) * 4;
                let srgb = [
                    src_data[soff] as f32 / 255.0,
                    src_data[soff + 1] as f32 / 255.0,
                    src_data[soff + 2] as f32 / 255.0,
                ];
                if knockout {
                    if m <= 0.0005 {
                        continue;
                    }
                    let c_eff = if mode != BlendMode::Normal {
                        if let Some(bd) = backdrop {
                            if bdoff + 3 < bd.data.len() {
                                let ba = bd.data[bdoff + 3] as f32 / 255.0;
                                if ba > 0.0005 {
                                    let brgb = [
                                        bd.data[bdoff] as f32 / 255.0,
                                        bd.data[bdoff + 1] as f32 / 255.0,
                                        bd.data[bdoff + 2] as f32 / 255.0,
                                    ];
                                    let bl = mode.apply_rgb(brgb, srgb);
                                    let inv_ba = 1.0 - ba;
                                    [
                                        inv_ba * srgb[0] + ba * bl[0],
                                        inv_ba * srgb[1] + ba * bl[1],
                                        inv_ba * srgb[2] + ba * bl[2],
                                    ]
                                } else {
                                    srgb
                                }
                            } else {
                                srgb
                            }
                        } else {
                            srgb
                        }
                    } else {
                        srgb
                    };
                    let dst_a = dst_row[doff + 3] as f32 / 255.0;
                    let inv = 1.0 - m;
                    let out_a = inv * dst_a + eff_a;
                    if out_a <= 1e-6 {
                        dst_row[doff] = 0;
                        dst_row[doff + 1] = 0;
                        dst_row[doff + 2] = 0;
                        dst_row[doff + 3] = 0;
                    } else {
                        let w_src = eff_a / out_a;
                        let w_dst = (inv * dst_a) / out_a;
                        dst_row[doff] = ((c_eff[0] * w_src
                            + (dst_row[doff] as f32 / 255.0) * w_dst)
                            * 255.0
                            + 0.5)
                            .clamp(0.0, 255.0) as u8;
                        dst_row[doff + 1] = ((c_eff[1] * w_src
                            + (dst_row[doff + 1] as f32 / 255.0) * w_dst)
                            * 255.0
                            + 0.5)
                            .clamp(0.0, 255.0) as u8;
                        dst_row[doff + 2] = ((c_eff[2] * w_src
                            + (dst_row[doff + 2] as f32 / 255.0) * w_dst)
                            * 255.0
                            + 0.5)
                            .clamp(0.0, 255.0) as u8;
                        dst_row[doff + 3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                } else {
                    if eff_a <= 0.0005 {
                        continue;
                    }
                    let bd = [
                        dst_row[doff] as f32 / 255.0,
                        dst_row[doff + 1] as f32 / 255.0,
                        dst_row[doff + 2] as f32 / 255.0,
                        dst_row[doff + 3] as f32 / 255.0,
                    ];
                    let out = blend_pixel(bd, srgb, eff_a, mode);
                    dst_row[doff] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    dst_row[doff + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    dst_row[doff + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    dst_row[doff + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
            }
        };
        let rows = &mut self.data[dst_y as usize * dw * 4..(dst_y as usize + copy_h) * dw * 4];
        let ga_rows: Vec<Option<&mut [u8]>> = match dst_group_alpha.as_deref_mut() {
            Some(g) if g.len() >= (dst_y as usize + copy_h) * dw => g
                [dst_y as usize * dw..(dst_y as usize + copy_h) * dw]
                .chunks_mut(dw)
                .map(Some)
                .collect(),
            _ => (0..copy_h).map(|_| None).collect(),
        };
        let gs_rows: Vec<Option<&mut [u8]>> = match dst_group_shape.as_deref_mut() {
            Some(g) if g.len() >= (dst_y as usize + copy_h) * dw => g
                [dst_y as usize * dw..(dst_y as usize + copy_h) * dw]
                .chunks_mut(dw)
                .map(Some)
                .collect(),
            _ => (0..copy_h).map(|_| None).collect(),
        };
        if copy_h >= 32 && copy_w * copy_h >= 16_384 {
            rows.par_chunks_mut(dw * 4)
                .zip(ga_rows.into_par_iter())
                .zip(gs_rows.into_par_iter())
                .enumerate()
                .for_each(|(sy, ((row, ga), gs))| blend_row(sy, row, ga, gs));
        } else {
            for (sy, ((row, ga), gs)) in rows.chunks_mut(dw * 4).zip(ga_rows).zip(gs_rows).enumerate() {
                blend_row(sy, row, ga, gs);
            }
        }
    }

    /// Blit `src` over `self` at signed offset `(dst_x, dst_y)` using Normal blend and alpha 1.0.
    pub fn blit_over_signed(&mut self, src: &Pixmap, dst_x: i64, dst_y: i64) {
        let dw = self.width as i64;
        let dh = self.height as i64;
        let sw = src.width as i64;
        let sh = src.height as i64;
        let x0 = dst_x.max(0);
        let y0 = dst_y.max(0);
        let x1 = (dst_x + sw).min(dw);
        let y1 = (dst_y + sh).min(dh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let d_stride = self.width as usize;
        let s_stride = src.width as usize;
        for dy in y0..y1 {
            let sy = (dy - dst_y) as usize;
            let dst_row = dy as usize * d_stride;
            let src_row = sy * s_stride;
            for dx in x0..x1 {
                let sx = (dx - dst_x) as usize;
                let soff = (src_row + sx) * 4;
                let sa_u8 = src.data[soff + 3];
                if sa_u8 == 0 {
                    continue;
                }
                let doff = (dst_row + dx as usize) * 4;
                if sa_u8 == 255 {
                    self.data[doff..doff + 4].copy_from_slice(&src.data[soff..soff + 4]);
                    continue;
                }
                let bd = [
                    self.data[doff] as f32 / 255.0,
                    self.data[doff + 1] as f32 / 255.0,
                    self.data[doff + 2] as f32 / 255.0,
                    self.data[doff + 3] as f32 / 255.0,
                ];
                let srgb = [
                    src.data[soff] as f32 / 255.0,
                    src.data[soff + 1] as f32 / 255.0,
                    src.data[soff + 2] as f32 / 255.0,
                ];
                let sa = sa_u8 as f32 / 255.0;
                let out = blend_pixel(bd, srgb, sa, BlendMode::Normal);
                self.data[doff] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// Draw an RGBA8 image mapped from unit square `[0,1]x[0,1]` via `mat` (device space).
    /// Note: PDF images have row 0 at y=1 and row H-1 at y=0.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_image(
        &mut self,
        img_w: u32,
        img_h: u32,
        img_rgba: &[u8],
        mat: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        self.draw_image_with_mask(img_w, img_h, img_rgba, mat, alpha, mode, clip, None);
    }

    /// Draw an image with an optional independent-resolution 8-bit alpha mask (`mascara_fina`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_image_with_mask(
        &mut self,
        img_w: u32,
        img_h: u32,
        img_rgba: &[u8],
        mat: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
        hi_mask: Option<(u32, u32, &[u8])>,
    ) {
        if img_w == 0 || img_h == 0 || alpha <= 0.0 {
            return;
        }
        let mut mat = mat;
        if mat[1].abs() < 1e-6 && mat[2].abs() < 1e-6 {
            let dw = mat[0].abs();
            if dw > 1e-6 && dw < 0.65 {
                let new_m0 = mat[0].signum() * 0.65;
                mat[4] += (mat[0] - new_m0) * 0.5;
                mat[0] = new_m0;
            }
            let dh = mat[3].abs();
            if dh > 1e-6 && dh < 0.65 {
                let new_m3 = mat[3].signum() * 0.65;
                mat[5] += (mat[3] - new_m3) * 0.5;
                mat[3] = new_m3;
            }
        }
        let Some(inv) = mat_invert(mat) else {
            return;
        };
        let corners = [
            mat_transform_point(mat, 0.0, 0.0),
            mat_transform_point(mat, 1.0, 0.0),
            mat_transform_point(mat, 1.0, 1.0),
            mat_transform_point(mat, 0.0, 1.0),
        ];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (cx, cy) in corners {
            min_x = min_x.min(cx);
            min_y = min_y.min(cy);
            max_x = max_x.max(cx);
            max_y = max_y.max(cy);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let x0 = (min_x.floor() as isize).clamp(0, w as isize) as usize;
        let x1 = (max_x.ceil() as isize).clamp(0, w as isize) as usize;
        let y0 = (min_y.floor() as isize).clamp(0, h as isize) as usize;
        let y1 = (max_y.ceil() as isize).clamp(0, h as isize) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let iw = img_w as usize;
        let ih = img_h as usize;
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(x0, y0, x1, y1));

        // Compute source pixel footprint per device pixel to enable box area-averaging
        // when downscaling (prevents aliasing/moiré on downscaled 1-bit masks and bitmaps).
        let src_dx = (inv[0].abs() + inv[2].abs()) * iw as f64;
        let src_dy = (inv[1].abs() + inv[3].abs()) * ih as f64;
        let downscale = (src_dx > 1.02 || src_dy > 1.02) && iw > 1 && ih > 1;
        let half_du = 0.5 * (inv[0].abs() + inv[2].abs());
        let half_dv = 0.5 * (inv[1].abs() + inv[3].abs());
        let mask_downscale = hi_mask.is_some_and(|(mw, mh, _)| {
            let mdx = (inv[0].abs() + inv[2].abs()) * mw as f64;
            let mdy = (inv[1].abs() + inv[3].abs()) * mh as f64;
            (mdx > 1.02 || mdy > 1.02) && mw > 1 && mh > 1
        });

        let start_byte = y0 * w * 4;
        let end_byte = y1 * w * 4;
        let slice = &mut self.data[start_byte..end_byte];

        // Fast integer fixed-point nearest-neighbor Normal-blend path (e.g. 4K scanned PDFs,
        // JPX SMask upscales, and opaque photos without downscaling or hi_mask).
        // A rotated or skewed upscaled image has slanted texel edges: area-sample those pixels
        // (axis-aligned and quarter-turn images keep single nearest-texel samples).
        let tilted_up = !downscale
            && (inv[0].abs().min(inv[2].abs()) > 1e-6 * (inv[0].abs() + inv[2].abs())
                || inv[1].abs().min(inv[3].abs()) > 1e-6 * (inv[1].abs() + inv[3].abs()));
        if !downscale && hi_mask.is_none() && mode == BlendMode::Normal && !tilted_up {
            let clip_is_none = clip_ref.is_none();
            let full_alpha = alpha >= 0.999;
            let a_scale = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let axis_aligned = inv[1].abs() < 1e-12 && inv[2].abs() < 1e-12;
            let iw_f = iw as f64;
            let ih_f = ih as f64;
            let paint_fast_row = |dy: usize, row_data: &mut [u8]| {
                let y = y0 + dy;
                let row_off = y * w;
                let py = y as f64 + 0.5;
                if axis_aligned {
                    let v = inv[3] * py + inv[5];
                    if !(0.0..=1.0).contains(&v) {
                        return;
                    }
                    let sy = (((1.0 - v) * ih_f) as usize).min(ih - 1);
                    let src_row_base = sy * iw;
                    let mut u = inv[0] * (x0 as f64 + 0.5) + inv[4];
                    let du = inv[0];
                    for x in x0..x1 {
                        if (0.0..=1.0).contains(&u) {
                            let sx = ((u * iw_f) as usize).min(iw - 1);
                            let ioff = (src_row_base + sx) * 4;
                            if ioff + 3 < img_rgba.len() {
                                let sa0 = img_rgba[ioff + 3];
                                if sa0 != 0 {
                                    let ca = if clip_is_none { 255u8 } else { clip_ref.at(row_off, x, y) };
                                    if ca != 0 {
                                        let mut a = sa0 as u32;
                                        if !full_alpha {
                                            a = (a * a_scale + 127) / 255;
                                        }
                                        if ca != 255 {
                                            a = (a * ca as u32 + 127) / 255;
                                        }
                                        if a != 0 {
                                            let off = x * 4;
                                            if a >= 255 {
                                                row_data[off..off + 4].copy_from_slice(&img_rgba[ioff..ioff + 4]);
                                                row_data[off + 3] = 255;
                                            } else {
                                                let da = row_data[off + 3] as u32;
                                                if da == 255 {
                                                    let inv_a = 255 - a;
                                                    row_data[off] = ((img_rgba[ioff] as u32 * a + row_data[off] as u32 * inv_a + 127) / 255) as u8;
                                                    row_data[off + 1] = ((img_rgba[ioff + 1] as u32 * a + row_data[off + 1] as u32 * inv_a + 127) / 255) as u8;
                                                    row_data[off + 2] = ((img_rgba[ioff + 2] as u32 * a + row_data[off + 2] as u32 * inv_a + 127) / 255) as u8;
                                                    row_data[off + 3] = 255;
                                                } else if da == 0 {
                                                    row_data[off] = img_rgba[ioff];
                                                    row_data[off + 1] = img_rgba[ioff + 1];
                                                    row_data[off + 2] = img_rgba[ioff + 2];
                                                    row_data[off + 3] = a as u8;
                                                } else {
                                                    let dw_a = (da * (255 - a) + 127) / 255;
                                                    let out_a = (a + dw_a).max(1);
                                                    let half = out_a >> 1;
                                                    row_data[off] = ((img_rgba[ioff] as u32 * a + row_data[off] as u32 * dw_a + half) / out_a).min(255) as u8;
                                                    row_data[off + 1] = ((img_rgba[ioff + 1] as u32 * a + row_data[off + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                                                    row_data[off + 2] = ((img_rgba[ioff + 2] as u32 * a + row_data[off + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                                                    row_data[off + 3] = out_a.min(255) as u8;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        u += du;
                    }
                } else {
                    for x in x0..x1 {
                        let px = x as f64 + 0.5;
                        let (u, v) = mat_transform_point(inv, px, py);
                        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                            continue;
                        }
                        let sx = ((u * iw_f) as usize).min(iw - 1);
                        let sy = (((1.0 - v) * ih_f) as usize).min(ih - 1);
                        let ioff = (sy * iw + sx) * 4;
                        if ioff + 3 >= img_rgba.len() {
                            continue;
                        }
                        let sa0 = img_rgba[ioff + 3];
                        if sa0 == 0 {
                            continue;
                        }
                        let ca = if clip_is_none { 255u8 } else { clip_ref.at(row_off, x, y) };
                        if ca == 0 {
                            continue;
                        }
                        let mut a = sa0 as u32;
                        if !full_alpha {
                            a = (a * a_scale + 127) / 255;
                        }
                        if ca != 255 {
                            a = (a * ca as u32 + 127) / 255;
                        }
                        if a == 0 {
                            continue;
                        }
                        let off = x * 4;
                        if a >= 255 {
                            row_data[off..off + 4].copy_from_slice(&img_rgba[ioff..ioff + 4]);
                            row_data[off + 3] = 255;
                        } else {
                            let da = row_data[off + 3] as u32;
                            if da == 255 {
                                let inv_a = 255 - a;
                                row_data[off] = ((img_rgba[ioff] as u32 * a + row_data[off] as u32 * inv_a + 127) / 255) as u8;
                                row_data[off + 1] = ((img_rgba[ioff + 1] as u32 * a + row_data[off + 1] as u32 * inv_a + 127) / 255) as u8;
                                row_data[off + 2] = ((img_rgba[ioff + 2] as u32 * a + row_data[off + 2] as u32 * inv_a + 127) / 255) as u8;
                                row_data[off + 3] = 255;
                            } else if da == 0 {
                                row_data[off] = img_rgba[ioff];
                                row_data[off + 1] = img_rgba[ioff + 1];
                                row_data[off + 2] = img_rgba[ioff + 2];
                                row_data[off + 3] = a as u8;
                            } else {
                                let dw_a = (da * (255 - a) + 127) / 255;
                                let out_a = (a + dw_a).max(1);
                                let half = out_a >> 1;
                                row_data[off] = ((img_rgba[ioff] as u32 * a + row_data[off] as u32 * dw_a + half) / out_a).min(255) as u8;
                                row_data[off + 1] = ((img_rgba[ioff + 1] as u32 * a + row_data[off + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                                row_data[off + 2] = ((img_rgba[ioff + 2] as u32 * a + row_data[off + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                                row_data[off + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                }
            };
            if y1 - y0 >= 32 && (x1 - x0) * (y1 - y0) >= 16_384 {
                slice
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(dy, row_data)| paint_fast_row(dy, row_data));
            } else {
                for (dy, row_data) in slice.chunks_mut(w * 4).enumerate() {
                    paint_fast_row(dy, row_data);
                }
            }
            return;
        }

        // Axis-aligned downscales: the box filter's source columns and weights depend only on
        // the device column (and its rows only on the device row), so tabulate them once. A
        // quarter-turned image swaps them: the device column picks the source rows.
        let swapped = inv[0] == 0.0 && inv[3] == 0.0;
        let col_tab = (downscale && ((inv[1] == 0.0 && inv[2] == 0.0) || swapped)).then(|| {
            let mut spans = Vec::with_capacity(x1 - x0);
            let mut taps = Vec::new();
            for x in x0..x1 {
                let (u, v) = mat_transform_point(inv, x as f64 + 0.5, 0.0);
                let start = taps.len();
                let one = if swapped {
                    box_taps(v, half_dv, ih, true, &mut taps)
                } else {
                    box_taps(u, half_du, iw, false, &mut taps)
                };
                spans.push((start, taps.len(), one));
            }
            (spans, taps)
        });

        let paint_row = |(dy, row_data): (usize, &mut [u8])| {
                let y = y0 + dy;
                let row_off = y * w;
                let py = y as f64 + 0.5;
                let mut row_taps: Vec<(usize, f32)> = Vec::new();
                let mut row_one = None;
                if col_tab.is_some() {
                    let (u, v) = mat_transform_point(inv, x0 as f64 + 0.5, py);
                    row_one = if swapped {
                        box_taps(u, half_du, iw, false, &mut row_taps)
                    } else {
                        box_taps(v, half_dv, ih, true, &mut row_taps)
                    };
                    if row_one.is_none() {
                        return;
                    }
                }
                for x in x0..x1 {
                    let px = x as f64 + 0.5;
                    let (u, v) = mat_transform_point(inv, px, py);
                    let (sr, sg, sb, sa_img) = if let (Some((spans, taps)), Some(step_y1)) = (&col_tab, row_one) {
                        let (c0, c1, col_one) = spans[x - x0];
                        let Some(step_x1) = col_one else {
                            continue;
                        };
                        let mut acc_r = 0.0f32;
                        let mut acc_g = 0.0f32;
                        let mut acc_b = 0.0f32;
                        let mut acc_a = 0.0f32;
                        let mut total_w = 0.0f32;
                        let (ys, xs) = if swapped { (&taps[c0..c1], &row_taps[..]) } else { (&row_taps[..], &taps[c0..c1]) };
                        for &(sy, wy) in ys {
                            let row_base = sy * iw;
                            for &(sx, wx) in xs {
                                let wt = wx * wy;
                                let ioff = (row_base + sx) * 4;
                                if wt > 0.0 && ioff + 3 < img_rgba.len() {
                                    let a_s = U8_UNIT[img_rgba[ioff + 3] as usize];
                                    let wa = wt * a_s;
                                    acc_r += (U8_UNIT[img_rgba[ioff] as usize]) * wa;
                                    acc_g += (U8_UNIT[img_rgba[ioff + 1] as usize]) * wa;
                                    acc_b += (U8_UNIT[img_rgba[ioff + 2] as usize]) * wa;
                                    acc_a += wa;
                                    total_w += wt;
                                }
                            }
                        }
                        if total_w <= 0.0 || acc_a <= 0.0005 {
                            continue;
                        }
                        let avg_a = if clip.is_some() {
                            acc_a / total_w
                        } else {
                            let foot_area = if step_x1 && step_y1 {
                                ((2.0 * half_du * iw as f64) * (2.0 * half_dv * ih as f64)) as f32
                            } else {
                                total_w
                            };
                            acc_a / foot_area.max(total_w)
                        };
                        (acc_r / acc_a, acc_g / acc_a, acc_b / acc_a, avg_a)
                    } else if downscale {
                        if u + half_du <= 0.0
                            || u - half_du >= 1.0
                            || v + half_dv <= 0.0
                            || v - half_dv >= 1.0
                        {
                            continue;
                        }
                        let u_lo = (u - half_du).max(0.0) * iw as f64;
                        let u_hi = (u + half_du).min(1.0) * iw as f64;
                        let v_lo = (1.0 - (v + half_dv).min(1.0)) * ih as f64;
                        let v_hi = (1.0 - (v - half_dv).max(0.0)) * ih as f64;
                        if u_hi <= u_lo || v_hi <= v_lo {
                            continue;
                        }
                        let u0 = (u_lo.floor() as usize).min(iw - 1);
                        let u1 = (u_hi.ceil() as usize).clamp(u0 + 1, iw);
                        let v0 = (v_lo.floor() as usize).min(ih - 1);
                        let v1 = (v_hi.ceil() as usize).clamp(v0 + 1, ih);
                        let step_x = ((u1 - u0) / 8).max(1);
                        let step_y = ((v1 - v0) / 8).max(1);
                        let mut acc_r = 0.0f32;
                        let mut acc_g = 0.0f32;
                        let mut acc_b = 0.0f32;
                        let mut acc_a = 0.0f32;
                        let mut total_w = 0.0f32;
                        let mut sy = v0;
                        while sy < v1 {
                            let wy = if step_y == 1 {
                                ((sy + 1) as f64).min(v_hi) - (sy as f64).max(v_lo)
                            } else {
                                1.0
                            }
                            .max(0.0) as f32;
                            let row_base = sy * iw;
                            let mut sx = u0;
                            while sx < u1 {
                                let wx = if step_x == 1 {
                                    ((sx + 1) as f64).min(u_hi) - (sx as f64).max(u_lo)
                                } else {
                                    1.0
                                }
                                .max(0.0) as f32;
                                let wt = wx * wy;
                                let ioff = (row_base + sx) * 4;
                                if wt > 0.0 && ioff + 3 < img_rgba.len() {
                                    let a_s = U8_UNIT[img_rgba[ioff + 3] as usize];
                                    let wa = wt * a_s;
                                    acc_r += (U8_UNIT[img_rgba[ioff] as usize]) * wa;
                                    acc_g += (U8_UNIT[img_rgba[ioff + 1] as usize]) * wa;
                                    acc_b += (U8_UNIT[img_rgba[ioff + 2] as usize]) * wa;
                                    acc_a += wa;
                                    total_w += wt;
                                }
                                sx += step_x;
                            }
                            sy += step_y;
                        }
                        if total_w <= 0.0 || acc_a <= 0.0005 {
                            continue;
                        }
                        // Scale coverage by the fraction of the device pixel footprint inside [0,1]^2
                        // for unclipped images (`gigapixel`), but avoid double-attenuating seams
                        // when an explicit clip mask already clips the image boundary (`7188688`).
                        let avg_a = if clip.is_some() {
                            acc_a / total_w
                        } else {
                            let foot_area = if step_x == 1 && step_y == 1 {
                                ((2.0 * half_du * iw as f64) * (2.0 * half_dv * ih as f64)) as f32
                            } else {
                                total_w
                            };
                            acc_a / foot_area.max(total_w)
                        };
                        (acc_r / acc_a, acc_g / acc_a, acc_b / acc_a, avg_a)
                    } else if tilted_up {
                        match sample_tilted_upscale(img_rgba, iw, ih, inv, u, v, half_du, half_dv) {
                            Some(t) => t,
                            None => continue,
                        }
                    } else {
                        if u < 0.0 || u > 1.0 || v < 0.0 || v > 1.0 {
                            continue;
                        }
                        // PDF image coordinates: u=0..1 left-to-right, v=1..0 top-to-bottom.
                        let sx = ((u * iw as f64) as usize).min(iw - 1);
                        let sy = (((1.0 - v) * ih as f64) as usize).min(ih - 1);
                        let ioff = (sy * iw + sx) * 4;
                        if ioff + 3 >= img_rgba.len() {
                            continue;
                        }
                        (
                            U8_UNIT[img_rgba[ioff] as usize],
                            U8_UNIT[img_rgba[ioff + 1] as usize],
                            U8_UNIT[img_rgba[ioff + 2] as usize],
                            U8_UNIT[img_rgba[ioff + 3] as usize],
                        )
                    };
                    let ca = U8_UNIT[clip_ref.at(row_off, x, y) as usize];
                    let mask_a = match hi_mask {
                        Some((mw, mh, mbuf)) if mask_downscale => {
                            let mw_u = mw as usize;
                            let mh_u = mh as usize;
                            let mu_lo = (u - half_du).max(0.0) * mw_u as f64;
                            let mu_hi = (u + half_du).min(1.0) * mw_u as f64;
                            let mv_lo = (1.0 - (v + half_dv).min(1.0)) * mh_u as f64;
                            let mv_hi = (1.0 - (v - half_dv).max(0.0)) * mh_u as f64;
                            let mu0 = (mu_lo.floor() as usize).min(mw_u - 1);
                            let mu1 = (mu_hi.ceil() as usize).clamp(mu0 + 1, mw_u);
                            let mv0 = (mv_lo.floor() as usize).min(mh_u - 1);
                            let mv1 = (mv_hi.ceil() as usize).clamp(mv0 + 1, mh_u);
                            let msx = ((mu1 - mu0) / 8).max(1);
                            let msy = ((mv1 - mv0) / 8).max(1);
                            let mut m_sum = 0.0f32;
                            let mut m_cnt = 0.0f32;
                            let mut my = mv0;
                            while my < mv1 {
                                let mrow = my * mw_u;
                                let mut mx = mu0;
                                while mx < mu1 {
                                    if let Some(&mv) = mbuf.get(mrow + mx) {
                                        m_sum += U8_UNIT[mv as usize];
                                        m_cnt += 1.0;
                                    }
                                    mx += msx;
                                }
                                my += msy;
                            }
                            if m_cnt > 0.0 { m_sum / m_cnt } else { 0.0 }
                        }
                        Some((mw, mh, mbuf)) => {
                            let mx = ((u * mw as f64) as usize).min(mw as usize - 1);
                            let my = (((1.0 - v) * mh as f64) as usize).min(mh as usize - 1);
                            U8_UNIT[mbuf.get(my * mw as usize + mx).copied().unwrap_or(255) as usize]
                        }
                        None => 1.0,
                    };
                    let eff_a = sa_img * mask_a * alpha * ca;
                    if eff_a <= 0.0005 {
                        continue;
                    }
                    let off = x * 4;
                    let bd = [
                        U8_UNIT[row_data[off] as usize],
                        U8_UNIT[row_data[off + 1] as usize],
                        U8_UNIT[row_data[off + 2] as usize],
                        U8_UNIT[row_data[off + 3] as usize],
                    ];
                    let srgb = [sr, sg, sb];
                    let out = blend_pixel(bd, srgb, eff_a, mode);
                    row_data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
            };
        // Small draws (icons, rules, thin strips) finish sooner than a thread-pool round trip.
        let taps_per_px = if downscale {
            ((2.0 * half_du * iw as f64).ceil().min(8.0) * (2.0 * half_dv * ih as f64).ceil().min(8.0)).max(1.0)
        } else {
            1.0
        };
        if ((x1 - x0) * (y1 - y0)) as f64 * taps_per_px >= 65_536.0 {
            slice.par_chunks_mut(w * 4).enumerate().for_each(paint_row);
        } else {
            slice.chunks_mut(w * 4).enumerate().for_each(paint_row);
        }
    }

    /// Compute the exact premultiplied-area average RGBA `[r, g, b, a]` in `[0, 1]` of this pixmap.
    pub fn mean_rgba(&self) -> [f32; 4] {
        let n = (self.width as usize).saturating_mul(self.height as usize);
        if n == 0 {
            return [0.0, 0.0, 0.0, 0.0];
        }
        let mut ar = 0.0f64;
        let mut ag = 0.0f64;
        let mut ab = 0.0f64;
        let mut aa = 0.0f64;
        for px in self.data.chunks_exact(4) {
            let a = px[3] as f64 / 255.0;
            if a > 0.0 {
                ar += (px[0] as f64 / 255.0) * a;
                ag += (px[1] as f64 / 255.0) * a;
                ab += (px[2] as f64 / 255.0) * a;
                aa += a;
            }
        }
        let mean_a = (aa / n as f64).clamp(0.0, 1.0);
        if aa <= 1e-9 {
            return [0.0, 0.0, 0.0, 0.0];
        }
        [
            (ar / aa).clamp(0.0, 1.0) as f32,
            (ag / aa).clamp(0.0, 1.0) as f32,
            (ab / aa).clamp(0.0, 1.0) as f32,
            mean_a as f32,
        ]
    }

    /// Fill the active region of `mask` with a flat RGB color and `alpha` under `mode`.
    pub fn fill_mask_solid(
        &mut self,
        mask: &ClipMask,
        rgb: [f32; 3],
        alpha: f32,
        mode: BlendMode,
    ) {
        if alpha <= 0.0005 || mask.is_empty() {
            return;
        }
        let w = self.width as usize;
        let Some((x0, y0, x1, y1)) = mask.non_zero_bounds() else {
            return;
        };
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        let mask_ref = mask.clip_ref(x0, y0, x1, y1);
        for y in y0..y1 {
            let row_off = y * w;
            let drow = &mut self.data[row_off * 4..(row_off + w) * 4];
            for x in x0..x1 {
                let ca = mask_ref.at(row_off, x, y);
                if ca == 0 {
                    continue;
                }
                let eff_a = alpha * (ca as f32 / 255.0);
                if eff_a <= 0.0005 {
                    continue;
                }
                let off = x * 4;
                let bd = [
                    drow[off] as f32 / 255.0,
                    drow[off + 1] as f32 / 255.0,
                    drow[off + 2] as f32 / 255.0,
                    drow[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, rgb, eff_a, mode);
                drow[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                drow[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                drow[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                drow[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// Composite a cached RGBA8 pixmap mapped from unit square `[0,1]x[0,1]` via `mat` using
    /// premultiplied bilinear sampling (or premultiplied box area-averaging when downscaling).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_pixmap_affine(
        &mut self,
        src: &Pixmap,
        mat: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        self.draw_pixmap_affine_ex(src, mat, alpha, mode, clip, false);
    }

    /// Like [`Self::draw_pixmap_affine`]; with `point` each device pixel takes the nearest texel
    /// instead of a filtered footprint, so that non-linear blends are not applied to averages
    /// when the destination is itself an oversampled intermediate to be averaged later.
    pub fn draw_pixmap_affine_ex(
        &mut self,
        src: &Pixmap,
        mat: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
        point: bool,
    ) {
        if src.width == 0 || src.height == 0 || alpha <= 0.0005 {
            return;
        }
        let Some(inv) = mat_invert(mat) else {
            return;
        };
        let corners = [
            mat_transform_point(mat, 0.0, 0.0),
            mat_transform_point(mat, 1.0, 0.0),
            mat_transform_point(mat, 1.0, 1.0),
            mat_transform_point(mat, 0.0, 1.0),
        ];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (cx, cy) in corners {
            min_x = min_x.min(cx);
            min_y = min_y.min(cy);
            max_x = max_x.max(cx);
            max_y = max_y.max(cy);
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let mut x0 = (min_x.floor() as isize).clamp(0, w as isize) as usize;
        let mut x1 = (max_x.ceil() as isize).clamp(0, w as isize) as usize;
        let mut y0 = (min_y.floor() as isize).clamp(0, h as isize) as usize;
        let mut y1 = (max_y.ceil() as isize).clamp(0, h as isize) as usize;
        if let Some(c) = clip {
            x0 = x0.max(c.bx0);
            x1 = x1.min(c.bx1);
            y0 = y0.max(c.by0);
            y1 = y1.min(c.by1);
        }
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let iw = src.width as usize;
        let ih = src.height as usize;
        let src_data = src.data.as_slice();
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(x0, y0, x1, y1));

        // Fast exact 1:1 axis-aligned integer blit (e.g. cached Form XObject `pergamino` cenefa):
        // mat maps (0,1)->(ox, oy) and (1,0)->(ox + iw, oy + ih) with exact 1:1 pixel alignment.
        if mode == BlendMode::Normal
            && alpha >= 0.999
            && mat[1].abs() < 1e-6
            && mat[2].abs() < 1e-6
            && (mat[0] - iw as f64).abs() < 1e-3
            && (mat[3] + ih as f64).abs() < 1e-3
        {
            let ox_f = mat[4];
            let oy_f = mat[5] + mat[3];
            let ox_i = ox_f.round() as isize;
            let oy_i = oy_f.round() as isize;
            if (ox_f - ox_i as f64).abs() < 1e-3 && (oy_f - oy_i as f64).abs() < 1e-3 {
                let blit_row = |y: usize, row_data: &mut [u8]| {
                    let sy = y as isize - oy_i;
                    if sy < 0 || sy >= ih as isize {
                        return;
                    }
                    let srow_off = (sy as usize) * iw;
                    let drow_off = y * w;
                    for x in x0..x1 {
                        let sx = x as isize - ox_i;
                        if sx < 0 || sx >= iw as isize {
                            continue;
                        }
                        let soff = (srow_off + sx as usize) * 4;
                        let sa0 = src_data[soff + 3];
                        if sa0 == 0 {
                            continue;
                        }
                        let ca = clip_ref.at(drow_off, x, y);
                        if ca == 0 {
                            continue;
                        }
                        let a = if ca == 255 {
                            sa0 as u32
                        } else {
                            (sa0 as u32 * ca as u32 + 127) / 255
                        };
                        if a == 0 {
                            continue;
                        }
                        let doff = x * 4;
                        if a == 255 {
                            row_data[doff] = src_data[soff];
                            row_data[doff + 1] = src_data[soff + 1];
                            row_data[doff + 2] = src_data[soff + 2];
                            row_data[doff + 3] = 255;
                        } else {
                            let da = row_data[doff + 3] as u32;
                            if da == 255 {
                                let inv = 255 - a;
                                row_data[doff] =
                                    ((src_data[soff] as u32 * a + row_data[doff] as u32 * inv + 127) / 255) as u8;
                                row_data[doff + 1] =
                                    ((src_data[soff + 1] as u32 * a + row_data[doff + 1] as u32 * inv + 127) / 255) as u8;
                                row_data[doff + 2] =
                                    ((src_data[soff + 2] as u32 * a + row_data[doff + 2] as u32 * inv + 127) / 255) as u8;
                                row_data[doff + 3] = 255;
                            } else if da == 0 {
                                row_data[doff] = src_data[soff];
                                row_data[doff + 1] = src_data[soff + 1];
                                row_data[doff + 2] = src_data[soff + 2];
                                row_data[doff + 3] = a as u8;
                            } else {
                                let dw = (da * (255 - a) + 127) / 255;
                                let out_a = (a + dw).max(1);
                                let half = out_a / 2;
                                row_data[doff] =
                                    ((src_data[soff] as u32 * a + row_data[doff] as u32 * dw + half) / out_a).min(255) as u8;
                                row_data[doff + 1] =
                                    ((src_data[soff + 1] as u32 * a + row_data[doff + 1] as u32 * dw + half) / out_a).min(255) as u8;
                                row_data[doff + 2] =
                                    ((src_data[soff + 2] as u32 * a + row_data[doff + 2] as u32 * dw + half) / out_a).min(255) as u8;
                                row_data[doff + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                };
                let slice = &mut self.data[y0 * w * 4..y1 * w * 4];
                if y1 - y0 >= 64 {
                    slice
                        .par_chunks_mut(w * 4)
                        .enumerate()
                        .for_each(|(dy, row)| blit_row(y0 + dy, row));
                } else {
                    for (dy, row) in slice.chunks_mut(w * 4).enumerate() {
                        blit_row(y0 + dy, row);
                    }
                }
                return;
            }
        }

        let src_dx = (inv[0].abs() + inv[2].abs()) * iw as f64;
        let src_dy = (inv[1].abs() + inv[3].abs()) * ih as f64;
        let downscale = !point && (src_dx > 1.35 || src_dy > 1.35) && iw > 1 && ih > 1;
        let half_du = 0.5 * (inv[0].abs() + inv[2].abs());
        let half_dv = 0.5 * (inv[1].abs() + inv[3].abs());
        // A rotated/skewed pixel's source footprint is not a box: its bounding box would blur
        // (twice the area at 45°). Average point samples over the device pixel square instead.
        let rot_ss = if downscale
            && (inv[1].abs() + inv[2].abs()) > 1e-3 * (inv[0].abs() + inv[3].abs())
        {
            let tx = (inv[0] * iw as f64).hypot(inv[1] * ih as f64);
            let ty = (inv[2] * iw as f64).hypot(inv[3] * ih as f64);
            (tx.max(ty).ceil() as usize).clamp(2, 16)
        } else {
            0
        };

        let paint_row = |y: usize, row_data: &mut [u8]| {
            let row_off = y * w;
            let py = y as f64 + 0.5;
            for x in x0..x1 {
                let ca_u8 = clip_ref.at(row_off, x, y);
                if ca_u8 == 0 {
                    continue;
                }
                let ca = ca_u8 as f32 / 255.0;
                let px = x as f64 + 0.5;
                let (u, v) = mat_transform_point(inv, px, py);
                let (sr, sg, sb, sa_img) = if rot_ss > 0 {
                    let n = rot_ss;
                    let off = x * 4;
                    let bd = [
                        row_data[off] as f32 / 255.0,
                        row_data[off + 1] as f32 / 255.0,
                        row_data[off + 2] as f32 / 255.0,
                        row_data[off + 3] as f32 / 255.0,
                    ];
                    let blend_each = mode != BlendMode::Normal;
                    let mut acc = [0.0f32; 4];
                    let mut hits = 0usize;
                    for j in 0..n {
                        let sy = y as f64 + (j as f64 + 0.5) / n as f64;
                        for i in 0..n {
                            let sx = x as f64 + (i as f64 + 0.5) / n as f64;
                            let (su, sv) = mat_transform_point(inv, sx, sy);
                            if !(0.0..1.0).contains(&su) || !(0.0..1.0).contains(&sv) {
                                continue;
                            }
                            let tx = ((su * iw as f64) as usize).min(iw - 1);
                            let ty = (((1.0 - sv) * ih as f64) as usize).min(ih - 1);
                            let ioff = (ty * iw + tx) * 4;
                            let a_s = src_data[ioff + 3] as f32 / 255.0;
                            let src = [
                                src_data[ioff] as f32 / 255.0,
                                src_data[ioff + 1] as f32 / 255.0,
                                src_data[ioff + 2] as f32 / 255.0,
                            ];
                            hits += 1;
                            if blend_each {
                                let o = blend_pixel(bd, src, a_s * alpha * ca, mode);
                                acc[0] += o[0] * o[3];
                                acc[1] += o[1] * o[3];
                                acc[2] += o[2] * o[3];
                                acc[3] += o[3];
                            } else {
                                acc[0] += src[0] * a_s;
                                acc[1] += src[1] * a_s;
                                acc[2] += src[2] * a_s;
                                acc[3] += a_s;
                            }
                        }
                    }
                    if hits == 0 {
                        continue;
                    }
                    let total = (n * n) as f32;
                    if blend_each {
                        // Samples outside the image keep the backdrop (§11.3.5: blend, then average).
                        let rest = total - hits as f32;
                        for k in 0..3 {
                            acc[k] += bd[k] * bd[3] * rest;
                        }
                        acc[3] += bd[3] * rest;
                        let out_a = acc[3] / total;
                        if out_a > 0.0 {
                            for k in 0..3 {
                                row_data[off + k] =
                                    (acc[k] / acc[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            }
                        }
                        row_data[off + 3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        continue;
                    }
                    if acc[3] <= 0.0005 {
                        continue;
                    }
                    (acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3], acc[3] / total)
                } else if downscale {
                    if u + half_du <= 0.0
                        || u - half_du >= 1.0
                        || v + half_dv <= 0.0
                        || v - half_dv >= 1.0
                    {
                        continue;
                    }
                    let u_lo = (u - half_du).max(0.0) * iw as f64;
                    let u_hi = (u + half_du).min(1.0) * iw as f64;
                    let v_lo = (1.0 - (v + half_dv).min(1.0)) * ih as f64;
                    let v_hi = (1.0 - (v - half_dv).max(0.0)) * ih as f64;
                    if u_hi <= u_lo || v_hi <= v_lo {
                        continue;
                    }
                    let u0 = (u_lo.floor() as usize).min(iw - 1);
                    let u1 = (u_hi.ceil() as usize).clamp(u0 + 1, iw);
                    let v0 = (v_lo.floor() as usize).min(ih - 1);
                    let v1 = (v_hi.ceil() as usize).clamp(v0 + 1, ih);
                    let step_x = ((u1 - u0) / 8).max(1);
                    let step_y = ((v1 - v0) / 8).max(1);
                    if mode != BlendMode::Normal {
                        // A non-linear blend of the footprint's mean colour is not the mean of
                        // the blended texels (ISO 32000 §11.3.5): blend each texel with the
                        // backdrop and average the results.
                        let off = x * 4;
                        let bd = [
                            row_data[off] as f32 / 255.0,
                            row_data[off + 1] as f32 / 255.0,
                            row_data[off + 2] as f32 / 255.0,
                            row_data[off + 3] as f32 / 255.0,
                        ];
                        let mut acc = [0.0f32; 4];
                        let mut total_w = 0.0f32;
                        let mut sy = v0;
                        while sy < v1 {
                            let wy = if step_y == 1 {
                                ((sy + 1) as f64).min(v_hi) - (sy as f64).max(v_lo)
                            } else {
                                1.0
                            }
                            .max(0.0) as f32;
                            let rb = sy * iw;
                            let mut sx = u0;
                            while sx < u1 {
                                let wx = if step_x == 1 {
                                    ((sx + 1) as f64).min(u_hi) - (sx as f64).max(u_lo)
                                } else {
                                    1.0
                                }
                                .max(0.0) as f32;
                                let wt = wx * wy;
                                let ioff = (rb + sx) * 4;
                                let src = [
                                    src_data[ioff] as f32 / 255.0,
                                    src_data[ioff + 1] as f32 / 255.0,
                                    src_data[ioff + 2] as f32 / 255.0,
                                ];
                                let a_s = src_data[ioff + 3] as f32 / 255.0 * alpha * ca;
                                let o = blend_pixel(bd, src, a_s, mode);
                                acc[0] += o[0] * o[3] * wt;
                                acc[1] += o[1] * o[3] * wt;
                                acc[2] += o[2] * o[3] * wt;
                                acc[3] += o[3] * wt;
                                total_w += wt;
                                sx += step_x;
                            }
                            sy += step_y;
                        }
                        if total_w <= 0.0 {
                            continue;
                        }
                        let foot_area = if step_x == 1 && step_y == 1 {
                            ((2.0 * half_du * iw as f64) * (2.0 * half_dv * ih as f64)) as f32
                        } else {
                            total_w
                        }
                        .max(total_w);
                        // The part of the footprint outside the image keeps the backdrop.
                        let rest = foot_area - total_w;
                        for (k, a) in acc.iter_mut().enumerate().take(3) {
                            *a += bd[k] * bd[3] * rest;
                        }
                        acc[3] += bd[3] * rest;
                        let out_a = acc[3] / foot_area;
                        if out_a > 0.0 {
                            for k in 0..3 {
                                row_data[off + k] =
                                    (acc[k] / acc[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            }
                        }
                        row_data[off + 3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        continue;
                    }
                    let mut acc_r = 0.0f32;
                    let mut acc_g = 0.0f32;
                    let mut acc_b = 0.0f32;
                    let mut acc_a = 0.0f32;
                    let mut total_w = 0.0f32;
                    let mut sy = v0;
                    while sy < v1 {
                        let wy = if step_y == 1 {
                            ((sy + 1) as f64).min(v_hi) - (sy as f64).max(v_lo)
                        } else {
                            1.0
                        }
                        .max(0.0) as f32;
                        let rb = sy * iw;
                        let mut sx = u0;
                        while sx < u1 {
                            let wx = if step_x == 1 {
                                ((sx + 1) as f64).min(u_hi) - (sx as f64).max(u_lo)
                            } else {
                                1.0
                            }
                            .max(0.0) as f32;
                            let wt = wx * wy;
                            let ioff = (rb + sx) * 4;
                            let a_s = src_data[ioff + 3] as f32 / 255.0;
                            let wa = wt * a_s;
                            acc_r += (src_data[ioff] as f32 / 255.0) * wa;
                            acc_g += (src_data[ioff + 1] as f32 / 255.0) * wa;
                            acc_b += (src_data[ioff + 2] as f32 / 255.0) * wa;
                            acc_a += wa;
                            total_w += wt;
                            sx += step_x;
                        }
                        sy += step_y;
                    }
                    if total_w <= 0.0 || acc_a <= 0.0005 {
                        continue;
                    }
                    let foot_area = if step_x == 1 && step_y == 1 {
                        ((2.0 * half_du * iw as f64) * (2.0 * half_dv * ih as f64)) as f32
                    } else {
                        total_w
                    };
                    (
                        acc_r / acc_a,
                        acc_g / acc_a,
                        acc_b / acc_a,
                        acc_a / foot_area.max(total_w),
                    )
                } else if point {
                    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                        continue;
                    }
                    let tx = ((u * iw as f64) as usize).min(iw - 1);
                    let ty = (((1.0 - v) * ih as f64) as usize).min(ih - 1);
                    let ioff = (ty * iw + tx) * 4;
                    (
                        src_data[ioff] as f32 / 255.0,
                        src_data[ioff + 1] as f32 / 255.0,
                        src_data[ioff + 2] as f32 / 255.0,
                        src_data[ioff + 3] as f32 / 255.0,
                    )
                } else {
                    if u < 0.0 || u > 1.0 || v < 0.0 || v > 1.0 {
                        continue;
                    }
                    sample_premul_bilinear(src_data, iw, ih, u * iw as f64 - 0.5, (1.0 - v) * ih as f64 - 0.5)
                };
                let eff_a = sa_img * alpha * ca;
                if eff_a <= 0.0005 {
                    continue;
                }
                let off = x * 4;
                let bd = [
                    row_data[off] as f32 / 255.0,
                    row_data[off + 1] as f32 / 255.0,
                    row_data[off + 2] as f32 / 255.0,
                    row_data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, [sr, sg, sb], eff_a, mode);
                row_data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        };

        let start_byte = y0 * w * 4;
        let end_byte = y1 * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        if y1 - y0 >= 32 {
            slice
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row)| paint_row(y0 + dy, row));
        } else {
            for (dy, row) in slice.chunks_mut(w * 4).enumerate() {
                paint_row(y0 + dy, row);
            }
        }
    }

    /// Box-filters this pixmap as one period of a seamless tiling: each texel becomes the
    /// (premultiplied) average of the `wx x wy` texels centred on it, wrapping around the edges.
    pub fn periodic_box_filter(&mut self, wx: f64, wy: f64) {
        let w = self.width as usize;
        let h = self.height as usize;
        if w == 0 || h == 0 || (wx <= 1.0 && wy <= 1.0) {
            return;
        }
        let parallel = w * h >= 1 << 14;
        let mut planes = vec![0.0f64; w * h * 4];
        let to_planes = |(pl, px): (&mut [f64], &[u8])| {
            let a = px[3] as f64 / 255.0;
            pl[0] = px[0] as f64 * a;
            pl[1] = px[1] as f64 * a;
            pl[2] = px[2] as f64 * a;
            pl[3] = a;
        };
        if parallel {
            planes.par_chunks_mut(4).zip(self.data.par_chunks(4)).with_min_len(4096).for_each(to_planes);
        } else {
            planes.chunks_mut(4).zip(self.data.chunks(4)).for_each(to_planes);
        }
        // Average of `src` (period n) over [c - r, c + r) for each texel centre c, through the
        // running sum extended periodically: F(x) = (x div n) * total + prefix(x mod n).
        fn blur_line(src: &[f64], dst: &mut [f64], width: f64, prefix: &mut Vec<f64>) {
            let n = src.len();
            prefix.clear();
            let mut acc = 0.0;
            prefix.push(0.0);
            for &v in src {
                acc += v;
                prefix.push(acc);
            }
            let total = acc;
            let prefix = &prefix[..];
            let f = |x: f64| -> f64 {
                let q = (x / n as f64).floor();
                let rem = x - q * n as f64;
                let r = (rem.floor() as usize).min(n - 1);
                q * total + prefix[r] + (rem - r as f64) * src[r]
            };
            let half = width / 2.0;
            for (i, d) in dst.iter_mut().enumerate() {
                let c = i as f64 + 0.5;
                *d = (f(c + half) - f(c - half)) / width;
            }
        }
        if wx > 1.0 {
            let row_pass = |row: &mut [f64]| {
                let mut line = vec![0.0; w];
                let mut out = vec![0.0; w];
                let mut prefix = Vec::with_capacity(w + 1);
                for ch in 0..4 {
                    for x in 0..w {
                        line[x] = row[x * 4 + ch];
                    }
                    blur_line(&line, &mut out, wx, &mut prefix);
                    for x in 0..w {
                        row[x * 4 + ch] = out[x];
                    }
                }
            };
            if parallel {
                planes.par_chunks_mut(w * 4).for_each(row_pass);
            } else {
                planes.chunks_mut(w * 4).for_each(row_pass);
            }
        }
        if wy > 1.0 {
            // Columns are filtered into a transposed buffer (one line of `h` per column and
            // channel) so they can run independently.
            let mut cols = vec![0.0f64; w * 4 * h];
            let src = &planes;
            let col_pass = |(k, out): (usize, &mut [f64])| {
                let (x, ch) = (k / 4, k % 4);
                let mut line = vec![0.0; h];
                let mut prefix = Vec::with_capacity(h + 1);
                for y in 0..h {
                    line[y] = src[(y * w + x) * 4 + ch];
                }
                blur_line(&line, out, wy, &mut prefix);
            };
            if parallel {
                cols.par_chunks_mut(h).enumerate().for_each(col_pass);
            } else {
                cols.chunks_mut(h).enumerate().for_each(col_pass);
            }
            planes = cols;
        }
        // Texel (x, y), channel ch lives at `planes[idx(x, y, ch)]`.
        let transposed = wy > 1.0;
        let planes = &planes;
        let idx = |x: usize, y: usize, ch: usize| {
            if transposed {
                (x * 4 + ch) * h + y
            } else {
                (y * w + x) * 4 + ch
            }
        };
        let to_pixels = |(y, row): (usize, &mut [u8])| {
            for (x, px) in row.chunks_exact_mut(4).enumerate() {
                let a = planes[idx(x, y, 3)];
                if a <= 1e-9 {
                    px.copy_from_slice(&[0, 0, 0, 0]);
                    continue;
                }
                for ch in 0..3 {
                    px[ch] = (planes[idx(x, y, ch)] / a).round().clamp(0.0, 255.0) as u8;
                }
                px[3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        };
        if parallel {
            self.data.par_chunks_mut(w * 4).enumerate().for_each(to_pixels);
        } else {
            self.data.chunks_mut(w * 4).enumerate().for_each(to_pixels);
        }
    }

    /// Tile a single rendered pattern cell (`tile`, covering `bbox` with period `x_step x y_step`)
    /// across `mask` under an arbitrary (including rotated/skewed) affine `base_ctm`, taking
    /// `samples x samples` bilinear samples per pixel.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_tiled_pixmap(
        &mut self,
        tile: &Pixmap,
        bbox: [f64; 4],
        x_step: f64,
        y_step: f64,
        base_ctm: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        mask: &ClipMask,
        samples: usize,
    ) {
        if tile.width == 0 || tile.height == 0 || alpha <= 0.0005 || mask.is_empty() {
            return;
        }
        let Some(inv) = mat_invert(base_ctm) else {
            return;
        };
        let Some((x0, y0, x1, y1)) = mask.non_zero_bounds() else {
            return;
        };
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        let w = self.width as usize;
        let tw = tile.width as usize;
        let th = tile.height as usize;
        let tile_data = tile.data.as_slice();
        let mask_ref = mask.clip_ref(x0, y0, x1, y1);
        let bb_x0 = bbox[0];
        let bb_y0 = bbox[1];
        let bb_x1 = bbox[2];
        let bb_y1 = bbox[3];
        let bw = (bb_x1 - bb_x0).max(1e-9);
        let bh = (bb_y1 - bb_y0).max(1e-9);
        let inv_bw = tw as f64 / bw;
        let inv_bh = th as f64 / bh;
        let ss = samples.clamp(1, 16);
        let inv_ss = 1.0 / ss as f64;
        let inv_ss2 = 1.0 / (ss * ss) as f32;

        // Fast axis-aligned 1x-sampled Normal-blend tiling path (e.g. fractional-step large
        // background tiles at 4K like `7384872|1` /P1): computes row `v` once per row and uses
        // fixed-point integer SrcOver.
        if ss == 1 && mode == BlendMode::Normal && inv[1].abs() < 1e-12 && inv[2].abs() < 1e-12 {
            let mask_is_none = mask_ref.is_none();
            let full_alpha = alpha >= 0.999;
            let a_scale = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let paint_fast_tile_row = |y: usize, row_data: &mut [u8]| {
                let py = y as f64 + 0.5;
                let v = inv[3] * py + inv[5];
                let vm = (v - bb_y0).rem_euclid(y_step);
                if vm >= bh {
                    return;
                }
                let fy = (bh - vm) * inv_bh - 0.5;
                let iy0 = (fy.floor() as isize).clamp(0, th as isize - 1) as usize;
                let iy1 = (iy0 + 1).min(th - 1);
                let wy1 = ((fy - iy0 as f64).clamp(0.0, 1.0) * 256.0 + 0.5) as u32;
                let wy0 = 256 - wy1;
                let r0 = iy0 * tw;
                let r1 = iy1 * tw;
                let row_off = y * w;
                let du = inv[0];
                let u0 = inv[0] * (x0 as f64 + 0.5) + inv[4];
                let mut um = (u0 - bb_x0).rem_euclid(x_step);
                let step_incremental = du.abs() < x_step;
                let mut u = u0;
                for x in x0..x1 {
                    let ca = if mask_is_none {
                        255u8
                    } else {
                        mask_ref.at(row_off, x, y)
                    };
                    if ca != 0 {
                        if um < bw {
                            let fx = um * inv_bw - 0.5;
                            let ix0 = (fx.floor() as isize).clamp(0, tw as isize - 1) as usize;
                            let ix1 = (ix0 + 1).min(tw - 1);
                            let wx1 = ((fx - ix0 as f64).clamp(0.0, 1.0) * 256.0 + 0.5) as u32;
                            let wx0 = 256 - wx1;
                            let i00 = (r0 + ix0) * 4;
                            let i10 = (r0 + ix1) * 4;
                            let i01 = (r1 + ix0) * 4;
                            let i11 = (r1 + ix1) * 4;
                            let a00 = tile_data[i00 + 3] as u32;
                            let a10 = tile_data[i10 + 3] as u32;
                            let a01 = tile_data[i01 + 3] as u32;
                            let a11 = tile_data[i11 + 3] as u32;
                            if (a00 | a10 | a01 | a11) != 0 {
                                let w00 = (wx0 * wy0) >> 8;
                                let w10 = (wx1 * wy0) >> 8;
                                let w01 = (wx0 * wy1) >> 8;
                                let w11 = (wx1 * wy1) >> 8;
                                let (sr, sg, sb, sa0) = if (a00 & a10 & a01 & a11) == 255 {
                                    let wsum = (w00 + w10 + w01 + w11).max(1);
                                    let half = wsum >> 1;
                                    let sr = (tile_data[i00] as u32 * w00
                                        + tile_data[i10] as u32 * w10
                                        + tile_data[i01] as u32 * w01
                                        + tile_data[i11] as u32 * w11
                                        + half)
                                        / wsum;
                                    let sg = (tile_data[i00 + 1] as u32 * w00
                                        + tile_data[i10 + 1] as u32 * w10
                                        + tile_data[i01 + 1] as u32 * w01
                                        + tile_data[i11 + 1] as u32 * w11
                                        + half)
                                        / wsum;
                                    let sb = (tile_data[i00 + 2] as u32 * w00
                                        + tile_data[i10 + 2] as u32 * w10
                                        + tile_data[i01 + 2] as u32 * w01
                                        + tile_data[i11 + 2] as u32 * w11
                                        + half)
                                        / wsum;
                                    (sr, sg, sb, 255u32)
                                } else {
                                    let pa00 = w00 * a00;
                                    let pa10 = w10 * a10;
                                    let pa01 = w01 * a01;
                                    let pa11 = w11 * a11;
                                    let pa_sum = pa00 + pa10 + pa01 + pa11;
                                    if pa_sum == 0 {
                                        if step_incremental {
                                            um += du;
                                            if um >= x_step {
                                                um -= x_step;
                                            } else if um < 0.0 {
                                                um += x_step;
                                            }
                                        } else {
                                            u += du;
                                            um = (u - bb_x0).rem_euclid(x_step);
                                        }
                                        continue;
                                    }
                                    let wsum = (w00 + w10 + w01 + w11).max(1);
                                    let sa0 = (pa_sum + (wsum >> 1)) / wsum;
                                    let half = pa_sum >> 1;
                                    let sr = (tile_data[i00] as u32 * pa00
                                        + tile_data[i10] as u32 * pa10
                                        + tile_data[i01] as u32 * pa01
                                        + tile_data[i11] as u32 * pa11
                                        + half)
                                        / pa_sum;
                                    let sg = (tile_data[i00 + 1] as u32 * pa00
                                        + tile_data[i10 + 1] as u32 * pa10
                                        + tile_data[i01 + 1] as u32 * pa01
                                        + tile_data[i11 + 1] as u32 * pa11
                                        + half)
                                        / pa_sum;
                                    let sb = (tile_data[i00 + 2] as u32 * pa00
                                        + tile_data[i10 + 2] as u32 * pa10
                                        + tile_data[i01 + 2] as u32 * pa01
                                        + tile_data[i11 + 2] as u32 * pa11
                                        + half)
                                        / pa_sum;
                                    (sr, sg, sb, sa0)
                                };
                                let mut a = sa0;
                                if !full_alpha {
                                    a = (a * a_scale + 127) / 255;
                                }
                                if ca != 255 {
                                    a = (a * ca as u32 + 127) / 255;
                                }
                                if a != 0 {
                                    let off = x * 4;
                                    if a >= 255 {
                                        row_data[off] = sr as u8;
                                        row_data[off + 1] = sg as u8;
                                        row_data[off + 2] = sb as u8;
                                        row_data[off + 3] = 255;
                                    } else {
                                        let da = row_data[off + 3] as u32;
                                        if da == 255 {
                                            let inv_a = 255 - a;
                                            row_data[off] = ((sr * a + row_data[off] as u32 * inv_a + 127) / 255) as u8;
                                            row_data[off + 1] = ((sg * a + row_data[off + 1] as u32 * inv_a + 127) / 255) as u8;
                                            row_data[off + 2] = ((sb * a + row_data[off + 2] as u32 * inv_a + 127) / 255) as u8;
                                            row_data[off + 3] = 255;
                                        } else if da == 0 {
                                            row_data[off] = sr as u8;
                                            row_data[off + 1] = sg as u8;
                                            row_data[off + 2] = sb as u8;
                                            row_data[off + 3] = a as u8;
                                        } else {
                                            let dw_a = (da * (255 - a) + 127) / 255;
                                            let out_a = (a + dw_a).max(1);
                                            let half = out_a >> 1;
                                            row_data[off] = ((sr * a + row_data[off] as u32 * dw_a + half) / out_a).min(255) as u8;
                                            row_data[off + 1] = ((sg * a + row_data[off + 1] as u32 * dw_a + half) / out_a).min(255) as u8;
                                            row_data[off + 2] = ((sb * a + row_data[off + 2] as u32 * dw_a + half) / out_a).min(255) as u8;
                                            row_data[off + 3] = out_a.min(255) as u8;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if step_incremental {
                        um += du;
                        if um >= x_step {
                            um -= x_step;
                        } else if um < 0.0 {
                            um += x_step;
                        }
                    } else {
                        u += du;
                        um = (u - bb_x0).rem_euclid(x_step);
                    }
                }
            };
            let start_byte = y0 * w * 4;
            let end_byte = y1 * w * 4;
            let slice = &mut self.data[start_byte..end_byte];
            if y1 - y0 >= 32 {
                slice
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(dy, row)| paint_fast_tile_row(y0 + dy, row));
            } else {
                for (dy, row) in slice.chunks_mut(w * 4).enumerate() {
                    paint_fast_tile_row(y0 + dy, row);
                }
            }
            return;
        }

        let paint_row = |y: usize, row_data: &mut [u8]| {
            let row_off = y * w;
            for x in x0..x1 {
                let ca_u8 = mask_ref.at(row_off, x, y);
                if ca_u8 == 0 {
                    continue;
                }
                let ca = ca_u8 as f32 / 255.0;
                let mut acc_r = 0.0f32;
                let mut acc_g = 0.0f32;
                let mut acc_b = 0.0f32;
                let mut acc_a = 0.0f32;
                for sy in 0..ss {
                    let py = y as f64 + (sy as f64 + 0.5) * inv_ss;
                    for sx in 0..ss {
                        let px = x as f64 + (sx as f64 + 0.5) * inv_ss;
                        let (u, v) = mat_transform_point(inv, px, py);
                        let um = (u - bb_x0).rem_euclid(x_step);
                        let vm = (v - bb_y0).rem_euclid(y_step);
                        if um < bw && vm < bh {
                            let tx = um * inv_bw - 0.5;
                            let ty = (bh - vm) * inv_bh - 0.5;
                            let (r, g, b, a) = sample_premul_bilinear(tile_data, tw, th, tx, ty);
                            acc_r += r * a;
                            acc_g += g * a;
                            acc_b += b * a;
                            acc_a += a;
                        }
                    }
                }
                if acc_a <= 0.0005 {
                    continue;
                }
                let sr = acc_r / acc_a;
                let sg = acc_g / acc_a;
                let sb = acc_b / acc_a;
                let sa = acc_a * inv_ss2;
                let eff_a = sa * alpha * ca;
                if eff_a <= 0.0005 {
                    continue;
                }
                let off = x * 4;
                let bd = [
                    row_data[off] as f32 / 255.0,
                    row_data[off + 1] as f32 / 255.0,
                    row_data[off + 2] as f32 / 255.0,
                    row_data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, [sr, sg, sb], eff_a, mode);
                row_data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                row_data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        };

        let start_byte = y0 * w * 4;
        let end_byte = y1 * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        if y1 - y0 >= 32 {
            slice
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row)| paint_row(y0 + dy, row));
        } else {
            for (dy, row) in slice.chunks_mut(w * 4).enumerate() {
                paint_row(y0 + dy, row);
            }
        }
    }
}

#[inline]
/// The colour of the device pixel centred at image-space (`u`, `v`) of an upscaled, rotated image:
/// its nearest texel, or the 4×4-sample average where the pixel straddles a texel or image edge
/// (samples outside the image leave coverage to the backdrop).
#[allow(clippy::too_many_arguments)]
fn sample_tilted_upscale(
    data: &[u8],
    iw: usize,
    ih: usize,
    inv: [f64; 6],
    u: f64,
    v: f64,
    half_du: f64,
    half_dv: f64,
) -> Option<(f32, f32, f32, f32)> {
    if u + half_du <= 0.0 || u - half_du >= 1.0 || v + half_dv <= 0.0 || v - half_dv >= 1.0 {
        return None;
    }
    let texel = |su: f64, sv: f64| -> (usize, usize) {
        (((su * iw as f64) as usize).min(iw - 1), (((1.0 - sv) * ih as f64) as usize).min(ih - 1))
    };
    let point = |su: f64, sv: f64| -> (f32, f32, f32, f32) {
        let (sx, sy) = texel(su, sv);
        let o = (sy * iw + sx) * 4;
        (
            data[o] as f32 / 255.0,
            data[o + 1] as f32 / 255.0,
            data[o + 2] as f32 / 255.0,
            data[o + 3] as f32 / 255.0,
        )
    };
    let inside = u - half_du >= 0.0 && u + half_du <= 1.0 && v - half_dv >= 0.0 && v + half_dv <= 1.0;
    if inside && texel(u - half_du, v - half_dv) == texel(u + half_du, v + half_dv) {
        return Some(point(u, v));
    }
    const N: usize = 4;
    let mut acc = [0.0f32; 4];
    for j in 0..N {
        let oy = (j as f64 + 0.5) / N as f64 - 0.5;
        for i in 0..N {
            let ox = (i as f64 + 0.5) / N as f64 - 0.5;
            let su = u + inv[0] * ox + inv[2] * oy;
            let sv = v + inv[1] * ox + inv[3] * oy;
            if !(0.0..1.0).contains(&su) || !(0.0..1.0).contains(&sv) {
                continue;
            }
            let (r, g, b, a) = point(su, sv);
            acc[0] += r * a;
            acc[1] += g * a;
            acc[2] += b * a;
            acc[3] += a;
        }
    }
    if acc[3] <= 0.0005 {
        return None;
    }
    Some((acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3], acc[3] / (N * N) as f32))
}

fn sample_premul_bilinear(data: &[u8], iw: usize, ih: usize, fx: f64, fy: f64) -> (f32, f32, f32, f32) {
    let x0 = (fx.floor() as isize).clamp(0, iw as isize - 1) as usize;
    let y0 = (fy.floor() as isize).clamp(0, ih as isize - 1) as usize;
    let x1 = (x0 + 1).min(iw - 1);
    let y1 = (y0 + 1).min(ih - 1);
    let tx = (fx - x0 as f64).clamp(0.0, 1.0) as f32;
    let ty = (fy - y0 as f64).clamp(0.0, 1.0) as f32;
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let i00 = (y0 * iw + x0) * 4;
    let i10 = (y0 * iw + x1) * 4;
    let i01 = (y1 * iw + x0) * 4;
    let i11 = (y1 * iw + x1) * 4;

    let a00 = (data[i00 + 3] as f32 / 255.0) * w00;
    let a10 = (data[i10 + 3] as f32 / 255.0) * w10;
    let a01 = (data[i01 + 3] as f32 / 255.0) * w01;
    let a11 = (data[i11 + 3] as f32 / 255.0) * w11;
    let sum_a = a00 + a10 + a01 + a11;
    if sum_a <= 0.0005 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let inv_a = 1.0 / (sum_a * 255.0);
    let r = (data[i00] as f32 * a00
        + data[i10] as f32 * a10
        + data[i01] as f32 * a01
        + data[i11] as f32 * a11)
        * inv_a;
    let g = (data[i00 + 1] as f32 * a00
        + data[i10 + 1] as f32 * a10
        + data[i01 + 1] as f32 * a01
        + data[i11 + 1] as f32 * a11)
        * inv_a;
    let b = (data[i00 + 2] as f32 * a00
        + data[i10 + 2] as f32 * a10
        + data[i01 + 2] as f32 * a01
        + data[i11 + 2] as f32 * a11)
        * inv_a;
    (r, g, b, sum_a)
}

/// 8-bit alpha clipping mask intersected in-place with an incrementally maintained
/// active bounding box `(bx0..bx1, by0..by1)`, per-row active spans `(row_x0, row_x1)`,
/// and a list of partial-alpha border pixels (`0 < alpha < 255`) for O(perimeter) clips & fills.
/// Lightweight read-only clip coverage sampler (zero-allocation for axis-aligned rect clips).
/// Pixels as they were before the glyphs of the current text object painted over them, saved
/// in 32×32 tiles the first time a glyph touches each tile.
#[derive(Default)]
pub struct BackdropTiles {
    tiles: std::collections::HashMap<(u32, u32), Box<[u8]>>,
}

impl BackdropTiles {
    const SIZE: usize = 32;

    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    fn tile_range(pix: &Pixmap, b: [f64; 4]) -> Option<(usize, usize, usize, usize)> {
        let (w, h) = (pix.width as usize, pix.height as usize);
        if !b.iter().all(|v| v.is_finite()) {
            return None;
        }
        let x0 = (b[0].floor().max(0.0) as usize).min(w);
        let y0 = (b[1].floor().max(0.0) as usize).min(h);
        let x1 = (b[2].ceil().max(0.0) as usize).min(w);
        let y1 = (b[3].ceil().max(0.0) as usize).min(h);
        (x0 < x1 && y0 < y1).then(|| (x0 / Self::SIZE, y0 / Self::SIZE, (x1 - 1) / Self::SIZE, (y1 - 1) / Self::SIZE))
    }

    /// Saves the tiles of `pix` under the device box `b` = `[x0, y0, x1, y1]` not saved yet.
    pub fn save(&mut self, pix: &Pixmap, b: [f64; 4]) {
        let Some((tx0, ty0, tx1, ty1)) = Self::tile_range(pix, b) else {
            return;
        };
        let (w, h) = (pix.width as usize, pix.height as usize);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                self.tiles.entry((tx as u32, ty as u32)).or_insert_with(|| {
                    let (px0, py0) = (tx * Self::SIZE, ty * Self::SIZE);
                    let px1 = (px0 + Self::SIZE).min(w);
                    let py1 = (py0 + Self::SIZE).min(h);
                    let mut t = vec![0u8; Self::SIZE * Self::SIZE * 4];
                    for y in py0..py1 {
                        let src = &pix.data[(y * w + px0) * 4..(y * w + px1) * 4];
                        t[(y - py0) * Self::SIZE * 4..][..src.len()].copy_from_slice(src);
                    }
                    t.into_boxed_slice()
                });
            }
        }
    }

    fn tile(&self, tx: usize, ty: usize) -> Option<&[u8]> {
        self.tiles.get(&(tx as u32, ty as u32)).map(|t| &t[..])
    }
}

pub type GlyphKey = (u64, u32, u8, [u32; 4], u8, u8);

/// Glyph coverage kept as runs of covered pixels per row (no size cap, unlike `CachedGlyphMask`).
pub struct RunMask {
    ox: i32,
    oy: i32,
    h: u32,
    w: u32,
    /// `h + 1` offsets into `runs`.
    rows: Vec<u32>,
    /// `(x0, x1, offset into cov)`, `x` relative to `ox`.
    runs: Vec<(u32, u32, u32)>,
    cov: Vec<u8>,
}

impl RunMask {
    /// Rasterizes `outline` like `CachedGlyphMask::rasterize`, keeping only the part inside
    /// `window` = `[x0, y0, x1, y1)` (pixels relative to the glyph origin). Also returns whether
    /// anything was cut away.
    fn rasterize(outline: &Path, lin: [f64; 4], sub_x: u8, sub_y: u8, window: [i64; 4]) -> (Self, bool) {
        let ctm = [lin[0], lin[1], lin[2], lin[3], (sub_x as f64 + 0.5) * 0.25, (sub_y as f64 + 0.5) * 0.25];
        let mut m = RunMask { ox: 0, oy: 0, h: 0, w: 0, rows: vec![0], runs: Vec::new(), cov: Vec::new() };
        let Some((edges, ox, oy, gw, gh)) = glyph_edges(outline, ctm) else {
            return (m, false);
        };
        let (ox, oy) = (i64::from(ox), i64::from(oy));
        let cx0 = ox.max(window[0]);
        let cy0 = oy.max(window[1]);
        let cx1 = (ox + gw as i64).min(window[2]);
        let cy1 = (oy + gh as i64).min(window[3]);
        let clipped = cx0 > ox || cy0 > oy || cx1 < ox + gw as i64 || cy1 < oy + gh as i64;
        if cx0 >= cx1 || cy0 >= cy1 {
            return (m, clipped);
        }
        let (cw, ch) = ((cx1 - cx0) as usize, (cy1 - cy0) as usize);
        let (lx0, ly0) = ((cx0 - ox) as usize, (cy0 - oy) as usize);
        m.ox = cx0 as i32;
        m.oy = cy0 as i32;
        m.w = cw as u32;
        m.h = ch as u32;
        m.rows.reserve(ch);
        let mut cov = vec![0.0f32; cw];
        let mut xings = Vec::with_capacity(32);
        let order = ActiveEdges::sorted_order(&edges);
        let mut active = ActiveEdges::new(&edges, &order, ly0);
        for r in 0..ch {
            cov.fill(0.0);
            rasterize_row_coverage_indexed(&edges, active.advance(ly0 + r), ly0 + r, lx0, lx0 + cw, FillRule::NonZero, &mut cov, &mut xings);
            let mut x = 0;
            while x < cw {
                let q = |c: f32| (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                if q(cov[x]) == 0 {
                    x += 1;
                    continue;
                }
                let start = x;
                let off = m.cov.len() as u32;
                while x < cw && q(cov[x]) != 0 {
                    m.cov.push(q(cov[x]));
                    x += 1;
                }
                m.runs.push((start as u32, x as u32, off));
            }
            m.rows.push(m.runs.len() as u32);
        }
        (m, clipped)
    }

    fn bytes(&self) -> usize {
        self.cov.len() + self.runs.len() * 12 + self.rows.len() * 4 + 64
    }
}

struct KoGlyph {
    mask: Arc<RunMask>,
    x: i32,
    y: i32,
    rgb: [f32; 3],
    alpha: f32,
}

/// A glyph mask still to be rasterized, with the layer glyphs (index, origin, window) using it.
struct KoPending {
    key: GlyphKey,
    outline: Arc<Path>,
    lin: [f64; 4],
    uses: Vec<(usize, (i32, i32), [i64; 4])>,
}

/// State of a knockout text object (ISO 32000 §9.3.8, `/TK true`): each glyph is composited over
/// the backdrop the text object started with, not over the glyphs before it. Glyphs painted at
/// once save that backdrop in `tiles`; translucent fills wait in a layer and are composited
/// together, last glyph first, so each pixel only costs work until a glyph covers it entirely.
#[derive(Default)]
pub struct TextKnockout {
    tiles: BackdropTiles,
    layer: Vec<KoGlyph>,
    layer_clip: Option<Arc<ClipMask>>,
    masks: std::collections::HashMap<(GlyphKey, Option<(i32, i32)>), Arc<RunMask>>,
    masks_bytes: usize,
    /// Masks the layer needs that are rasterized together, in parallel, before compositing.
    pending: Vec<KoPending>,
    pending_index: std::collections::HashMap<GlyphKey, usize>,
    placeholder: Option<Arc<RunMask>>,
}

impl TextKnockout {
    const MASK_BUDGET: usize = 48 << 20;
    const BAND_PIXELS: usize = 1 << 16;
    const MAX_PENDING: usize = 256;

    /// Prepares a finished text object's state for the next one, keeping the glyph masks.
    pub fn reset(&mut self) {
        self.tiles.tiles.clear();
        self.layer.clear();
        self.layer_clip = None;
        self.pending.clear();
        self.pending_index.clear();
    }

    pub fn tiles_mut(&mut self) -> &mut BackdropTiles {
        &mut self.tiles
    }

    /// Queues the fill of a glyph whose origin falls in pixel `(fx, fy)` at subpixel phase
    /// `(sub_x, sub_y)`, rasterized under the linear part `lin` of the text rendering matrix.
    #[allow(clippy::too_many_arguments)]
    pub fn push_glyph(
        &mut self,
        pix: &mut Pixmap,
        key: GlyphKey,
        outline: impl FnOnce() -> Arc<Path>,
        lin: [f64; 4],
        origin: (f64, f64),
        rgb: [f32; 3],
        alpha: f32,
        clip: Option<Arc<ClipMask>>,
    ) {
        let (fx, fy) = (origin.0.floor(), origin.1.floor());
        if !fx.is_finite() || !fy.is_finite() || fx.abs() > 1e9 || fy.abs() > 1e9 {
            return;
        }
        let sub_x = ((origin.0 - fx) * 4.0).floor().clamp(0.0, 3.0) as u8;
        let sub_y = ((origin.1 - fy) * 4.0).floor().clamp(0.0, 3.0) as u8;
        let (fx, fy) = (fx as i64, fy as i64);
        let at = (fx as i32, fy as i32);
        let key: GlyphKey = (key.0, key.1, key.2, key.3, sub_x, sub_y);
        let found = self.masks.get(&(key, None)).or_else(|| self.masks.get(&(key, Some(at)))).cloned();
        let window = [-fx, -fy, i64::from(pix.width) - fx, i64::from(pix.height) - fy];
        let (mask, pending_outline) = match found {
            Some(m) => (m, None),
            None if self.pending_index.contains_key(&key) => (self.placeholder(), None),
            None => {
                let outline = outline();
                if outline.is_empty() {
                    return;
                }
                (self.placeholder(), Some(outline))
            }
        };
        if mask.runs.is_empty() && !Arc::ptr_eq(&mask, &self.placeholder()) {
            return;
        }
        let same_clip = match (&self.layer_clip, &clip) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !same_clip {
            self.flush(pix);
        }
        if self.layer.is_empty() {
            self.layer_clip = clip;
        }
        let gi = self.layer.len();
        let is_pending = Arc::ptr_eq(&mask, &self.placeholder());
        self.layer.push(KoGlyph { mask, x: at.0, y: at.1, rgb, alpha: alpha.clamp(0.0, 1.0) });
        if is_pending {
            match (pending_outline, self.pending_index.get(&key)) {
                (_, Some(&pi)) => self.pending[pi].uses.push((gi, at, window)),
                (Some(outline), None) => {
                    self.pending_index.insert(key, self.pending.len());
                    self.pending.push(KoPending { key, outline, lin, uses: vec![(gi, at, window)] });
                }
                (None, None) => {}
            }
            if self.pending.len() >= Self::MAX_PENDING {
                self.resolve_pending();
            }
        }
    }

    fn placeholder(&mut self) -> Arc<RunMask> {
        Arc::clone(self.placeholder.get_or_insert_with(|| {
            Arc::new(RunMask { ox: 0, oy: 0, h: 0, w: 0, rows: vec![0], runs: Vec::new(), cov: Vec::new() })
        }))
    }

    /// Rasterizes the pending masks in parallel and hands them to their layer glyphs.
    fn resolve_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_index.clear();
        let raster = |p: &KoPending, window: [i64; 4]| {
            RunMask::rasterize(&p.outline, p.lin, p.key.4, p.key.5, window)
        };
        let first: Vec<(RunMask, bool)> = if pending.len() >= 2 {
            pending.par_iter().map(|p| raster(p, p.uses[0].2)).collect()
        } else {
            pending.iter().map(|p| raster(p, p.uses[0].2)).collect()
        };
        for (p, (m, clipped)) in pending.iter().zip(first) {
            let first_at = p.uses[0].1;
            let m = Arc::new(m);
            self.cache_mask(p.key, clipped.then_some(first_at), &m);
            for &(gi, at, window) in &p.uses {
                let mask = if !clipped || at == first_at {
                    Arc::clone(&m)
                } else if let Some(c) = self.masks.get(&(p.key, Some(at))) {
                    Arc::clone(c)
                } else {
                    let (m2, clipped2) = raster(p, window);
                    let m2 = Arc::new(m2);
                    self.cache_mask(p.key, clipped2.then_some(at), &m2);
                    m2
                };
                self.layer[gi].mask = mask;
            }
        }
    }

    fn cache_mask(&mut self, key: GlyphKey, at: Option<(i32, i32)>, m: &Arc<RunMask>) {
        let bytes = m.bytes();
        if self.masks_bytes + bytes > Self::MASK_BUDGET {
            self.masks.clear();
            self.masks_bytes = 0;
        }
        self.masks_bytes += bytes;
        self.masks.insert((key, at), Arc::clone(m));
    }

    /// Composites the queued glyphs onto `pix`.
    pub fn flush(&mut self, pix: &mut Pixmap) {
        if self.layer.is_empty() {
            return;
        }
        self.resolve_pending();
        let mut glyphs = std::mem::take(&mut self.layer);
        glyphs.retain(|g| !g.mask.runs.is_empty());
        let clip = self.layer_clip.take();
        composite_knockout_layer(pix, &glyphs, clip.as_deref(), &mut self.tiles);
        self.layer = glyphs;
        self.layer.clear();
    }
}

/// Per pixel, with the glyphs taken last to first: `w` is the weight still left for what lies
/// below (1 − coverage of the later glyphs), and the result is `cur·w + B·bf + acc`, `B` being
/// the text object's backdrop and `acc` the premultiplied colour the glyphs bring.
fn composite_knockout_layer(pix: &mut Pixmap, glyphs: &[KoGlyph], clip: Option<&ClipMask>, tiles: &mut BackdropTiles) {
    let (pw, ph) = (i64::from(pix.width), i64::from(pix.height));
    let (mut rx0, mut ry0, mut rx1, mut ry1) = (pw, ph, 0i64, 0i64);
    for g in glyphs {
        let m = &g.mask;
        let gx = i64::from(g.x) + i64::from(m.ox);
        let gy = i64::from(g.y) + i64::from(m.oy);
        rx0 = rx0.min(gx);
        ry0 = ry0.min(gy);
        rx1 = rx1.max(gx + i64::from(m.w));
        ry1 = ry1.max(gy + i64::from(m.h));
    }
    rx0 = rx0.max(0);
    ry0 = ry0.max(0);
    rx1 = rx1.min(pw);
    ry1 = ry1.min(ph);
    if let Some(c) = clip {
        rx0 = rx0.max(c.bx0 as i64);
        ry0 = ry0.max(c.by0 as i64);
        rx1 = rx1.min(c.bx1 as i64);
        ry1 = ry1.min(c.by1 as i64);
    }
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    let (rw, rh) = ((rx1 - rx0) as usize, (ry1 - ry0) as usize);
    let width = pix.width as usize;
    // Every pixel's result only depends on its own row, so bands are independent once the
    // backdrop of the whole region is saved.
    tiles.save(pix, [rx0 as f64, ry0 as f64, rx1 as f64, ry1 as f64]);
    let tiles: &BackdropTiles = tiles;
    const INIT: [f32; 6] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let band_rows = |by0: i64, data: &mut [u8]| {
        let by1 = by0 + (data.len() / (width * 4)) as i64;
        let rows = (by1 - by0) as usize;
        let mut acc = vec![INIT; rows * rw];
        let mut live: Vec<Vec<(u32, u32)>> = vec![vec![(rx0 as u32, rx1 as u32)]; rows];
        let mut fresh: Vec<(u32, u32)> = Vec::new();
        {
            let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(rx0 as usize, by0 as usize, rx1 as usize, by1 as usize));
            for g in glyphs.iter().rev() {
                let m = &*g.mask;
                let gx0 = i64::from(g.x) + i64::from(m.ox);
                let gy0 = i64::from(g.y) + i64::from(m.oy);
                let ys = by0.max(gy0);
                let ye = by1.min(gy0 + i64::from(m.h));
                let a = g.alpha;
                let ca = [g.rgb[0] * a, g.rgb[1] * a, g.rgb[2] * a];
                for y in ys..ye {
                    let li = (y - by0) as usize;
                    let row = &mut live[li];
                    if row.is_empty() {
                        continue;
                    }
                    let mr = (y - gy0) as usize;
                    let runs = &m.runs[m.rows[mr] as usize..m.rows[mr + 1] as usize];
                    let (Some(f), Some(l)) = (runs.first(), runs.last()) else {
                        continue;
                    };
                    let ext0 = gx0 + i64::from(f.0);
                    let ext1 = gx0 + i64::from(l.1);
                    let first = row.partition_point(|&(_, b)| i64::from(b) <= ext0);
                    let last = row.partition_point(|&(a, _)| i64::from(a) < ext1);
                    if first >= last {
                        continue;
                    }
                    fresh.clear();
                    let row_off = y as usize * width;
                    let base = li * rw;
                    let mut ri = 0;
                    for &(ia, ib) in &row[first..last] {
                        let (ia, ib) = (i64::from(ia), i64::from(ib));
                        let mut seg = ia;
                        while ri < runs.len() && gx0 + i64::from(runs[ri].1) <= ia {
                            ri += 1;
                        }
                        let mut rj = ri;
                        while rj < runs.len() && gx0 + i64::from(runs[rj].0) < ib {
                            let (r0, r1, off) = runs[rj];
                            let run_x0 = gx0 + i64::from(r0);
                            let run_x1 = gx0 + i64::from(r1);
                            for x in ia.max(run_x0)..ib.min(run_x1) {
                                let c = m.cov[off as usize + (x - run_x0) as usize];
                                let cl = if clip_ref.is_none() { 255 } else { clip_ref.at(row_off, x as usize, y as usize) };
                                if cl == 0 {
                                    continue;
                                }
                                let p = &mut acc[base + (x - rx0) as usize];
                                if c == 255 && cl == 255 {
                                    let wt = p[0];
                                    p[0] = 0.0;
                                    p[1] += wt * (1.0 - a);
                                    p[2] += wt * ca[0];
                                    p[3] += wt * ca[1];
                                    p[4] += wt * ca[2];
                                    p[5] += wt * a;
                                    if seg < x {
                                        fresh.push((seg as u32, x as u32));
                                    }
                                    seg = x + 1;
                                } else {
                                    let mm = f32::from(c) * f32::from(cl) / 65025.0;
                                    let wt = p[0] * mm;
                                    p[0] -= wt;
                                    p[1] += wt * (1.0 - a);
                                    p[2] += wt * ca[0];
                                    p[3] += wt * ca[1];
                                    p[4] += wt * ca[2];
                                    p[5] += wt * a;
                                }
                            }
                            if run_x1 > ib {
                                break;
                            }
                            rj += 1;
                        }
                        ri = rj;
                        if seg < ib {
                            fresh.push((seg as u32, ib as u32));
                        }
                    }
                    row.splice(first..last, fresh.drain(..));
                }
            }
        }
        const T: usize = BackdropTiles::SIZE;
        for y in by0 as usize..by1 as usize {
            let base = (y - by0 as usize) * rw;
            let mut x = rx0 as usize;
            while x < rx1 as usize {
                let chunk_end = ((x / T + 1) * T).min(rx1 as usize);
                let tile = tiles.tile(x / T, y / T);
                for x in x..chunk_end {
                    let p = acc[base + x - rx0 as usize];
                    if p[0] == 1.0 && p[1] == 0.0 && p[5] == 0.0 {
                        continue;
                    }
                    let off = ((y - by0 as usize) * width + x) * 4;
                    let cur = [data[off], data[off + 1], data[off + 2], data[off + 3]];
                    let bd = tile.map_or(cur, |t| {
                        let o = ((y % T) * T + x % T) * 4;
                        [t[o], t[o + 1], t[o + 2], t[o + 3]]
                    });
                    let cur_a = f32::from(cur[3]) / 255.0;
                    let bd_a = f32::from(bd[3]) / 255.0;
                    let out_a = cur_a * p[0] + bd_a * p[1] + p[5];
                    if out_a <= 1e-6 {
                        data[off..off + 4].copy_from_slice(&[0, 0, 0, 0]);
                        continue;
                    }
                    for k in 0..3 {
                        let v = (f32::from(cur[k]) / 255.0 * cur_a * p[0] + f32::from(bd[k]) / 255.0 * bd_a * p[1] + p[2 + k]) / out_a;
                        data[off + k] = (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                    data[off + 3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
                x = chunk_end;
            }
        }
    };
    let region = &mut pix.data[ry0 as usize * width * 4..ry1 as usize * width * 4];
    if rw * rh >= TextKnockout::BAND_PIXELS {
        let band = (TextKnockout::BAND_PIXELS / rw).clamp(4, rh);
        region
            .par_chunks_mut(band * width * 4)
            .enumerate()
            .for_each(|(i, data)| band_rows(ry0 + (i * band) as i64, data));
    } else {
        band_rows(ry0, region);
    }
}

#[derive(Clone, Copy)]
pub enum ClipRef<'a> {
    None,
    Mask(&'a [u8]),
    Rect {
        bx0: usize,
        bx1: usize,
        by0: usize,
        by1: usize,
        cov_l: u8,
        cov_r: u8,
        cov_t: u8,
        cov_b: u8,
    },
}

impl ClipRef<'_> {
    #[inline(always)]
    pub fn is_none(&self) -> bool {
        matches!(self, ClipRef::None)
    }

    #[inline(always)]
    pub fn at(&self, row_off: usize, x: usize, y: usize) -> u8 {
        match *self {
            ClipRef::None => 255,
            ClipRef::Mask(s) => s[row_off + x],
            ClipRef::Rect {
                bx0,
                bx1,
                by0,
                by1,
                cov_l,
                cov_r,
                cov_t,
                cov_b,
            } => {
                if x < bx0 || x >= bx1 || y < by0 || y >= by1 {
                    return 0;
                }
                let mut a = if x == bx0 {
                    cov_l as u32
                } else if x + 1 == bx1 {
                    cov_r as u32
                } else {
                    255
                };
                if y == by0 {
                    if cov_t != 255 {
                        a = (a * cov_t as u32 + 127) / 255;
                    }
                } else if y + 1 == by1 && cov_b != 255 {
                    a = (a * cov_b as u32 + 127) / 255;
                }
                a as u8
            }
        }
    }

    /// Columns `[x0, x1)` of row `y` where a rectangular clip is fully opaque (`at` returns 255);
    /// empty for mask clips and rows outside or on a partially covered edge.
    #[inline]
    pub fn rect_opaque_span(&self, y: usize) -> (usize, usize) {
        match *self {
            ClipRef::Rect { bx0, bx1, by0, by1, cov_l, cov_r, cov_t, cov_b } => {
                if y < by0 || y >= by1 || (y == by0 && cov_t != 255) || (y != by0 && y + 1 == by1 && cov_b != 255) {
                    return (0, 0);
                }
                let x0 = bx0 + usize::from(cov_l != 255);
                let x1 = bx1 - usize::from(cov_r != 255);
                if x0 < x1 { (x0, x1) } else { (0, 0) }
            }
            _ => (0, 0),
        }
    }
}

#[inline]
fn rect_subpixel_cov_1d(p: usize, lo: f64, hi: f64) -> u8 {
    let mut hits = 0u32;
    for s in 0..4 {
        let c = p as f64 + (s as f64 + 0.5) * 0.25;
        if c >= lo && c < hi {
            hits += 1;
        }
    }
    ((hits * 255 + 2) / 4) as u8
}

#[derive(Debug, Clone)]
pub struct ClipMask {
    pub width: u32,
    pub height: u32,
    pub alpha: Vec<u8>,
    pub rect_f: Option<[f64; 4]>,
    pub bx0: usize,
    pub by0: usize,
    pub bx1: usize,
    pub by1: usize,
    pub row_x0: Vec<u16>,
    pub row_x1: Vec<u16>,
    pub partial_pixels: Vec<u32>,
}

impl ClipMask {
    pub fn full(width: u32, height: u32) -> Option<Self> {
        let _ = (width as usize).checked_mul(height as usize)?;
        Some(Self {
            width,
            height,
            alpha: Vec::new(),
            rect_f: Some([0.0, 0.0, width as f64, height as f64]),
            bx0: 0,
            by0: 0,
            bx1: width as usize,
            by1: height as usize,
            row_x0: Vec::new(),
            row_x1: Vec::new(),
            partial_pixels: Vec::new(),
        })
    }

    pub fn from_rect(width: u32, height: u32, rx0: f64, ry0: f64, rx1: f64, ry1: f64) -> Self {
        let mut m = Self {
            width,
            height,
            alpha: Vec::new(),
            rect_f: Some([0.0, 0.0, width as f64, height as f64]),
            bx0: 0,
            by0: 0,
            bx1: width as usize,
            by1: height as usize,
            row_x0: Vec::new(),
            row_x1: Vec::new(),
            partial_pixels: Vec::new(),
        };
        m.intersect_axis_rect(rx0, ry0, rx1, ry1);
        m
    }

    pub fn from_alpha(width: u32, height: u32, alpha: Vec<u8>) -> Self {
        Self::from_alpha_roi(width, height, alpha, 0, 0, width as usize, height as usize)
    }

    /// Construct a `ClipMask` from a full-size alpha buffer whose non-zero entries are known
    /// to lie inside `[x0..x1, y0..y1)`.
    pub fn from_alpha_roi(
        width: u32,
        height: u32,
        alpha: Vec<u8>,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    ) -> Self {
        let w16 = width.min(u16::MAX as u32) as u16;
        let rx0 = x0.min(width as usize);
        let ry0 = y0.min(height as usize);
        let rx1 = x1.min(width as usize);
        let ry1 = y1.min(height as usize);
        let mut m = Self {
            width,
            height,
            alpha,
            rect_f: None,
            bx0: rx0,
            by0: ry0,
            bx1: rx1,
            by1: ry1,
            row_x0: vec![w16; height as usize],
            row_x1: vec![0u16; height as usize],
            partial_pixels: Vec::new(),
        };
        if rx0 < rx1 && ry0 < ry1 {
            m.recompute_bounds_only(rx0, ry0, rx1, ry1);
        } else {
            m.bx0 = 0;
            m.by0 = 0;
            m.bx1 = 0;
            m.by1 = 0;
        }
        m
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bx0 >= self.bx1 || self.by0 >= self.by1
    }

    #[inline]
    pub fn is_rect_only(&self) -> bool {
        self.alpha.is_empty()
    }

    /// O(1) zero-allocation intersection with an axis-aligned device-space rectangle
    /// when this clip mask is not yet materialized. Returns `true` if handled in place.
    pub fn intersect_axis_rect(&mut self, rx0: f64, ry0: f64, rx1: f64, ry1: f64) -> bool {
        if !self.alpha.is_empty() {
            return false;
        }
        let Some([cx0, cy0, cx1, cy1]) = self.rect_f else {
            return true; // already empty
        };
        let nx0 = cx0.max(rx0).max(0.0);
        let ny0 = cy0.max(ry0).max(0.0);
        let nx1 = cx1.min(rx1).min(self.width as f64);
        let ny1 = cy1.min(ry1).min(self.height as f64);
        if nx0 >= nx1 || ny0 >= ny1 {
            self.rect_f = None;
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            return true;
        }
        let mut bx0 = (nx0.floor() as usize).min(self.width as usize);
        let mut bx1 = (nx1.ceil() as usize).min(self.width as usize);
        let mut by0 = (ny0.floor() as usize).min(self.height as usize);
        let mut by1 = (ny1.ceil() as usize).min(self.height as usize);
        while bx0 < bx1 && rect_subpixel_cov_1d(bx0, nx0, nx1) == 0 {
            bx0 += 1;
        }
        while bx1 > bx0 && rect_subpixel_cov_1d(bx1 - 1, nx0, nx1) == 0 {
            bx1 -= 1;
        }
        while by0 < by1 && rect_subpixel_cov_1d(by0, ny0, ny1) == 0 {
            by0 += 1;
        }
        while by1 > by0 && rect_subpixel_cov_1d(by1 - 1, ny0, ny1) == 0 {
            by1 -= 1;
        }
        if bx0 >= bx1 || by0 >= by1 {
            self.rect_f = None;
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
        } else {
            self.rect_f = Some([nx0, ny0, nx1, ny1]);
            self.bx0 = bx0;
            self.by0 = by0;
            self.bx1 = bx1;
            self.by1 = by1;
        }
        true
    }

    #[inline]
    pub fn clip_ref(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> ClipRef<'_> {
        if !self.alpha.is_empty() {
            return ClipRef::Mask(&self.alpha);
        }
        let Some([rx0, ry0, rx1, ry1]) = self.rect_f else {
            return ClipRef::Rect {
                bx0: 0,
                bx1: 0,
                by0: 0,
                by1: 0,
                cov_l: 0,
                cov_r: 0,
                cov_t: 0,
                cov_b: 0,
            };
        };
        if self.bx0 >= self.bx1 || self.by0 >= self.by1 {
            return ClipRef::Rect {
                bx0: 0,
                bx1: 0,
                by0: 0,
                by1: 0,
                cov_l: 0,
                cov_r: 0,
                cov_t: 0,
                cov_b: 0,
            };
        }
        let cov_l = rect_subpixel_cov_1d(self.bx0, rx0, rx1);
        let cov_r = rect_subpixel_cov_1d(self.bx1 - 1, rx0, rx1);
        let cov_t = rect_subpixel_cov_1d(self.by0, ry0, ry1);
        let cov_b = rect_subpixel_cov_1d(self.by1 - 1, ry0, ry1);
        // Fast path: if the drawn bbox lies strictly inside the opaque interior of the rect,
        // no per-pixel clip lookup is needed at all!
        let inside_x = (x0 > self.bx0 || (x0 >= self.bx0 && cov_l == 255))
            && (x1 < self.bx1 || (x1 <= self.bx1 && cov_r == 255));
        let inside_y = (y0 > self.by0 || (y0 >= self.by0 && cov_t == 255))
            && (y1 < self.by1 || (y1 <= self.by1 && cov_b == 255));
        if inside_x && inside_y {
            return ClipRef::None;
        }
        ClipRef::Rect {
            bx0: self.bx0,
            bx1: self.bx1,
            by0: self.by0,
            by1: self.by1,
            cov_l,
            cov_r,
            cov_t,
            cov_b,
        }
    }

    #[inline]
    pub fn clip_ref_all(&self) -> ClipRef<'_> {
        self.clip_ref(0, 0, self.width as usize, self.height as usize)
    }

    /// Lazily materialize `alpha`, `row_x0`, `row_x1`, and `partial_pixels` from `rect_f`.
    pub fn materialize(&mut self) {
        if !self.alpha.is_empty() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let Some(len) = w.checked_mul(h) else {
            return;
        };
        let w16 = self.width.min(u16::MAX as u32) as u16;
        self.alpha = vec![0u8; len];
        self.row_x0 = vec![w16; h];
        self.row_x1 = vec![0u16; h];
        self.partial_pixels.clear();
        let Some([rx0, ry0, rx1, ry1]) = self.rect_f.take() else {
            return;
        };
        if self.bx0 >= self.bx1 || self.by0 >= self.by1 {
            return;
        }
        let cov_l = rect_subpixel_cov_1d(self.bx0, rx0, rx1);
        let cov_r = rect_subpixel_cov_1d(self.bx1 - 1, rx0, rx1);
        let cov_t = rect_subpixel_cov_1d(self.by0, ry0, ry1);
        let cov_b = rect_subpixel_cov_1d(self.by1 - 1, ry0, ry1);
        let bx0_16 = self.bx0.min(u16::MAX as usize) as u16;
        let bx1_16 = self.bx1.min(u16::MAX as usize) as u16;
        if cov_t == 255
            && cov_b == 255
            && cov_l == 255
            && cov_r == 255
            && (self.by1 - self.by0) >= 64
            && (self.bx1 - self.bx0).saturating_mul(self.by1 - self.by0) >= 65_536
        {
            self.row_x0[self.by0..self.by1].fill(bx0_16);
            self.row_x1[self.by0..self.by1].fill(bx1_16);
            let bx0 = self.bx0;
            let bx1 = self.bx1;
            self.alpha[self.by0 * w..self.by1 * w]
                .par_chunks_mut(w)
                .for_each(|row| row[bx0..bx1].fill(255));
            return;
        }
        for y in self.by0..self.by1 {
            let cy = if y == self.by0 {
                cov_t
            } else if y + 1 == self.by1 {
                cov_b
            } else {
                255
            };
            if cy == 0 {
                continue;
            }
            self.row_x0[y] = bx0_16;
            self.row_x1[y] = bx1_16;
            let row_off = y * w;
            if cy == 255 && cov_l == 255 && cov_r == 255 {
                self.alpha[row_off + self.bx0..row_off + self.bx1].fill(255);
            } else {
                if self.bx0 + 1 < self.bx1 {
                    let mid = cy;
                    self.alpha[row_off + self.bx0 + 1..row_off + self.bx1 - 1].fill(mid);
                    if mid < 255 {
                        for x in self.bx0 + 1..self.bx1 - 1 {
                            self.partial_pixels.push((row_off + x) as u32);
                        }
                    }
                }
                let al = ((cov_l as u32 * cy as u32 + 127) / 255) as u8;
                self.alpha[row_off + self.bx0] = al;
                if al > 0 && al < 255 {
                    self.partial_pixels.push((row_off + self.bx0) as u32);
                }
                if self.bx1 - 1 > self.bx0 {
                    let ar = ((cov_r as u32 * cy as u32 + 127) / 255) as u8;
                    self.alpha[row_off + self.bx1 - 1] = ar;
                    if ar > 0 && ar < 255 {
                        self.partial_pixels.push((row_off + self.bx1 - 1) as u32);
                    }
                }
            }
        }
    }

    /// Paint an opaque RGBA color immediately onto all partial-alpha border pixels (`0 < alpha < 255`),
    /// compacting dead (zeroed) entries periodically. Paired with `flush_interior_fill` for
    /// deferred full-clip opaque fills (`cebolla`).
    pub fn paint_partial_pixels(&mut self, pixmap: &mut Pixmap, rgba: [u8; 4]) {
        if self.partial_pixels.is_empty() {
            return;
        }
        let sr = rgba[0] as u32;
        let sg = rgba[1] as u32;
        let sb = rgba[2] as u32;
        let dst = &mut pixmap.data;
        let mut dead = 0usize;
        for &idx in &self.partial_pixels {
            let ca = self.alpha[idx as usize];
            if ca == 0 {
                dead += 1;
                continue;
            }
            if ca == 255 {
                dead += 1;
                continue;
            }
            let off = idx as usize * 4;
            let da = dst[off + 3] as u32;
            if da == 255 {
                let a = ca as u32;
                let inv = 255 - a;
                dst[off] = ((sr * a + dst[off] as u32 * inv + 127) / 255) as u8;
                dst[off + 1] = ((sg * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
                dst[off + 2] = ((sb * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
                dst[off + 3] = 255;
            } else if da == 0 {
                dst[off] = rgba[0];
                dst[off + 1] = rgba[1];
                dst[off + 2] = rgba[2];
                dst[off + 3] = ca;
            } else {
                let a = ca as u32;
                let dw = (da * (255 - a) + 127) / 255;
                let out_a = (a + dw).max(1);
                let half = out_a / 2;
                dst[off] = ((sr * a + dst[off] as u32 * dw + half) / out_a).min(255) as u8;
                dst[off + 1] = ((sg * a + dst[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
                dst[off + 2] = ((sb * a + dst[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
                dst[off + 3] = out_a.min(255) as u8;
            }
        }
        if dead > 2048 || (dead > 0 && self.partial_pixels.len() > 16384) {
            let alpha = &self.alpha;
            self.partial_pixels.retain(|&idx| {
                let a = alpha[idx as usize];
                a > 0 && a < 255
            });
        }
    }

    /// Flush a deferred opaque fill onto all remaining interior (`alpha == 255`) pixels.
    pub fn flush_interior_fill(&self, pixmap: &mut Pixmap, rgba: [u8; 4]) {
        if self.is_empty() {
            return;
        }
        let w = self.width as usize;
        if self.alpha.is_empty() {
            let cr = self.clip_ref(self.bx0, self.by0, self.bx1, self.by1);
            for y in self.by0..self.by1 {
                let row_off = y * w;
                let drow = &mut pixmap.data[row_off * 4..(row_off + w) * 4];
                for x in self.bx0..self.bx1 {
                    if cr.at(row_off, x, y) == 255 {
                        let off = x * 4;
                        drow[off..off + 4].copy_from_slice(&rgba);
                    }
                }
            }
            return;
        }
        let use_rows = self.width <= u16::MAX as u32;
        for y in self.by0..self.by1 {
            let (rx0, rx1) = if use_rows {
                (self.row_x0[y] as usize, self.row_x1[y] as usize)
            } else {
                (self.bx0, self.bx1)
            };
            if rx0 >= rx1 {
                continue;
            }
            let row_off = y * w;
            let arow = &self.alpha[row_off..row_off + w];
            let drow = &mut pixmap.data[row_off * 4..(row_off + w) * 4];
            for x in rx0..rx1 {
                if arow[x] == 255 {
                    let off = x * 4;
                    drow[off..off + 4].copy_from_slice(&rgba);
                }
            }
        }
    }

    fn recompute_bounds_only(&mut self, rx0: usize, ry0: usize, rx1: usize, ry1: usize) {
        let w = self.width as usize;
        let w16 = self.width.min(u16::MAX as u32) as u16;
        self.partial_pixels.clear();
        let mut min_x = rx1;
        let mut max_x = rx0;
        let mut min_y = ry1;
        let mut max_y = ry0;
        for y in 0..self.height as usize {
            if y < ry0 || y >= ry1 {
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
                continue;
            }
            let row_off = y * w;
            let row = &self.alpha[row_off + rx0..row_off + rx1];
            if let Some(first) = row.iter().position(|&a| a > 0) {
                let last = row.iter().rposition(|&a| a > 0).unwrap_or(first);
                let fx = rx0 + first;
                let lx = rx0 + last + 1;
                self.row_x0[y] = fx.min(u16::MAX as usize) as u16;
                self.row_x1[y] = lx.min(u16::MAX as usize) as u16;
                if y < min_y {
                    min_y = y;
                }
                if y + 1 > max_y {
                    max_y = y + 1;
                }
                if fx < min_x {
                    min_x = fx;
                }
                if lx > max_x {
                    max_x = lx;
                }
            } else {
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
            }
        }
        if min_x < max_x && min_y < max_y {
            self.bx0 = min_x;
            self.by0 = min_y;
            self.bx1 = max_x;
            self.by1 = max_y;
        } else {
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
        }
    }

    fn recompute_bounds_and_partials(&mut self, rx0: usize, ry0: usize, rx1: usize, ry1: usize) {
        let w = self.width as usize;
        let w16 = self.width.min(u16::MAX as u32) as u16;
        self.partial_pixels.clear();
        let mut min_x = rx1;
        let mut max_x = rx0;
        let mut min_y = ry1;
        let mut max_y = ry0;
        for y in 0..self.height as usize {
            if y < ry0 || y >= ry1 {
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
                continue;
            }
            let row_off = y * w;
            let row = &self.alpha[row_off + rx0..row_off + rx1];
            if let Some(first) = row.iter().position(|&a| a > 0) {
                let last = row.iter().rposition(|&a| a > 0).unwrap_or(first);
                let fx = rx0 + first;
                let lx = rx0 + last + 1;
                self.row_x0[y] = fx.min(u16::MAX as usize) as u16;
                self.row_x1[y] = lx.min(u16::MAX as usize) as u16;
                for x in fx..lx {
                    let a = self.alpha[row_off + x];
                    if a > 0 && a < 255 {
                        self.partial_pixels.push((row_off + x) as u32);
                    }
                }
                if y < min_y {
                    min_y = y;
                }
                if y + 1 > max_y {
                    max_y = y + 1;
                }
                if fx < min_x {
                    min_x = fx;
                }
                if lx > max_x {
                    max_x = lx;
                }
            } else {
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
            }
        }
        if min_x < max_x && min_y < max_y {
            self.bx0 = min_x;
            self.by0 = min_y;
            self.bx1 = max_x;
            self.by1 = max_y;
        } else {
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
        }
    }

    fn clear_all_with_flush(&mut self, mut pending: Option<(&mut Pixmap, [u8; 4])>) {
        if self.alpha.is_empty() {
            if let Some((ref mut pix, rgba)) = pending {
                self.flush_interior_fill(pix, rgba);
            }
            self.rect_f = None;
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            return;
        }
        let w = self.width as usize;
        let w16 = self.width.min(u16::MAX as u32) as u16;
        let use_rows = self.width <= u16::MAX as u32;
        for y in self.by0..self.by1 {
            let (rx0, rx1) = if use_rows {
                (self.row_x0[y] as usize, self.row_x1[y] as usize)
            } else {
                (self.bx0, self.bx1)
            };
            if rx0 < rx1 {
                let row_off = y * w;
                if let Some((ref mut pix, rgba)) = pending {
                    let arow = &self.alpha[row_off..row_off + w];
                    let drow = &mut pix.data[row_off * 4..(row_off + w) * 4];
                    for x in rx0..rx1 {
                        if arow[x] == 255 {
                            let off = x * 4;
                            drow[off..off + 4].copy_from_slice(&rgba);
                        }
                    }
                }
                self.alpha[row_off + rx0..row_off + rx1].fill(0);
            }
            self.row_x0[y] = w16;
            self.row_x1[y] = 0;
        }
        self.partial_pixels.clear();
        self.bx0 = 0;
        self.by0 = 0;
        self.bx1 = 0;
        self.by1 = 0;
    }

    /// Intersect this mask in place with the filled coverage of `path`.
    pub fn intersect_path(&mut self, path: &Path, rule: FillRule) {
        self.intersect_path_with_flush(path, rule, None);
    }

    /// Intersect this mask in place with the filled coverage of `path`.
    /// When `pending` is `Some((pixmap, rgba))`, any pixel whose mask alpha drops from `255`
    /// to `< 255` receives `rgba` on `pixmap` immediately, while interior pixels that remain
    /// at `255` (where `path` coverage is `1.0`) are untouched in O(perimeter) time.
    pub fn intersect_path_with_flush(
        &mut self,
        path: &Path,
        rule: FillRule,
        mut pending: Option<(&mut Pixmap, [u8; 4])>,
    ) {
        if self.is_empty() {
            return;
        }
        self.materialize();
        let w = self.width as usize;
        let h = self.height as usize;
        let w16 = self.width.min(u16::MAX as u32) as u16;
        let use_rows = self.width <= u16::MAX as u32;
        let old_x0 = self.bx0;
        let old_y0 = self.by0;
        let old_x1 = self.bx1;
        let old_y1 = self.by1;

        let Some(bounds) = path.bounds() else {
            self.clear_all_with_flush(pending);
            return;
        };
        let py_min = (bounds[1].floor() as isize).clamp(0, h as isize) as usize;
        let py_max = (bounds[3].ceil() as isize).clamp(0, h as isize) as usize;
        let px_min = (bounds[0].floor() as isize).clamp(0, w as isize) as usize;
        let px_max = (bounds[2].ceil() as isize).clamp(0, w as isize) as usize;

        let iy0 = old_y0.max(py_min);
        let iy1 = old_y1.min(py_max);
        let ix0 = old_x0.max(px_min);
        let ix1 = old_x1.min(px_max);

        if iy0 >= iy1 || ix0 >= ix1 {
            self.clear_all_with_flush(pending);
            return;
        }

        let mut edges = build_edges_clipped(path, iy0 as f64, iy1 as f64);
        if edges.is_empty() {
            self.clear_all_with_flush(pending);
            return;
        }

        // Zero previously active rows outside [iy0..iy1].
        for y in old_y0..iy0.min(old_y1) {
            let (rx0, rx1) = if use_rows {
                (self.row_x0[y] as usize, self.row_x1[y] as usize)
            } else {
                (old_x0, old_x1)
            };
            if rx0 < rx1 {
                zero_clip_span(&mut self.alpha, y, w, rx0..rx1, &mut pending);
            }
            self.row_x0[y] = w16;
            self.row_x1[y] = 0;
        }
        for y in iy1.max(old_y0)..old_y1 {
            let (rx0, rx1) = if use_rows {
                (self.row_x0[y] as usize, self.row_x1[y] as usize)
            } else {
                (old_x0, old_x1)
            };
            if rx0 < rx1 {
                zero_clip_span(&mut self.alpha, y, w, rx0..rx1, &mut pending);
            }
            self.row_x0[y] = w16;
            self.row_x1[y] = 0;
        }

        // Exact Jordan-curve fast path: if no edge of `path` intersects [ix0..ix1] x [iy0..iy1],
        // the entire box is either 100% inside (no-op inside [ix0..ix1]) or 100% outside (empty).
        let rx0_f = ix0 as f64;
        let ry0_f = iy0 as f64;
        let rx1_f = ix1 as f64;
        let ry1_f = iy1 as f64;
        let mut any_edge_in_box = false;
        for e in &edges {
            if e.y1 <= ry0_f || e.y0 >= ry1_f {
                continue;
            }
            // Any edge starting/ending strictly inside (ry0_f, ry1_f) implies a vertex/horizontal
            // boundary inside this box (e.g. vertically separated clip rectangles).
            if (e.y0 > ry0_f && e.y0 < ry1_f) || (e.y1 > ry0_f && e.y1 < ry1_f) {
                any_edge_in_box = true;
                break;
            }
            let x_at_y0 = e.x0;
            let x_at_y1 = e.x0 + (e.y1 - e.y0) * e.inv_slope;
            if x_at_y0.max(x_at_y1) <= rx0_f || x_at_y0.min(x_at_y1) >= rx1_f {
                continue;
            }
            let cy0 = e.y0.max(ry0_f);
            let cy1 = e.y1.min(ry1_f);
            if cy1 <= cy0 {
                continue;
            }
            let cx0 = e.x0 + (cy0 - e.y0) * e.inv_slope;
            let cx1 = e.x0 + (cy1 - e.y0) * e.inv_slope;
            if cx0.max(cx1) > rx0_f && cx0.min(cx1) < rx1_f {
                any_edge_in_box = true;
                break;
            }
        }
        if !any_edge_in_box {
            let tx = 0.5 * (rx0_f + rx1_f);
            let ty = 0.5 * (ry0_f + ry1_f);
            let mut winding = 0i32;
            let mut parity = 0i32;
            for e in &edges {
                if ty >= e.y0 && ty < e.y1 {
                    let x = e.x0 + (ty - e.y0) * e.inv_slope;
                    if x < tx {
                        winding += e.dir;
                        parity ^= 1;
                    }
                }
            }
            let inside = match rule {
                FillRule::NonZero => winding != 0,
                FillRule::EvenOdd => (parity & 1) != 0,
            };
            if inside {
                if ix0 > old_x0 || ix1 < old_x1 || iy0 > old_y0 || iy1 < old_y1 {
                    let mut nbx0 = ix1;
                    let mut nbx1 = ix0;
                    let mut nby0 = iy1;
                    let mut nby1 = iy0;
                    for y in iy0..iy1 {
                        let (rx0, rx1) = if use_rows {
                            (self.row_x0[y] as usize, self.row_x1[y] as usize)
                        } else {
                            (old_x0, old_x1)
                        };
                        if rx0 >= rx1 {
                            continue;
                        }
                        let zl = rx0..ix0.min(rx1);
                        if zl.start < zl.end {
                            zero_clip_span(&mut self.alpha, y, w, zl, &mut pending);
                        }
                        let zr = ix1.max(rx0)..rx1;
                        if zr.start < zr.end {
                            zero_clip_span(&mut self.alpha, y, w, zr, &mut pending);
                        }
                        let mut nl = rx0.max(ix0);
                        let mut nr = rx1.min(ix1);
                        let row_off = y * w;
                        while nl < nr && self.alpha[row_off + nl] == 0 {
                            nl += 1;
                        }
                        while nr > nl && self.alpha[row_off + nr - 1] == 0 {
                            nr -= 1;
                        }
                        if nl < nr {
                            self.row_x0[y] = nl.min(u16::MAX as usize) as u16;
                            self.row_x1[y] = nr.min(u16::MAX as usize) as u16;
                            nbx0 = nbx0.min(nl);
                            nbx1 = nbx1.max(nr);
                            nby0 = nby0.min(y);
                            nby1 = nby1.max(y + 1);
                        } else {
                            self.row_x0[y] = w16;
                            self.row_x1[y] = 0;
                        }
                    }
                    if nbx0 < nbx1 && nby0 < nby1 {
                        self.bx0 = nbx0;
                        self.by0 = nby0;
                        self.bx1 = nbx1;
                        self.by1 = nby1;
                    } else {
                        self.bx0 = 0;
                        self.by0 = 0;
                        self.bx1 = 0;
                        self.by1 = 0;
                        self.partial_pixels.clear();
                    }
                }
                return;
            } else {
                for y in iy0..iy1 {
                    let (rx0, rx1) = if use_rows {
                        (self.row_x0[y] as usize, self.row_x1[y] as usize)
                    } else {
                        (old_x0, old_x1)
                    };
                    if rx0 < rx1 {
                        zero_clip_span(&mut self.alpha, y, w, rx0..rx1, &mut pending);
                    }
                    self.row_x0[y] = w16;
                    self.row_x1[y] = 0;
                }
                self.partial_pixels.clear();
                self.bx0 = 0;
                self.by0 = 0;
                self.bx1 = 0;
                self.by1 = 0;
                return;
            }
        }

        // Border-only active-edge scanline sweep: skips all interior pixels where coverage == 1.0
        // (O(perimeter) pixel work per clip instead of O(area)).
        edges.sort_unstable_by(|a, b| a.y0.total_cmp(&b.y0));
        let mut active_edges: Vec<Edge> = Vec::with_capacity(edges.len().min(64));
        let mut edge_cursor = 0usize;
        let mut xings: Vec<(f64, i32)> = Vec::with_capacity(32);
        let mut spans: Vec<(f64, f64)> = Vec::with_capacity(32);
        let mut events: Vec<(f64, i8)> = Vec::with_capacity(64);

        let mut new_bx0 = ix1;
        let mut new_bx1 = ix0;
        let mut new_by0 = iy1;
        let mut new_by1 = iy0;

        for y in iy0..iy1 {
            let y_f = y as f64;
            let y_next = (y + 1) as f64;
            while edge_cursor < edges.len() && edges[edge_cursor].y0 < y_next {
                if edges[edge_cursor].y1 > y_f {
                    active_edges.push(edges[edge_cursor]);
                }
                edge_cursor += 1;
            }
            active_edges.retain(|e| e.y1 > y_f);

            let (rx0, rx1) = if use_rows {
                (self.row_x0[y] as usize, self.row_x1[y] as usize)
            } else {
                (old_x0, old_x1)
            };
            if rx0 >= rx1 {
                continue;
            }

            let zl = rx0..ix0.min(rx1);
            if zl.start < zl.end {
                zero_clip_span(&mut self.alpha, y, w, zl, &mut pending);
            }
            let zr = ix1.max(rx0)..rx1;
            if zr.start < zr.end {
                zero_clip_span(&mut self.alpha, y, w, zr, &mut pending);
            }

            let ax0 = rx0.max(ix0);
            let ax1 = rx1.min(ix1);
            if ax0 >= ax1 || active_edges.is_empty() {
                if ax0 < ax1 {
                    zero_clip_span(&mut self.alpha, y, w, ax0..ax1, &mut pending);
                }
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
                continue;
            }

            let ax0_f = ax0 as f64;
            let ax1_f = ax1 as f64;
            spans.clear();
            for sy in 0..4 {
                let fy = y_f + (sy as f64 + 0.5) * 0.25;
                xings.clear();
                for e in &active_edges {
                    if fy >= e.y0 && fy < e.y1 {
                        let x = e.x0 + (fy - e.y0) * e.inv_slope;
                        xings.push((x, e.dir));
                    }
                }
                if xings.is_empty() {
                    continue;
                }
                xings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                let mut winding = 0i32;
                let mut parity = 0i32;
                for i in 0..xings.len() {
                    let x_start = xings[i].0;
                    winding += xings[i].1;
                    parity ^= 1;
                    let inside_after = match rule {
                        FillRule::NonZero => winding != 0,
                        FillRule::EvenOdd => (parity & 1) != 0,
                    };
                    if inside_after && i + 1 < xings.len() {
                        let x_end = xings[i + 1].0;
                        if x_end > x_start && x_end > ax0_f && x_start < ax1_f {
                            let s = x_start.max(ax0_f);
                            let e = x_end.min(ax1_f);
                            if e > s {
                                spans.push((s, e));
                            }
                        }
                    }
                }
            }

            if spans.is_empty() {
                zero_clip_span(&mut self.alpha, y, w, ax0..ax1, &mut pending);
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
                continue;
            }

            events.clear();
            for &(s, e) in &spans {
                events.push((s, 1));
                events.push((e, -1));
            }
            events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

            let mut prev_x = ax0_f;
            let mut active_sub = 0i32;
            let mut cur_px = ax0;
            let mut ei = 0usize;
            while ei < events.len() {
                let x = events[ei].0;
                if x > prev_x {
                    if active_sub == 0 {
                        let z_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
                        let z_end = (x.floor() as usize).min(ax1);
                        if z_start < z_end {
                            if cur_px < z_start {
                                apply_clip_border(
                                    &mut self.alpha,
                                    y,
                                    w,
                                    cur_px..z_start,
                                    &spans,
                                    &mut pending,
                                    &mut self.partial_pixels,
                                );
                            }
                            zero_clip_span(&mut self.alpha, y, w, z_start..z_end, &mut pending);
                            cur_px = z_end;
                        }
                    } else if active_sub >= 4 {
                        let full_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
                        let full_end = (x.floor() as usize).min(ax1);
                        if full_start < full_end {
                            if cur_px < full_start {
                                apply_clip_border(
                                    &mut self.alpha,
                                    y,
                                    w,
                                    cur_px..full_start,
                                    &spans,
                                    &mut pending,
                                    &mut self.partial_pixels,
                                );
                            }
                            // Interior pixels [full_start..full_end) have exact coverage 1.0: skip!
                            cur_px = full_end;
                        }
                    }
                }
                while ei < events.len() && events[ei].0 == x {
                    active_sub += events[ei].1 as i32;
                    ei += 1;
                }
                prev_x = x;
            }
            let z_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
            if cur_px < z_start {
                apply_clip_border(
                    &mut self.alpha,
                    y,
                    w,
                    cur_px..z_start,
                    &spans,
                    &mut pending,
                    &mut self.partial_pixels,
                );
            }
            if z_start < ax1 {
                zero_clip_span(&mut self.alpha, y, w, z_start..ax1, &mut pending);
            }

            // Tighten row bounds from the new span extremes.
            let mut nl = (events[0].0.floor() as usize).clamp(ax0, ax1);
            let mut nr = (events[events.len() - 1].0.ceil() as usize).clamp(nl, ax1);
            let row_off = y * w;
            while nl < nr && self.alpha[row_off + nl] == 0 {
                nl += 1;
            }
            while nr > nl && self.alpha[row_off + nr - 1] == 0 {
                nr -= 1;
            }
            if nl < nr {
                self.row_x0[y] = nl.min(u16::MAX as usize) as u16;
                self.row_x1[y] = nr.min(u16::MAX as usize) as u16;
                new_bx0 = new_bx0.min(nl);
                new_bx1 = new_bx1.max(nr);
                new_by0 = new_by0.min(y);
                new_by1 = new_by1.max(y + 1);
            } else {
                self.row_x0[y] = w16;
                self.row_x1[y] = 0;
            }
        }

        if new_bx0 < new_bx1 && new_by0 < new_by1 {
            self.bx0 = new_bx0;
            self.by0 = new_by0;
            self.bx1 = new_bx1;
            self.by1 = new_by1;
        } else {
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            self.partial_pixels.clear();
        }
    }

    pub fn intersect_mask(&mut self, other: &[u8]) {
        if self.is_empty() {
            return;
        }
        self.materialize();
        let w = self.width as usize;
        for y in self.by0..self.by1 {
            let off = y * w;
            for x in self.bx0..self.bx1 {
                let i = off + x;
                if let Some(&b) = other.get(i) {
                    let a = self.alpha[i];
                    if a > 0 {
                        self.alpha[i] = ((a as u16 * b as u16 + 127) / 255) as u8;
                    }
                }
            }
        }
        self.recompute_bounds_and_partials(self.bx0, self.by0, self.bx1, self.by1);
    }

    /// Intersect this mask in place with another `ClipMask` (handling rect-only masks efficiently).
    pub fn intersect_clip_mask(&mut self, other: &ClipMask) {
        if self.is_empty() {
            return;
        }
        if other.is_empty() {
            self.clear_all_with_flush(None);
            return;
        }
        if other.is_rect_only() {
            if let Some([rx0, ry0, rx1, ry1]) = other.rect_f {
                if self.intersect_axis_rect(rx0, ry0, rx1, ry1) {
                    return;
                }
                let nx0 = self.bx0.max(other.bx0);
                let ny0 = self.by0.max(other.by0);
                let nx1 = self.bx1.min(other.bx1);
                let ny1 = self.by1.min(other.by1);
                if nx0 >= nx1 || ny0 >= ny1 {
                    self.clear_all_with_flush(None);
                    return;
                }
                let w = self.width as usize;
                let cref = other.clip_ref(self.bx0, self.by0, self.bx1, self.by1);
                for y in self.by0..self.by1 {
                    let off = y * w;
                    for x in self.bx0..self.bx1 {
                        let i = off + x;
                        let a = self.alpha[i];
                        if a > 0 {
                            let b = cref.at(off, x, y);
                            self.alpha[i] = ((a as u16 * b as u16 + 127) / 255) as u8;
                        }
                    }
                }
                self.recompute_bounds_and_partials(nx0, ny0, nx1, ny1);
                return;
            }
            self.clear_all_with_flush(None);
            return;
        }
        let nx0 = self.bx0.max(other.bx0);
        let ny0 = self.by0.max(other.by0);
        let nx1 = self.bx1.min(other.bx1);
        let ny1 = self.by1.min(other.by1);
        if nx0 >= nx1 || ny0 >= ny1 {
            self.clear_all_with_flush(None);
            return;
        }
        let w = self.width as usize;
        if self.is_rect_only() {
            let cref = self.clip_ref(nx0, ny0, nx1, ny1);
            let h = self.height as usize;
            let mut alpha = vec![0u8; w * h];
            for y in ny0..ny1 {
                let off = y * w;
                for x in nx0..nx1 {
                    let i = off + x;
                    let b = other.alpha[i];
                    if b > 0 {
                        let a = cref.at(off, x, y);
                        if a > 0 {
                            alpha[i] = ((a as u16 * b as u16 + 127) / 255) as u8;
                        }
                    }
                }
            }
            *self = ClipMask::from_alpha_roi(self.width, self.height, alpha, nx0, ny0, nx1, ny1);
            return;
        }
        // Both materialized: zero outside [nx0..nx1, ny0..ny1] and multiply inside.
        for y in self.by0..ny0 {
            let off = y * w;
            self.alpha[off + self.bx0..off + self.bx1].fill(0);
        }
        for y in ny1..self.by1 {
            let off = y * w;
            self.alpha[off + self.bx0..off + self.bx1].fill(0);
        }
        for y in ny0..ny1 {
            let off = y * w;
            if self.bx0 < nx0 {
                self.alpha[off + self.bx0..off + nx0].fill(0);
            }
            if nx1 < self.bx1 {
                self.alpha[off + nx1..off + self.bx1].fill(0);
            }
            for x in nx0..nx1 {
                let i = off + x;
                let a = self.alpha[i];
                if a > 0 {
                    let b = other.alpha[i];
                    self.alpha[i] = ((a as u16 * b as u16 + 127) / 255) as u8;
                }
            }
        }
        self.recompute_bounds_and_partials(nx0, ny0, nx1, ny1);
    }

    /// Tight bounding box `(min_x, min_y, max_x_excl, max_y_excl)` of pixels with `alpha > 0`.
    #[inline]
    pub fn non_zero_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        if self.bx0 < self.bx1 && self.by0 < self.by1 {
            Some((
                self.bx0 as u32,
                self.by0 as u32,
                self.bx1 as u32,
                self.by1 as u32,
            ))
        } else {
            None
        }
    }

    /// Build a pre-sorted `ClipBatchOp::Intersect` directly from a user-space `Path` + `ctm`
    /// without allocating an intermediate transformed `Path`.
    pub(crate) fn build_batch_intersect_transformed(
        path: &Path,
        ctm: [f64; 6],
        rule: FillRule,
        w: usize,
        h: usize,
        clip_y0: usize,
        clip_y1: usize,
    ) -> Option<ClipBatchOp> {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut any_pts = false;
        let clip_y0_f = clip_y0 as f64;
        let clip_y1_f = clip_y1 as f64;
        let total_pts = path.total_points();
        let mut edges = Vec::with_capacity(total_pts);
        for (sp_pts, _) in path.iter_subpaths() {
            let n = sp_pts.len();
            if n < 2 {
                continue;
            }
            let (mut px, mut py) = mat_transform_point(ctm, sp_pts[0].0, sp_pts[0].1);
            let first = (px, py);
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
            any_pts = true;
            for i in 0..n {
                let (nx, ny) = if i + 1 < n {
                    let p = mat_transform_point(ctm, sp_pts[i + 1].0, sp_pts[i + 1].1);
                    min_x = min_x.min(p.0);
                    min_y = min_y.min(p.1);
                    max_x = max_x.max(p.0);
                    max_y = max_y.max(p.1);
                    p
                } else {
                    first
                };
                let (mut x0, mut y0, mut x1, mut y1) = (px, py, nx, ny);
                px = nx;
                py = ny;
                if (y1 - y0).abs() < 1e-12 {
                    continue;
                }
                let dir = if y1 > y0 {
                    1
                } else {
                    std::mem::swap(&mut x0, &mut x1);
                    std::mem::swap(&mut y0, &mut y1);
                    -1
                };
                if y1 <= clip_y0_f || y0 >= clip_y1_f {
                    continue;
                }
                edges.push(Edge {
                    x0,
                    y0,
                    y1,
                    dir,
                    inv_slope: (x1 - x0) / (y1 - y0),
                });
            }
        }
        if !any_pts || edges.is_empty() {
            return None;
        }
        let py_min = (min_y.floor() as isize).clamp(0, h as isize) as usize;
        let py_max = (max_y.ceil() as isize).clamp(0, h as isize) as usize;
        let px_min = (min_x.floor() as isize).clamp(0, w as isize) as usize;
        let px_max = (max_x.ceil() as isize).clamp(0, w as isize) as usize;
        let iy0 = clip_y0.max(py_min);
        let iy1 = clip_y1.min(py_max);
        if iy0 >= iy1 || px_min >= px_max {
            return None;
        }
        edges.sort_unstable_by(|a, b| a.y0.total_cmp(&b.y0));
        Some(ClipBatchOp::Intersect {
            edges,
            rule,
            py_min,
            py_max,
            px_min,
            px_max,
        })
    }

    /// Build a pre-sorted `ClipBatchOp::Intersect` clipped to `[clip_y0..clip_y1]`.
    /// Returns `None` if `path` has empty bounds or no edges in `[clip_y0..clip_y1]`.
    pub(crate) fn build_batch_intersect(
        path: &Path,
        rule: FillRule,
        w: usize,
        h: usize,
        clip_y0: usize,
        clip_y1: usize,
    ) -> Option<ClipBatchOp> {
        let bounds = path.bounds()?;
        let py_min = (bounds[1].floor() as isize).clamp(0, h as isize) as usize;
        let py_max = (bounds[3].ceil() as isize).clamp(0, h as isize) as usize;
        let px_min = (bounds[0].floor() as isize).clamp(0, w as isize) as usize;
        let px_max = (bounds[2].ceil() as isize).clamp(0, w as isize) as usize;
        let iy0 = clip_y0.max(py_min);
        let iy1 = clip_y1.min(py_max);
        if iy0 >= iy1 || px_min >= px_max {
            return None;
        }
        let mut edges = build_edges_clipped(path, iy0 as f64, iy1 as f64);
        if edges.is_empty() {
            return None;
        }
        edges.sort_unstable_by(|a, b| a.y0.total_cmp(&b.y0));
        Some(ClipBatchOp::Intersect {
            edges,
            rule,
            py_min,
            py_max,
            px_min,
            px_max,
        })
    }

    /// Execute a batch of consecutive clip-intersections and full-clip opaque Normal fills
    /// in parallel across disjoint horizontal strips (exact pixel-for-pixel equivalence with
    /// sequential execution, zero per-op heap allocations, and fast 2-edge no-sort scanlines).
    pub(crate) fn apply_clip_batch(
        &mut self,
        pixmap: &mut Pixmap,
        ops: &[ClipBatchOp],
        pending_fill: &mut Option<[u8; 4]>,
        flush_final_fill: bool,
        chain_prev: Option<[u8; 4]>,
    ) {
        if self.is_empty() {
            *pending_fill = None;
            return;
        }
        if ops.is_empty() {
            if flush_final_fill {
                if let Some(rgba) = pending_fill.take() {
                    self.flush_interior_fill(pixmap, rgba);
                }
            }
            return;
        }
        // Clipping a still-rectangular mask to nothing (an empty `W n` path) with no deferred
        // fill to flush just empties it; no need to materialize the rectangle first.
        if self.alpha.is_empty()
            && pending_fill.is_none()
            && matches!(ops.first(), Some(ClipBatchOp::ClearAll))
        {
            self.clear_all_with_flush(None);
            return;
        }
        // A still-rectangular clip (e.g. the full page before a first `W`) only needs
        // materializing where every intersected path can cover: outside the paths' bounds the
        // result is zero anyway, so shrink the box first instead of filling and then clearing it.
        if self.alpha.is_empty() && pending_fill.is_none() {
            let mut b = [self.bx0, self.by0, self.bx1, self.by1];
            let all_intersect = ops.iter().all(|op| {
                if let ClipBatchOp::Intersect { px_min, px_max, py_min, py_max, .. } = op {
                    b = [b[0].max(*px_min), b[1].max(*py_min), b[2].min(*px_max), b[3].min(*py_max)];
                    true
                } else {
                    false
                }
            });
            if all_intersect && b[0] < b[2] && b[1] < b[3] {
                [self.bx0, self.by0, self.bx1, self.by1] = b;
            }
        }
        self.materialize();

        let w = self.width as usize;
        let use_rows = self.width <= u16::MAX as u32;
        if !use_rows {
            // Ultra-wide fallback (> 65535 px): flush final fill and handle sequentially.
            let mut cur_pending = *pending_fill;
            for op in ops {
                if self.is_empty() {
                    cur_pending = None;
                    break;
                }
                match op {
                    ClipBatchOp::ClearAll => {
                        self.clear_all_with_flush(cur_pending.map(|c| (&mut *pixmap, c)));
                        cur_pending = None;
                    }
                    ClipBatchOp::FillAll(rgba) => {
                        self.paint_partial_pixels(pixmap, *rgba);
                        cur_pending = Some(*rgba);
                    }
                    ClipBatchOp::Intersect { .. } => {
                        // Execute single strip over full height
                        let old_y0 = self.by0;
                        let old_y1 = self.by1;
                        let (_, _, _, _) = process_clip_strip(
                            old_y0,
                            old_y1,
                            w,
                            self.bx0,
                            self.bx1,
                            false,
                            &mut self.alpha[old_y0 * w..old_y1 * w],
                            &mut pixmap.data[old_y0 * w * 4..old_y1 * w * 4],
                            &mut self.row_x0[old_y0..old_y1],
                            &mut self.row_x1[old_y0..old_y1],
                            std::slice::from_ref(op),
                            cur_pending,
                            false,
                            None,
                        );
                        self.recompute_bounds_and_partials(self.bx0, self.by0, self.bx1, self.by1);
                    }
                }
            }
            if flush_final_fill {
                if let Some(rgba) = cur_pending.take() {
                    self.flush_interior_fill(pixmap, rgba);
                }
            }
            *pending_fill = cur_pending;
            return;
        }

        let by0 = self.by0;
        let by1 = self.by1;
        let bx0 = self.bx0;
        let bx1 = self.bx1;
        let active_rows = by1 - by0;
        let init_pending = *pending_fill;

        // Track what the final pending fill color would be if any interior pixels survive.
        let mut final_pending = init_pending;
        for op in ops {
            match op {
                ClipBatchOp::FillAll(rgba) => final_pending = Some(*rgba),
                ClipBatchOp::ClearAll => final_pending = None,
                ClipBatchOp::Intersect { .. } => {}
            }
        }

        let use_par = active_rows >= 64
            && (ops.len() >= 16 || active_rows.saturating_mul(bx1 - bx0) >= 65_536);
        let (new_bx0, new_by0, new_bx1, new_by1) = if use_par {
            let strip_h = ((active_rows + 31) / 32).max(8);
            let alpha_slice = &mut self.alpha[by0 * w..by1 * w];
            let pix_slice = &mut pixmap.data[by0 * w * 4..by1 * w * 4];
            let rx0_slice = &mut self.row_x0[by0..by1];
            let rx1_slice = &mut self.row_x1[by0..by1];

            alpha_slice
                .par_chunks_mut(w * strip_h)
                .zip(pix_slice.par_chunks_mut(w * 4 * strip_h))
                .zip(rx0_slice.par_chunks_mut(strip_h))
                .zip(rx1_slice.par_chunks_mut(strip_h))
                .enumerate()
                .map(|(si, (((sa, sp), sr0), sr1))| {
                    let sy0 = by0 + si * strip_h;
                    let sy1 = sy0 + sr0.len();
                    process_clip_strip(
                        sy0,
                        sy1,
                        w,
                        bx0,
                        bx1,
                        true,
                        sa,
                        sp,
                        sr0,
                        sr1,
                        ops,
                        init_pending,
                        flush_final_fill,
                        chain_prev,
                    )
                })
                .reduce(
                    || (usize::MAX, usize::MAX, 0usize, 0usize),
                    |a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
                )
        } else {
            process_clip_strip(
                by0,
                by1,
                w,
                bx0,
                bx1,
                true,
                &mut self.alpha[by0 * w..by1 * w],
                &mut pixmap.data[by0 * w * 4..by1 * w * 4],
                &mut self.row_x0[by0..by1],
                &mut self.row_x1[by0..by1],
                ops,
                init_pending,
                flush_final_fill,
                chain_prev,
            )
        };

        self.partial_pixels.clear();
        if new_bx0 < new_bx1 && new_by0 < new_by1 {
            self.bx0 = new_bx0;
            self.by0 = new_by0;
            self.bx1 = new_bx1;
            self.by1 = new_by1;
            *pending_fill = if flush_final_fill { None } else { final_pending };
        } else {
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            *pending_fill = None;
        }
    }
}

pub(crate) enum ClipBatchOp {
    Intersect {
        edges: Vec<Edge>,
        rule: FillRule,
        py_min: usize,
        py_max: usize,
        px_min: usize,
        px_max: usize,
    },
    FillAll([u8; 4]),
    ClearAll,
}

#[inline]
fn zero_strip_span(
    strip_alpha: &mut [u8],
    strip_pix: &mut [u8],
    local_y: usize,
    w: usize,
    range: std::ops::Range<usize>,
    pending: Option<[u8; 4]>,
) {
    let row_off = local_y * w;
    if let Some(rgba) = pending {
        let arow = &strip_alpha[row_off..row_off + w];
        let drow = &mut strip_pix[row_off * 4..(row_off + w) * 4];
        for x in range.clone() {
            if arow[x] == 255 {
                let off = x * 4;
                drow[off..off + 4].copy_from_slice(&rgba);
            }
        }
    }
    strip_alpha[row_off + range.start..row_off + range.end].fill(0);
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn apply_strip_border(
    strip_alpha: &mut [u8],
    strip_pix: &mut [u8],
    local_y: usize,
    w: usize,
    range: std::ops::Range<usize>,
    spans: &[(f64, f64)],
    pending: Option<[u8; 4]>,
    partials_built: bool,
    strip_partials: &mut Vec<u32>,
) {
    let row_off = local_y * w;
    for x in range {
        let prev = strip_alpha[row_off + x];
        if prev == 0 {
            continue;
        }
        let px0 = x as f64;
        let px1 = (x + 1) as f64;
        let mut cov = 0.0f64;
        for &(s, e) in spans {
            let ol = e.min(px1) - s.max(px0);
            if ol > 0.0 {
                cov += ol * 0.25;
            }
        }
        if cov >= 1.0 - 1e-6 {
            continue;
        }
        let cov_u8 = (cov.clamp(0.0, 1.0) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let new_a = prev.min(cov_u8);
        if new_a == prev {
            continue;
        }
        if prev == 255 {
            if let Some(rgba) = pending {
                let off = (row_off + x) * 4;
                strip_pix[off..off + 4].copy_from_slice(&rgba);
            }
            if partials_built && new_a > 0 && new_a < 255 {
                strip_partials.push((row_off + x) as u32);
            }
        }
        strip_alpha[row_off + x] = new_a;
    }
}

#[inline]
fn paint_strip_partials(
    strip_alpha: &[u8],
    strip_pix: &mut [u8],
    strip_partials: &mut Vec<u32>,
    rgba: [u8; 4],
    prev: Option<[u8; 4]>,
) {
    if strip_partials.is_empty() {
        return;
    }
    // The clip only shrinks between fills of a batch, so this fill's samples are a subset of
    // those the previous fill painted: replace that colour on them instead of compositing over
    // the pixel, which would let the colours outside the clip leak back in at every edge.
    let prev = prev.filter(|p| p[3] == 255 && rgba[3] == 255);
    let sr = rgba[0] as u32;
    let sg = rgba[1] as u32;
    let sb = rgba[2] as u32;
    let mut dead = 0usize;
    for &idx in strip_partials.iter() {
        let ca = strip_alpha[idx as usize];
        if ca == 0 || ca == 255 {
            dead += 1;
            continue;
        }
        let off = idx as usize * 4;
        let da = strip_pix[off + 3] as u32;
        if let (255, Some(p)) = (da, prev) {
            let a = ca as i32;
            for k in 0..3 {
                let d = a * (rgba[k] as i32 - p[k] as i32);
                let d = if d >= 0 { (d + 127) / 255 } else { (d - 127) / 255 };
                strip_pix[off + k] = (strip_pix[off + k] as i32 + d).clamp(0, 255) as u8;
            }
        } else         if da == 255 {
            let a = ca as u32;
            let inv = 255 - a;
            strip_pix[off] = ((sr * a + strip_pix[off] as u32 * inv + 127) / 255) as u8;
            strip_pix[off + 1] = ((sg * a + strip_pix[off + 1] as u32 * inv + 127) / 255) as u8;
            strip_pix[off + 2] = ((sb * a + strip_pix[off + 2] as u32 * inv + 127) / 255) as u8;
            strip_pix[off + 3] = 255;
        } else if da == 0 {
            strip_pix[off] = rgba[0];
            strip_pix[off + 1] = rgba[1];
            strip_pix[off + 2] = rgba[2];
            strip_pix[off + 3] = ca;
        } else {
            let a = ca as u32;
            let dw = (da * (255 - a) + 127) / 255;
            let out_a = (a + dw).max(1);
            let half = out_a >> 1;
            strip_pix[off] = ((sr * a + strip_pix[off] as u32 * dw + half) / out_a).min(255) as u8;
            strip_pix[off + 1] =
                ((sg * a + strip_pix[off + 1] as u32 * dw + half) / out_a).min(255) as u8;
            strip_pix[off + 2] =
                ((sb * a + strip_pix[off + 2] as u32 * dw + half) / out_a).min(255) as u8;
            strip_pix[off + 3] = out_a.min(255) as u8;
        }
    }
    if dead > 256 && dead * 2 >= strip_partials.len() {
        strip_partials.retain(|&idx| {
            let a = strip_alpha[idx as usize];
            a > 0 && a < 255
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn process_clip_strip(
    sy0: usize,
    sy1: usize,
    w: usize,
    init_bx0: usize,
    init_bx1: usize,
    use_rows: bool,
    strip_alpha: &mut [u8],
    strip_pix: &mut [u8],
    strip_row_x0: &mut [u16],
    strip_row_x1: &mut [u16],
    ops: &[ClipBatchOp],
    mut pending: Option<[u8; 4]>,
    flush_final_fill: bool,
    chain_prev: Option<[u8; 4]>,
) -> (usize, usize, usize, usize) {
    let w16 = w.min(u16::MAX as usize) as u16;
    // Compute initial tight local bounding box of this strip.
    let mut sbx0 = usize::MAX;
    let mut sbx1 = 0usize;
    let mut sby0 = usize::MAX;
    let mut sby1 = 0usize;
    if use_rows {
        for y in sy0..sy1 {
            let ly = y - sy0;
            let rx0 = strip_row_x0[ly] as usize;
            let rx1 = strip_row_x1[ly] as usize;
            if rx0 < rx1 {
                sbx0 = sbx0.min(rx0);
                sbx1 = sbx1.max(rx1);
                sby0 = sby0.min(y);
                sby1 = sby1.max(y + 1);
            }
        }
    } else {
        sbx0 = init_bx0;
        sbx1 = init_bx1;
        sby0 = sy0;
        sby1 = sy1;
    }
    if sbx0 >= sbx1 || sby0 >= sby1 {
        return (usize::MAX, usize::MAX, 0, 0);
    }

    let mut partials_built = false;
    let mut strip_partials: Vec<u32> = Vec::new();
    let mut active_edges: Vec<Edge> = Vec::with_capacity(64);
    let mut xings: Vec<(f64, i32)> = Vec::with_capacity(32);
    let mut spans: Vec<(f64, f64)> = Vec::with_capacity(32);
    let mut events: Vec<(f64, i8)> = Vec::with_capacity(64);

    let clear_strip = |sby0: usize,
                       sby1: usize,
                       sbx0: usize,
                       sbx1: usize,
                       strip_alpha: &mut [u8],
                       strip_pix: &mut [u8],
                       strip_row_x0: &mut [u16],
                       strip_row_x1: &mut [u16],
                       pending: Option<[u8; 4]>| {
        for y in sby0..sby1 {
            let ly = y - sy0;
            let (rx0, rx1) = if use_rows {
                (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
            } else {
                (sbx0, sbx1)
            };
            if rx0 < rx1 {
                zero_strip_span(strip_alpha, strip_pix, ly, w, rx0..rx1, pending);
            }
            if use_rows {
                strip_row_x0[ly] = w16;
                strip_row_x1[ly] = 0;
            }
        }
    };

    for op in ops {
        if sbx0 >= sbx1 || sby0 >= sby1 {
            break;
        }
        match op {
            ClipBatchOp::ClearAll => {
                clear_strip(
                    sby0,
                    sby1,
                    sbx0,
                    sbx1,
                    strip_alpha,
                    strip_pix,
                    strip_row_x0,
                    strip_row_x1,
                    pending,
                );
                pending = None;
                sbx0 = usize::MAX;
                sbx1 = 0;
                sby0 = usize::MAX;
                sby1 = 0;
                break;
            }
            ClipBatchOp::FillAll(rgba) => {
                if !partials_built {
                    for y in sby0..sby1 {
                        let ly = y - sy0;
                        let (rx0, rx1) = if use_rows {
                            (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                        } else {
                            (sbx0, sbx1)
                        };
                        let row_off = ly * w;
                        for x in rx0..rx1 {
                            let a = strip_alpha[row_off + x];
                            if a > 0 && a < 255 {
                                strip_partials.push((row_off + x) as u32);
                            }
                        }
                    }
                    partials_built = true;
                }
                paint_strip_partials(strip_alpha, strip_pix, &mut strip_partials, *rgba, pending.or(chain_prev));
                pending = Some(*rgba);
            }
            ClipBatchOp::Intersect {
                edges,
                rule,
                py_min,
                py_max,
                px_min,
                px_max,
            } => {
                let old_x0 = sbx0;
                let old_x1 = sbx1;
                let old_y0 = sby0;
                let old_y1 = sby1;
                let iy0 = old_y0.max(*py_min);
                let iy1 = old_y1.min(*py_max);
                let ix0 = old_x0.max(*px_min);
                let ix1 = old_x1.min(*px_max);
                if iy0 >= iy1 || ix0 >= ix1 || edges.is_empty() {
                    clear_strip(
                        old_y0,
                        old_y1,
                        old_x0,
                        old_x1,
                        strip_alpha,
                        strip_pix,
                        strip_row_x0,
                        strip_row_x1,
                        pending,
                    );
                    pending = None;
                    sbx0 = usize::MAX;
                    sbx1 = 0;
                    sby0 = usize::MAX;
                    sby1 = 0;
                    break;
                }

                // Zero rows outside [iy0..iy1)
                for y in old_y0..iy0.min(old_y1) {
                    let ly = y - sy0;
                    let (rx0, rx1) = if use_rows {
                        (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                    } else {
                        (old_x0, old_x1)
                    };
                    if rx0 < rx1 {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, rx0..rx1, pending);
                    }
                    if use_rows {
                        strip_row_x0[ly] = w16;
                        strip_row_x1[ly] = 0;
                    }
                }
                for y in iy1.max(old_y0)..old_y1 {
                    let ly = y - sy0;
                    let (rx0, rx1) = if use_rows {
                        (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                    } else {
                        (old_x0, old_x1)
                    };
                    if rx0 < rx1 {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, rx0..rx1, pending);
                    }
                    if use_rows {
                        strip_row_x0[ly] = w16;
                        strip_row_x1[ly] = 0;
                    }
                }

                // Exact Jordan-curve strip check: if no edge crosses [ix0..ix1] x [iy0..iy1],
                // the entire strip box is either 100% inside or 100% outside!
                let rx0_f = ix0 as f64;
                let ry0_f = iy0 as f64;
                let rx1_f = ix1 as f64;
                let ry1_f = iy1 as f64;
                let mut any_edge_in_box = false;
                for e in edges {
                    if e.y0 >= ry1_f {
                        break;
                    }
                    if e.y1 <= ry0_f {
                        continue;
                    }
                    if (e.y0 > ry0_f && e.y0 < ry1_f) || (e.y1 > ry0_f && e.y1 < ry1_f) {
                        any_edge_in_box = true;
                        break;
                    }
                    let cy0 = e.y0.max(ry0_f);
                    let cy1 = e.y1.min(ry1_f);
                    let cx0 = e.x0 + (cy0 - e.y0) * e.inv_slope;
                    let cx1 = e.x0 + (cy1 - e.y0) * e.inv_slope;
                    if cx0.max(cx1) > rx0_f && cx0.min(cx1) < rx1_f {
                        any_edge_in_box = true;
                        break;
                    }
                }
                if !any_edge_in_box {
                    let tx = 0.5 * (rx0_f + rx1_f);
                    let ty = 0.5 * (ry0_f + ry1_f);
                    let mut winding = 0i32;
                    let mut parity = 0i32;
                    for e in edges {
                        if e.y0 > ty {
                            break;
                        }
                        if ty < e.y1 {
                            let x = e.x0 + (ty - e.y0) * e.inv_slope;
                            if x < tx {
                                winding += e.dir;
                                parity ^= 1;
                            }
                        }
                    }
                    let inside = match rule {
                        FillRule::NonZero => winding != 0,
                        FillRule::EvenOdd => (parity & 1) != 0,
                    };
                    if inside {
                        if ix0 > old_x0 || ix1 < old_x1 || iy0 > old_y0 || iy1 < old_y1 {
                            let mut nbx0 = ix1;
                            let mut nbx1 = ix0;
                            let mut nby0 = iy1;
                            let mut nby1 = iy0;
                            for y in iy0..iy1 {
                                let ly = y - sy0;
                                let (rx0, rx1) = if use_rows {
                                    (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                                } else {
                                    (old_x0, old_x1)
                                };
                                if rx0 >= rx1 {
                                    continue;
                                }
                                let zl = rx0..ix0.min(rx1);
                                if zl.start < zl.end {
                                    zero_strip_span(strip_alpha, strip_pix, ly, w, zl, pending);
                                }
                                let zr = ix1.max(rx0)..rx1;
                                if zr.start < zr.end {
                                    zero_strip_span(strip_alpha, strip_pix, ly, w, zr, pending);
                                }
                                let mut nl = rx0.max(ix0);
                                let mut nr = rx1.min(ix1);
                                let row_off = ly * w;
                                while nl < nr && strip_alpha[row_off + nl] == 0 {
                                    nl += 1;
                                }
                                while nr > nl && strip_alpha[row_off + nr - 1] == 0 {
                                    nr -= 1;
                                }
                                if nl < nr {
                                    if use_rows {
                                        strip_row_x0[ly] = nl.min(u16::MAX as usize) as u16;
                                        strip_row_x1[ly] = nr.min(u16::MAX as usize) as u16;
                                    }
                                    nbx0 = nbx0.min(nl);
                                    nbx1 = nbx1.max(nr);
                                    nby0 = nby0.min(y);
                                    nby1 = nby1.max(y + 1);
                                } else if use_rows {
                                    strip_row_x0[ly] = w16;
                                    strip_row_x1[ly] = 0;
                                }
                            }
                            sbx0 = nbx0;
                            sbx1 = nbx1;
                            sby0 = nby0;
                            sby1 = nby1;
                        }
                        continue;
                    } else {
                        clear_strip(
                            iy0,
                            iy1,
                            old_x0,
                            old_x1,
                            strip_alpha,
                            strip_pix,
                            strip_row_x0,
                            strip_row_x1,
                            pending,
                        );
                        pending = None;
                        sbx0 = usize::MAX;
                        sbx1 = 0;
                        sby0 = usize::MAX;
                        sby1 = 0;
                        break;
                    }
                }

                // Scanline sweep over [iy0..iy1) reusing thread-local scratch buffers.
                active_edges.clear();
                let mut edge_cursor = 0usize;
                let iy0_f = iy0 as f64;
                while edge_cursor < edges.len() && edges[edge_cursor].y0 < iy0_f {
                    if edges[edge_cursor].y1 > iy0_f {
                        active_edges.push(edges[edge_cursor]);
                    }
                    edge_cursor += 1;
                }

                let mut new_bx0 = ix1;
                let mut new_bx1 = ix0;
                let mut new_by0 = iy1;
                let mut new_by1 = iy0;

                for y in iy0..iy1 {
                    let ly = y - sy0;
                    let y_f = y as f64;
                    let y_next = (y + 1) as f64;
                    while edge_cursor < edges.len() && edges[edge_cursor].y0 < y_next {
                        if edges[edge_cursor].y1 > y_f {
                            active_edges.push(edges[edge_cursor]);
                        }
                        edge_cursor += 1;
                    }
                    active_edges.retain(|e| e.y1 > y_f);

                    let (rx0, rx1) = if use_rows {
                        (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                    } else {
                        (old_x0, old_x1)
                    };
                    if rx0 >= rx1 {
                        continue;
                    }

                    let zl = rx0..ix0.min(rx1);
                    if zl.start < zl.end {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, zl, pending);
                    }
                    let zr = ix1.max(rx0)..rx1;
                    if zr.start < zr.end {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, zr, pending);
                    }

                    let ax0 = rx0.max(ix0);
                    let ax1 = rx1.min(ix1);
                    if ax0 >= ax1 || active_edges.is_empty() {
                        if ax0 < ax1 {
                            zero_strip_span(strip_alpha, strip_pix, ly, w, ax0..ax1, pending);
                        }
                        if use_rows {
                            strip_row_x0[ly] = w16;
                            strip_row_x1[ly] = 0;
                        }
                        continue;
                    }

                    // Fast 2-edge no-sort scanline path (covers >95% of rows in simple/convex clips):
                    // zero sorting, zero spans/events vectors, and instant skip when [rx0..rx1) is
                    // strictly contained inside the new clip span!
                    if active_edges.len() == 2 {
                        let e0 = active_edges[0];
                        let e1 = active_edges[1];
                        if e0.y0 <= y_f
                            && e0.y1 >= y_next
                            && e1.y0 <= y_f
                            && e1.y1 >= y_next
                            && (*rule == FillRule::EvenOdd || e0.dir + e1.dir == 0)
                        {
                            let a0 = e0.x0 + (y_f - e0.y0) * e0.inv_slope;
                            let a1 = a0 + e0.inv_slope;
                            let b0 = e1.x0 + (y_f - e1.y0) * e1.inv_slope;
                            let b1 = b0 + e1.inv_slope;
                            let (a_min, a_max) = if a0 <= a1 { (a0, a1) } else { (a1, a0) };
                            let (b_min, b_max) = if b0 <= b1 { (b0, b1) } else { (b1, b0) };
                            let sep = if a_max <= b_min {
                                Some((e0, e1, a_min, a_max, b_min, b_max))
                            } else if b_max <= a_min {
                                Some((e1, e0, b_min, b_max, a_min, a_max))
                            } else {
                                None
                            };
                            if let Some((le, re, l_min, l_max, r_min, r_max)) = sep {
                                let ax0_f = ax0 as f64;
                                let ax1_f = ax1 as f64;
                                if l_max <= ax0_f && r_min >= ax1_f {
                                    // 100% contained! Zero alpha reads/writes needed!
                                    if use_rows {
                                        strip_row_x0[ly] = ax0.min(u16::MAX as usize) as u16;
                                        strip_row_x1[ly] = ax1.min(u16::MAX as usize) as u16;
                                    }
                                    new_bx0 = new_bx0.min(ax0);
                                    new_bx1 = new_bx1.max(ax1);
                                    new_by0 = new_by0.min(y);
                                    new_by1 = new_by1.max(y + 1);
                                    continue;
                                }
                                if r_max <= ax0_f || l_min >= ax1_f {
                                    zero_strip_span(strip_alpha, strip_pix, ly, w, ax0..ax1, pending);
                                    if use_rows {
                                        strip_row_x0[ly] = w16;
                                        strip_row_x1[ly] = 0;
                                    }
                                    continue;
                                }
                                let zl_end =
                                    (l_min.floor() as isize).clamp(ax0 as isize, ax1 as isize)
                                        as usize;
                                let zr_start =
                                    (r_max.ceil() as isize).clamp(zl_end as isize, ax1 as isize)
                                        as usize;
                                let full_start = (l_max.ceil() as isize)
                                    .clamp(zl_end as isize, zr_start as isize)
                                    as usize;
                                let full_end = (r_min.floor() as isize)
                                    .clamp(full_start as isize, zr_start as isize)
                                    as usize;
                                if ax0 < zl_end {
                                    zero_strip_span(
                                        strip_alpha,
                                        strip_pix,
                                        ly,
                                        w,
                                        ax0..zl_end,
                                        pending,
                                    );
                                }
                                if zr_start < ax1 {
                                    zero_strip_span(
                                        strip_alpha,
                                        strip_pix,
                                        ly,
                                        w,
                                        zr_start..ax1,
                                        pending,
                                    );
                                }
                                if zl_end < full_start || full_end < zr_start {
                                    let xl0 = le.x0 + (y_f + 0.125 - le.y0) * le.inv_slope;
                                    let xls = 0.25 * le.inv_slope;
                                    let xr0 = re.x0 + (y_f + 0.125 - re.y0) * re.inv_slope;
                                    let xrs = 0.25 * re.inv_slope;
                                    let s4 = [
                                        (xl0.max(ax0_f), xr0.min(ax1_f)),
                                        ((xl0 + xls).max(ax0_f), (xr0 + xrs).min(ax1_f)),
                                        ((xl0 + 2.0 * xls).max(ax0_f), (xr0 + 2.0 * xrs).min(ax1_f)),
                                        ((xl0 + 3.0 * xls).max(ax0_f), (xr0 + 3.0 * xrs).min(ax1_f)),
                                    ];
                                    if zl_end < full_start {
                                        apply_strip_border(
                                            strip_alpha,
                                            strip_pix,
                                            ly,
                                            w,
                                            zl_end..full_start,
                                            &s4,
                                            pending,
                                            partials_built,
                                            &mut strip_partials,
                                        );
                                    }
                                    if full_end < zr_start {
                                        apply_strip_border(
                                            strip_alpha,
                                            strip_pix,
                                            ly,
                                            w,
                                            full_end..zr_start,
                                            &s4,
                                            pending,
                                            partials_built,
                                            &mut strip_partials,
                                        );
                                    }
                                }
                                let mut nl = zl_end;
                                let mut nr = zr_start;
                                let row_off = ly * w;
                                while nl < nr && strip_alpha[row_off + nl] == 0 {
                                    nl += 1;
                                }
                                while nr > nl && strip_alpha[row_off + nr - 1] == 0 {
                                    nr -= 1;
                                }
                                if nl < nr {
                                    if use_rows {
                                        strip_row_x0[ly] = nl.min(u16::MAX as usize) as u16;
                                        strip_row_x1[ly] = nr.min(u16::MAX as usize) as u16;
                                    }
                                    new_bx0 = new_bx0.min(nl);
                                    new_bx1 = new_bx1.max(nr);
                                    new_by0 = new_by0.min(y);
                                    new_by1 = new_by1.max(y + 1);
                                } else if use_rows {
                                    strip_row_x0[ly] = w16;
                                    strip_row_x1[ly] = 0;
                                }
                                continue;
                            }
                        }
                    }

                    // General multi-edge / vertex-row scanline sweep.
                    let ax0_f = ax0 as f64;
                    let ax1_f = ax1 as f64;
                    spans.clear();
                    for sy in 0..4 {
                        let fy = y_f + (sy as f64 + 0.5) * 0.25;
                        xings.clear();
                        for e in &active_edges {
                            if fy >= e.y0 && fy < e.y1 {
                                let x = e.x0 + (fy - e.y0) * e.inv_slope;
                                xings.push((x, e.dir));
                            }
                        }
                        if xings.is_empty() {
                            continue;
                        }
                        xings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                        let mut winding = 0i32;
                        let mut parity = 0i32;
                        for i in 0..xings.len() {
                            let x_start = xings[i].0;
                            winding += xings[i].1;
                            parity ^= 1;
                            let inside_after = match rule {
                                FillRule::NonZero => winding != 0,
                                FillRule::EvenOdd => (parity & 1) != 0,
                            };
                            if inside_after && i + 1 < xings.len() {
                                let x_end = xings[i + 1].0;
                                if x_end > x_start && x_end > ax0_f && x_start < ax1_f {
                                    let s = x_start.max(ax0_f);
                                    let e = x_end.min(ax1_f);
                                    if e > s {
                                        spans.push((s, e));
                                    }
                                }
                            }
                        }
                    }

                    if spans.is_empty() {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, ax0..ax1, pending);
                        if use_rows {
                            strip_row_x0[ly] = w16;
                            strip_row_x1[ly] = 0;
                        }
                        continue;
                    }

                    events.clear();
                    for &(s, e) in &spans {
                        events.push((s, 1));
                        events.push((e, -1));
                    }
                    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

                    let mut prev_x = ax0_f;
                    let mut active_sub = 0i32;
                    let mut cur_px = ax0;
                    let mut ei = 0usize;
                    while ei < events.len() {
                        let x = events[ei].0;
                        if x > prev_x {
                            if active_sub == 0 {
                                let z_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
                                let z_end = (x.floor() as usize).min(ax1);
                                if z_start < z_end {
                                    if cur_px < z_start {
                                        apply_strip_border(
                                            strip_alpha,
                                            strip_pix,
                                            ly,
                                            w,
                                            cur_px..z_start,
                                            &spans,
                                            pending,
                                            partials_built,
                                            &mut strip_partials,
                                        );
                                    }
                                    zero_strip_span(
                                        strip_alpha,
                                        strip_pix,
                                        ly,
                                        w,
                                        z_start..z_end,
                                        pending,
                                    );
                                    cur_px = z_end;
                                }
                            } else if active_sub >= 4 {
                                let full_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
                                let full_end = (x.floor() as usize).min(ax1);
                                if full_start < full_end {
                                    if cur_px < full_start {
                                        apply_strip_border(
                                            strip_alpha,
                                            strip_pix,
                                            ly,
                                            w,
                                            cur_px..full_start,
                                            &spans,
                                            pending,
                                            partials_built,
                                            &mut strip_partials,
                                        );
                                    }
                                    cur_px = full_end;
                                }
                            }
                        }
                        while ei < events.len() && events[ei].0 == x {
                            active_sub += events[ei].1 as i32;
                            ei += 1;
                        }
                        prev_x = x;
                    }
                    let z_start = cur_px.max(prev_x.ceil() as usize).min(ax1);
                    if cur_px < z_start {
                        apply_strip_border(
                            strip_alpha,
                            strip_pix,
                            ly,
                            w,
                            cur_px..z_start,
                            &spans,
                            pending,
                            partials_built,
                            &mut strip_partials,
                        );
                    }
                    if z_start < ax1 {
                        zero_strip_span(strip_alpha, strip_pix, ly, w, z_start..ax1, pending);
                    }

                    let mut nl = (events[0].0.floor() as usize).clamp(ax0, ax1);
                    let mut nr = (events[events.len() - 1].0.ceil() as usize).clamp(nl, ax1);
                    let row_off = ly * w;
                    while nl < nr && strip_alpha[row_off + nl] == 0 {
                        nl += 1;
                    }
                    while nr > nl && strip_alpha[row_off + nr - 1] == 0 {
                        nr -= 1;
                    }
                    if nl < nr {
                        if use_rows {
                            strip_row_x0[ly] = nl.min(u16::MAX as usize) as u16;
                            strip_row_x1[ly] = nr.min(u16::MAX as usize) as u16;
                        }
                        new_bx0 = new_bx0.min(nl);
                        new_bx1 = new_bx1.max(nr);
                        new_by0 = new_by0.min(y);
                        new_by1 = new_by1.max(y + 1);
                    } else if use_rows {
                        strip_row_x0[ly] = w16;
                        strip_row_x1[ly] = 0;
                    }
                }

                sbx0 = new_bx0;
                sbx1 = new_bx1;
                sby0 = new_by0;
                sby1 = new_by1;
            }
        }
    }

    if flush_final_fill {
        if let Some(rgba) = pending {
            if sbx0 < sbx1 && sby0 < sby1 {
                for y in sby0..sby1 {
                    let ly = y - sy0;
                    let (rx0, rx1) = if use_rows {
                        (strip_row_x0[ly] as usize, strip_row_x1[ly] as usize)
                    } else {
                        (sbx0, sbx1)
                    };
                    if rx0 < rx1 {
                        let row_off = ly * w;
                        let arow = &strip_alpha[row_off..row_off + w];
                        let drow = &mut strip_pix[row_off * 4..(row_off + w) * 4];
                        for x in rx0..rx1 {
                            if arow[x] == 255 {
                                let off = x * 4;
                                drow[off..off + 4].copy_from_slice(&rgba);
                            }
                        }
                    }
                }
            }
        }
    }

    (sbx0, sby0, sbx1, sby1)
}

#[inline]
fn zero_clip_span(
    alpha: &mut [u8],
    y: usize,
    w: usize,
    range: std::ops::Range<usize>,
    pending: &mut Option<(&mut Pixmap, [u8; 4])>,
) {
    let row_off = y * w;
    if let Some((ref mut pix, ref rgba)) = pending {
        let drow = &mut pix.data[row_off * 4..(row_off + w) * 4];
        for x in range.clone() {
            if alpha[row_off + x] == 255 {
                let off = x * 4;
                drow[off..off + 4].copy_from_slice(rgba);
            }
        }
    }
    alpha[row_off + range.start..row_off + range.end].fill(0);
}

#[inline]
fn apply_clip_border(
    alpha: &mut [u8],
    y: usize,
    w: usize,
    range: std::ops::Range<usize>,
    spans: &[(f64, f64)],
    pending: &mut Option<(&mut Pixmap, [u8; 4])>,
    partial_pixels: &mut Vec<u32>,
) {
    let row_off = y * w;
    for x in range {
        let prev = alpha[row_off + x];
        if prev == 0 {
            continue;
        }
        let px0 = x as f64;
        let px1 = (x + 1) as f64;
        let mut cov = 0.0f64;
        for &(s, e) in spans {
            let ol = e.min(px1) - s.max(px0);
            if ol > 0.0 {
                cov += ol * 0.25;
            }
        }
        if cov >= 1.0 - 1e-6 {
            continue;
        }
        let cov_u8 = (cov.clamp(0.0, 1.0) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let new_a = prev.min(cov_u8);
        if new_a == prev {
            continue;
        }
        if prev == 255 {
            if let Some((ref mut pix, ref rgba)) = pending {
                let off = (row_off + x) * 4;
                pix.data[off..off + 4].copy_from_slice(rgba);
            }
            if new_a > 0 && new_a < 255 {
                partial_pixels.push((row_off + x) as u32);
            }
        }
        alpha[row_off + x] = new_a;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn composite_row_cov(
    y: usize,
    w: usize,
    x_min: usize,
    cov: &[f32],
    row_data: &mut [u8],
    clip_slice: ClipRef<'_>,
    color_rgb: [f32; 3],
    alpha: f32,
    blend_mode: BlendMode,
    knockout: bool,
    backdrop: Option<&Pixmap>,
    mut group_alpha_row: Option<&mut [u8]>,
    mut group_shape_row: Option<&mut [u8]>,
) {
    let row_off = y * w;
    let src_a = alpha.clamp(0.0, 1.0);
    // Fast integer fixed-point Porter-Duff Normal blend (eliminates 12 f32 conversions/pixel),
    // including non-isolated transparency group alpha tracking (`group_alpha_row`).
    if !knockout && blend_mode == BlendMode::Normal && group_shape_row.is_none() {
        let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let sr_u8 = sr as u8;
        let sg_u8 = sg as u8;
        let sb_u8 = sb as u8;
        let src_a_255 = src_a * 255.0;
        for (dx, &c) in cov.iter().enumerate() {
            if c <= 0.0 {
                continue;
            }
            let x = x_min + dx;
            let a_u32 = if clip_slice.is_none() {
                ((c * src_a_255) + 0.5) as u32
            } else {
                let ca = clip_slice.at(row_off, x, y);
                if ca == 0 {
                    continue;
                }
                ((c * src_a_255 * (ca as f32 * (1.0 / 255.0))) + 0.5) as u32
            };
            if a_u32 == 0 {
                continue;
            }
            if let Some(ref mut ga_row) = group_alpha_row {
                if let Some(slot) = ga_row.get_mut(x) {
                    let old_a = *slot as u32;
                    *slot = (a_u32 + (old_a * (255 - a_u32) + 127) / 255).min(255) as u8;
                }
            }
            let off = x * 4;
            if a_u32 >= 255 {
                row_data[off] = sr_u8;
                row_data[off + 1] = sg_u8;
                row_data[off + 2] = sb_u8;
                row_data[off + 3] = 255;
            } else {
                let da = row_data[off + 3] as u32;
                if da == 255 {
                    let inv = 255 - a_u32;
                    row_data[off] = ((sr * a_u32 + row_data[off] as u32 * inv + 127) / 255) as u8;
                    row_data[off + 1] =
                        ((sg * a_u32 + row_data[off + 1] as u32 * inv + 127) / 255) as u8;
                    row_data[off + 2] =
                        ((sb * a_u32 + row_data[off + 2] as u32 * inv + 127) / 255) as u8;
                } else if da == 0 {
                    row_data[off] = sr_u8;
                    row_data[off + 1] = sg_u8;
                    row_data[off + 2] = sb_u8;
                    row_data[off + 3] = a_u32 as u8;
                } else {
                    let dw = (da * (255 - a_u32) + 127) / 255;
                    let out_a = (a_u32 + dw).max(1);
                    let half = out_a >> 1;
                    row_data[off] =
                        ((sr * a_u32 + row_data[off] as u32 * dw + half) / out_a).min(255) as u8;
                    row_data[off + 1] = ((sg * a_u32 + row_data[off + 1] as u32 * dw + half)
                        / out_a)
                        .min(255) as u8;
                    row_data[off + 2] = ((sb * a_u32 + row_data[off + 2] as u32 * dw + half)
                        / out_a)
                        .min(255) as u8;
                    row_data[off + 3] = out_a.min(255) as u8;
                }
            }
        }
        return;
    }
    for (dx, &c) in cov.iter().enumerate() {
        if c <= 0.0 {
            continue;
        }
        let x = x_min + dx;
        let clip_a = if clip_slice.is_none() {
            1.0
        } else {
            clip_slice.at(row_off, x, y) as f32 / 255.0
        };
        let m = (c * clip_a).clamp(0.0, 1.0);
        if m <= 0.0005 {
            continue;
        }
        if let Some(ref mut gs) = group_shape_row {
            let old_f = gs[x] as f32 / 255.0;
            let new_f = old_f + m - old_f * m;
            gs[x] = (new_f * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        let eff_a = m * src_a;
        if eff_a > 0.0005 {
            if let Some(ref mut ga) = group_alpha_row {
                let old_a = ga[x] as f32 / 255.0;
                let new_a = old_a + eff_a - old_a * eff_a;
                ga[x] = (new_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
        let off = x * 4;
        if knockout {
            let c_eff = if blend_mode != BlendMode::Normal {
                if let Some(bd) = backdrop {
                    let boff = (row_off + x) * 4;
                    if boff + 3 < bd.data.len() {
                        let ba = bd.data[boff + 3] as f32 / 255.0;
                        if ba > 0.0005 {
                            let brgb = [
                                bd.data[boff] as f32 / 255.0,
                                bd.data[boff + 1] as f32 / 255.0,
                                bd.data[boff + 2] as f32 / 255.0,
                            ];
                            let bl = blend_mode.apply_rgb(brgb, color_rgb);
                            let inv_ba = 1.0 - ba;
                            [
                                inv_ba * color_rgb[0] + ba * bl[0],
                                inv_ba * color_rgb[1] + ba * bl[1],
                                inv_ba * color_rgb[2] + ba * bl[2],
                            ]
                        } else {
                            color_rgb
                        }
                    } else {
                        color_rgb
                    }
                } else {
                    color_rgb
                }
            } else {
                color_rgb
            };
            let dst_a = row_data[off + 3] as f32 / 255.0;
            let inv = 1.0 - m;
            let out_a = inv * dst_a + eff_a;
            if out_a <= 1e-6 {
                row_data[off] = 0;
                row_data[off + 1] = 0;
                row_data[off + 2] = 0;
                row_data[off + 3] = 0;
            } else {
                let w_src = eff_a / out_a;
                let w_dst = (inv * dst_a) / out_a;
                row_data[off] = ((c_eff[0] * w_src + (row_data[off] as f32 / 255.0) * w_dst)
                    * 255.0
                    + 0.5)
                    .clamp(0.0, 255.0) as u8;
                row_data[off + 1] = ((c_eff[1] * w_src
                    + (row_data[off + 1] as f32 / 255.0) * w_dst)
                    * 255.0
                    + 0.5)
                    .clamp(0.0, 255.0) as u8;
                row_data[off + 2] = ((c_eff[2] * w_src
                    + (row_data[off + 2] as f32 / 255.0) * w_dst)
                    * 255.0
                    + 0.5)
                    .clamp(0.0, 255.0) as u8;
                row_data[off + 3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        } else {
            if eff_a <= 0.0005 {
                continue;
            }
            let bd = [
                row_data[off] as f32 / 255.0,
                row_data[off + 1] as f32 / 255.0,
                row_data[off + 2] as f32 / 255.0,
                row_data[off + 3] as f32 / 255.0,
            ];
            let out = blend_pixel(bd, color_rgb, eff_a, blend_mode);
            row_data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row_data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row_data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row_data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Edge {
    x0: f64,
    y0: f64,
    y1: f64,
    dir: i32, // +1 downward, -1 upward
    inv_slope: f64,
}

pub(crate) fn path_covers_rect_transformed(
    path: &Path,
    ctm: [f64; 6],
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
) -> bool {
    if path.subpath_count() != 1 {
        return false;
    }
    let pts = path.subpath_points(0);
    let n = pts.len();
    let m = if n == 5 && (pts[0].0 - pts[4].0).abs() < 1e-6 && (pts[0].1 - pts[4].1).abs() < 1e-6 {
        4
    } else if n == 4 {
        4
    } else {
        return false;
    };
    let mut tp = [(0.0f64, 0.0f64); 4];
    let mut rx0 = f64::INFINITY;
    let mut ry0 = f64::INFINITY;
    let mut rx1 = f64::NEG_INFINITY;
    let mut ry1 = f64::NEG_INFINITY;
    for i in 0..m {
        let p = mat_transform_point(ctm, pts[i].0, pts[i].1);
        tp[i] = p;
        rx0 = rx0.min(p.0);
        ry0 = ry0.min(p.1);
        rx1 = rx1.max(p.0);
        ry1 = ry1.max(p.1);
    }
    let mut area2 = 0.0f64;
    for i in 0..m {
        let (ax, ay) = tp[i];
        let (bx, by) = tp[(i + 1) & 3];
        if (ax - bx).abs() > 1e-6 && (ay - by).abs() > 1e-6 {
            return false;
        }
        area2 += ax * by - bx * ay;
    }
    let rw = rx1 - rx0;
    let rh = ry1 - ry0;
    rw > 1e-6
        && rh > 1e-6
        && area2.abs() >= rw * rh * 1.99
        && rx0 <= x0 + 1e-6
        && ry0 <= y0 + 1e-6
        && rx1 >= x1 - 1e-6
        && ry1 >= y1 - 1e-6
}

pub(crate) fn path_covers_rect(path: &Path, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
    if path.subpath_count() != 1 {
        return false;
    }
    let pts = path.subpath_points(0);
    let n = pts.len();
    // Accept 4-point (or 5-point closed) axis-aligned non-degenerate rectangle.
    let m = if n == 5 && (pts[0].0 - pts[4].0).abs() < 1e-6 && (pts[0].1 - pts[4].1).abs() < 1e-6 {
        4
    } else if n == 4 {
        4
    } else {
        return false;
    };
    let mut rx0 = f64::INFINITY;
    let mut ry0 = f64::INFINITY;
    let mut rx1 = f64::NEG_INFINITY;
    let mut ry1 = f64::NEG_INFINITY;
    let mut area2 = 0.0f64;
    for i in 0..m {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % m];
        if (ax - bx).abs() > 1e-6 && (ay - by).abs() > 1e-6 {
            return false;
        }
        rx0 = rx0.min(ax);
        ry0 = ry0.min(ay);
        rx1 = rx1.max(ax);
        ry1 = ry1.max(ay);
        area2 += ax * by - bx * ay;
    }
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;
        rw > 1e-6
            && rh > 1e-6
            && area2.abs() >= rw * rh * 1.99
            && rx0 <= x0 + 1e-6
            && ry0 <= y0 + 1e-6
            && rx1 >= x1 - 1e-6
            && ry1 >= y1 - 1e-6
    }

/// Exact analytical box-area coverage fill for a single axis-aligned device-space rectangle.
/// Prevents subpixel-height/width rules (< 0.25 px) from falling between 4×4 scanlines.
impl Pixmap {
    fn fill_axis_rect_analytic(
        &mut self,
        rx0: f64,
        ry0: f64,
        rx1: f64,
        ry1: f64,
        color_rgb: [f32; 3],
        alpha: f32,
        clip: Option<&ClipMask>,
    ) {
        if rx1 <= rx0 || ry1 <= ry0 || alpha <= 0.0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let mut x_min = (rx0.floor() as isize).clamp(0, w as isize) as usize;
        let mut x_max = (rx1.ceil() as isize).clamp(0, w as isize) as usize;
        let mut y_min = (ry0.floor() as isize).clamp(0, h as isize) as usize;
        let mut y_max = (ry1.ceil() as isize).clamp(0, h as isize) as usize;
        if let Some(c) = clip {
            x_min = x_min.max(c.bx0);
            x_max = x_max.min(c.bx1);
            y_min = y_min.max(c.by0);
            y_max = y_max.min(c.by1);
        }
        if x_min >= x_max || y_min >= y_max {
            return;
        }
        let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        let px_rgba = [sr, sg, sb, 255u8];
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref(x_min, y_min, x_max, y_max));
        let clip_is_none = clip_ref.is_none();

        let paint_row = |y: usize, row_data: &mut [u8]| {
            let cov_y = (ry1.min((y + 1) as f64) - ry0.max(y as f64)).clamp(0.0, 1.0) as f32;
            if cov_y <= 0.0 {
                return;
            }
            let row_off = y * w;
            let row_a = alpha * cov_y;
            let row_full = row_a >= 0.999 && clip_is_none;
            let full_x0 = (rx0.ceil() as isize).clamp(x_min as isize, x_max as isize) as usize;
            let full_x1 = (rx1.floor() as isize).clamp(full_x0 as isize, x_max as isize) as usize;

            let blend_one = |data: &mut [u8], x: usize, cov_x: f32| {
                let mut a_f = row_a * cov_x;
                if !clip_is_none {
                    let ca = clip_ref.at(row_off, x, y);
                    if ca == 0 {
                        return;
                    }
                    a_f *= ca as f32 / 255.0;
                }
                let a = (a_f * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
                if a == 0 {
                    return;
                }
                let off = x * 4;
                if a >= 255 {
                    data[off..off + 4].copy_from_slice(&px_rgba);
                } else {
                    let da = data[off + 3] as u32;
                    if da == 255 {
                        let inv = 255 - a;
                        data[off] = ((sr as u32 * a + data[off] as u32 * inv + 127) / 255) as u8;
                        data[off + 1] =
                            ((sg as u32 * a + data[off + 1] as u32 * inv + 127) / 255) as u8;
                        data[off + 2] =
                            ((sb as u32 * a + data[off + 2] as u32 * inv + 127) / 255) as u8;
                        data[off + 3] = 255;
                    } else if da == 0 {
                        data[off] = sr;
                        data[off + 1] = sg;
                        data[off + 2] = sb;
                        data[off + 3] = a as u8;
                    } else {
                        let dw = (da * (255 - a) + 127) / 255;
                        let out_a = (a + dw).max(1);
                        let half = out_a / 2;
                        data[off] =
                            ((sr as u32 * a + data[off] as u32 * dw + half) / out_a).min(255) as u8;
                        data[off + 1] = ((sg as u32 * a + data[off + 1] as u32 * dw + half)
                            / out_a)
                            .min(255) as u8;
                        data[off + 2] = ((sb as u32 * a + data[off + 2] as u32 * dw + half)
                            / out_a)
                            .min(255) as u8;
                        data[off + 3] = out_a.min(255) as u8;
                    }
                }
            };

            for x in x_min..full_x0 {
                let cov_x = (rx1.min((x + 1) as f64) - rx0.max(x as f64)).clamp(0.0, 1.0) as f32;
                if cov_x > 0.0 {
                    blend_one(row_data, x, cov_x);
                }
            }
            if row_full {
                for chunk in row_data[full_x0 * 4..full_x1 * 4]
                    .chunks_exact_mut(4)
                {
                    chunk.copy_from_slice(&px_rgba);
                }
            } else {
                let (o0, o1) = if row_a >= 0.999 { clip_ref.rect_opaque_span(y) } else { (0, 0) };
                let o0 = o0.clamp(full_x0, full_x1);
                let o1 = o1.clamp(o0, full_x1);
                for x in full_x0..o0 {
                    blend_one(row_data, x, 1.0);
                }
                for chunk in row_data[o0 * 4..o1 * 4].chunks_exact_mut(4) {
                    chunk.copy_from_slice(&px_rgba);
                }
                for x in o1..full_x1 {
                    blend_one(row_data, x, 1.0);
                }
            }
            for x in full_x1..x_max {
                let cov_x = (rx1.min((x + 1) as f64) - rx0.max(x as f64)).clamp(0.0, 1.0) as f32;
                if cov_x > 0.0 {
                    blend_one(row_data, x, cov_x);
                }
            }
        };
        let rows = &mut self.data[y_min * w * 4..y_max * w * 4];
        if y_max - y_min >= 32 && (x_max - x_min) * (y_max - y_min) >= 65_536 {
            rows.par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row_data)| paint_row(y_min + dy, row_data));
        } else {
            for (dy, row_data) in rows.chunks_mut(w * 4).enumerate() {
                paint_row(y_min + dy, row_data);
            }
        }
    }
}

fn path_as_axis_rect_mat(path: &Path, ctm: [f64; 6]) -> Option<[f64; 4]> {
    if path.subpath_count() != 1 {
        return None;
    }
    let pts = path.subpath_points(0);
    let n = pts.len();
    if n < 4 || n > 5 {
        return None;
    }
    let mut dp = [(0.0f64, 0.0f64); 5];
    for (i, &(x, y)) in pts.iter().enumerate() {
        dp[i] = mat_transform_point(ctm, x, y);
    }
    if n == 5 && ((dp[4].0 - dp[0].0).abs() > 1e-4 || (dp[4].1 - dp[0].1).abs() > 1e-4) {
        return None;
    }
    let mut rx0 = f64::INFINITY;
    let mut ry0 = f64::INFINITY;
    let mut rx1 = f64::NEG_INFINITY;
    let mut ry1 = f64::NEG_INFINITY;
    let mut area2 = 0.0f64;
    for i in 0..4 {
        let (ax, ay) = dp[i];
        let (bx, by) = dp[(i + 1) % 4];
        if (ax - bx).abs() > 1e-5 && (ay - by).abs() > 1e-5 {
            return None;
        }
        rx0 = rx0.min(ax);
        ry0 = ry0.min(ay);
        rx1 = rx1.max(ax);
        ry1 = ry1.max(ay);
        area2 += ax * by - bx * ay;
    }
    if !(rx0.is_finite() && ry0.is_finite() && rx1.is_finite() && ry1.is_finite()) {
        return None;
    }
    let rw = rx1 - rx0;
    let rh = ry1 - ry0;
    if rw > 1e-9 && rh > 1e-9 && area2.abs() >= rw * rh * 1.99 {
        Some([rx0, ry0, rx1, ry1])
    } else {
        None
    }
}

/// Coverage of each pixel of rows `y_min..y_max`, columns `x_min..x_max` (row-major) by the
/// winding of `edges` at `sub_y` sample rows × 256 sample columns per pixel, and the variance of
/// the per-sample-row coverages (how unsure the estimate is: slivers nearly parallel to the
/// sample rows are seen by few of them).
fn fine_coverage(
    edges: &[Edge],
    x_min: usize,
    x_max: usize,
    y_min: usize,
    y_max: usize,
    rule: FillRule,
    sub_y: usize,
) -> (Vec<f32>, Vec<f32>) {
    const STRIP_H: usize = 8;
    const SUB_X: usize = 256;
    let sw = x_max - x_min;
    let rows = y_max - y_min;
    let mut cov_all = vec![0.0f32; sw * rows];
    let mut var_all = vec![0.0f32; sw * rows];
    if sw == 0 || rows == 0 {
        return (cov_all, var_all);
    }
    let n_strips = rows.div_ceil(STRIP_H);
    let mut strip_edges: Vec<Vec<u32>> = vec![Vec::new(); n_strips];
    for (ei, e) in edges.iter().enumerate() {
        let s0 = ((e.y0.floor() as isize - y_min as isize).max(0) as usize) / STRIP_H;
        let s1 = (((e.y1.ceil() as isize - 1 - y_min as isize).max(0) as usize) / STRIP_H).min(n_strips - 1);
        for slot in &mut strip_edges[s0.min(n_strips - 1)..=s1] {
            slot.push(ei as u32);
        }
    }
    let x_min_f = x_min as f64;
    let sx_f = SUB_X as f64;
    let max_rel = (sw * SUB_X) as f64;
    let even_odd = rule == FillRule::EvenOdd;
    let inv_sx = 1.0 / SUB_X as f32;
    let inv_sy = 1.0 / sub_y as f32;
    cov_all
        .par_chunks_mut(sw * STRIP_H)
        .zip(var_all.par_chunks_mut(sw * STRIP_H))
        .enumerate()
        .for_each(|(si, (cov_strip, var_strip))| {
            let idxs = &strip_edges[si];
            if idxs.is_empty() {
                return;
            }
            let sy0 = y_min + si * STRIP_H;
            let sh = cov_strip.len() / sw;
            let words = SUB_X.div_ceil(64);
            let mut deltas = vec![0i32; sw * SUB_X];
            let mut mask = vec![0u64; sw * words];
            let mut touched = vec![false; sw];
            let on = |acc: i32| if even_odd { acc & 1 != 0 } else { acc != 0 };
            for dy in 0..sh {
                let cov = &mut cov_strip[dy * sw..(dy + 1) * sw];
                let sq = &mut var_strip[dy * sw..(dy + 1) * sw];
                for k in 0..sub_y {
                    let y = (sy0 + dy) as f64 + (k as f64 + 0.5) / sub_y as f64;
                    for &ei in idxs {
                        let e = &edges[ei as usize];
                        if y < e.y0 || y >= e.y1 {
                            continue;
                        }
                        let rel = (e.x0 + (y - e.y0) * e.inv_slope - x_min_f) * sx_f + 0.5;
                        if rel < max_rel {
                            let slot = if rel <= 0.0 { 0 } else { rel as usize };
                            deltas[slot] += if even_odd { 1 } else { e.dir };
                            let px = slot / SUB_X;
                            let local = slot - px * SUB_X;
                            mask[px * words + local / 64] |= 1u64 << (local % 64);
                            touched[px] = true;
                        }
                    }
                    let mut acc = 0i32;
                    for px in 0..sw {
                        if !touched[px] {
                            if on(acc) {
                                cov[px] += 1.0;
                                sq[px] += 1.0;
                            }
                            continue;
                        }
                        touched[px] = false;
                        let base = px * SUB_X;
                        let mut pos = 0usize;
                        let mut hits = 0usize;
                        for wi in 0..words {
                            let mut bits = std::mem::take(&mut mask[px * words + wi]);
                            while bits != 0 {
                                let local = wi * 64 + bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                if on(acc) {
                                    hits += local - pos;
                                }
                                acc += std::mem::take(&mut deltas[base + local]);
                                pos = local;
                            }
                        }
                        if on(acc) {
                            hits += SUB_X - pos;
                        }
                        let c = hits as f32 * inv_sx;
                        cov[px] += c;
                        sq[px] += c * c;
                    }
                }
                for (c, v) in cov.iter_mut().zip(sq.iter_mut()) {
                    *c *= inv_sy;
                    *v = (*v * inv_sy - *c * *c).max(0.0);
                }
            }
        });
    (cov_all, var_all)
}

/// Mean of `m` (`w` × `h`, row-major) over the 9×9 pixels around each pixel (edges repeated).
fn box_mean_9(m: &[f32], w: usize, h: usize) -> Vec<f32> {
    let pad = |i: isize, n: usize| i.clamp(0, n as isize - 1) as usize;
    let mut tmp = vec![0.0f32; w * h];
    tmp.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let src = &m[y * w..(y + 1) * w];
        let mut acc: f64 = (-4..=4).map(|d| src[pad(d, w)] as f64).sum();
        for x in 0..w {
            row[x] = acc as f32;
            acc += src[pad(x as isize + 5, w)] as f64 - src[pad(x as isize - 4, w)] as f64;
        }
    });
    let mut out = vec![0.0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (dy, t) in (-4..=4).map(|d| &tmp[pad(y as isize + d, h) * w..][..w]).enumerate() {
            let _ = dy;
            for x in 0..w {
                row[x] += t[x];
            }
        }
        for v in row.iter_mut() {
            *v *= 1.0 / 81.0;
        }
    });
    out
}

fn build_edges_clipped(path: &Path, clip_y0: f64, clip_y1: f64) -> Vec<Edge> {
    let mut edges = Vec::with_capacity(path.total_points());
    for (sp_pts, _) in path.iter_subpaths() {
        let n = sp_pts.len();
        if n < 2 {
            continue;
        }
        // PDF implicitly closes open subpaths when filling.
        for i in 0..n {
            let (mut x0, mut y0) = sp_pts[i];
            let (mut x1, mut y1) = sp_pts[(i + 1) % n];
            if (y1 - y0).abs() < 1e-12 {
                continue;
            }
            let dir = if y1 > y0 {
                1
            } else {
                std::mem::swap(&mut x0, &mut x1);
                std::mem::swap(&mut y0, &mut y1);
                -1
            };
            if y1 <= clip_y0 || y0 >= clip_y1 {
                continue;
            }
            edges.push(Edge {
                x0,
                y0,
                y1,
                dir,
                inv_slope: (x1 - x0) / (y1 - y0),
            });
        }
    }
    edges
}

/// 4× vertical supersampled analytic scanline rasterizer (reusing caller buffers).
/// Scanline active-edge list: the edges that can cross row `y` (`y0 < y + 1` and `y1 > y`), so
/// each row only tests nearby edges instead of the whole path.
struct ActiveEdges<'a> {
    edges: &'a [Edge],
    order: &'a [usize],
    next: usize,
    active: Vec<usize>,
}

impl<'a> ActiveEdges<'a> {
    /// Indices of the edges sorted by top `y0`; edges with a NaN bound can never be hit and are dropped.
    fn sorted_order(edges: &[Edge]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..edges.len()).filter(|&i| !edges[i].y0.is_nan() && !edges[i].y1.is_nan()).collect();
        order.sort_by(|&a, &b| edges[a].y0.total_cmp(&edges[b].y0));
        order
    }

    fn new(edges: &'a [Edge], order: &'a [usize], y_start: usize) -> Self {
        let next = order.partition_point(|&i| edges[i].y0 < y_start as f64);
        let active = order[..next].iter().copied().filter(|&i| edges[i].y1 > y_start as f64).collect();
        Self { edges, order, next, active }
    }

    /// Edges overlapping row `y`; rows must be visited in increasing order.
    fn advance(&mut self, y: usize) -> &[usize] {
        let (top, bottom) = ((y + 1) as f64, y as f64);
        while let Some(&i) = self.order.get(self.next) {
            if self.edges[i].y0 >= top {
                break;
            }
            self.active.push(i);
            self.next += 1;
        }
        let edges = self.edges;
        self.active.retain(|&i| edges[i].y1 > bottom);
        &self.active
    }
}

/// Pixel columns `[lo, hi)` of row `y` that the edges `idxs` can reach: no coverage lies outside.
fn row_edge_span(edges: &[Edge], idxs: &[usize], y: usize, x_min: usize, x_max: usize) -> (usize, usize) {
    let (fy0, fy1) = (y as f64, y as f64 + 1.0);
    let mut xa = f64::INFINITY;
    let mut xb = f64::NEG_INFINITY;
    for &i in idxs {
        let e = &edges[i];
        let (ya, yb) = (e.y0.max(fy0), e.y1.min(fy1));
        if ya > yb {
            continue;
        }
        let (p, q) = (e.x0 + (ya - e.y0) * e.inv_slope, e.x0 + (yb - e.y0) * e.inv_slope);
        xa = xa.min(p.min(q));
        xb = xb.max(p.max(q));
    }
    if !(xa <= xb) {
        return (x_min, x_min);
    }
    let lo = (xa.floor().max(x_min as f64) as usize).min(x_max);
    let hi = ((xb.floor() + 1.0).max(0.0) as usize).clamp(lo, x_max);
    (lo, hi)
}

/// Rough raster work of a fill: the enclosed area plus the pixels its edges pass through.
fn edges_work_estimate(edges: &[Edge]) -> f64 {
    let mut area = 0.0;
    let mut extent = 0.0;
    for e in edges {
        let dy = e.y1 - e.y0;
        area += e.dir as f64 * dy * (e.x0 + 0.5 * dy * e.inv_slope);
        extent += dy * (1.0 + e.inv_slope.abs());
    }
    area.abs() + extent
}

#[allow(clippy::too_many_arguments)]
fn rasterize_row_coverage_indexed(
    edges: &[Edge],
    idxs: &[usize],
    y: usize,
    x_min: usize,
    x_max: usize,
    rule: FillRule,
    out_cov: &mut [f32],
    xings: &mut Vec<(f64, i32)>,
) {
    const SAMPLES_Y: usize = 4;
    const MAX_CUTS: usize = 12;
    // Each sample row stands for a band of the pixel row. Vertices inside the row split those bands
    // at their exact heights, so horizontal edges at fractional y get exact coverage instead of
    // being rounded to a quarter pixel.
    let yf = y as f64;
    let mut cuts = [0.0f64; MAX_CUTS + SAMPLES_Y + 1];
    let mut n = 0;
    for k in 0..=SAMPLES_Y {
        cuts[n] = yf + k as f64 / SAMPLES_Y as f64;
        n += 1;
    }
    'scan: for &ei in idxs {
        let e = &edges[ei];
        for v in [e.y0, e.y1] {
            if v > yf && v < yf + 1.0 {
                if n == cuts.len() {
                    n = SAMPLES_Y + 1;
                    break 'scan;
                }
                cuts[n] = v;
                n += 1;
            }
        }
    }
    let cuts = &mut cuts[..n];
    if n > SAMPLES_Y + 1 {
        cuts.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    }
    for i in 0..n - 1 {
        let (a, b) = (cuts[i], cuts[i + 1]);
        if b - a <= 1e-9 {
            continue;
        }
        let fy = 0.5 * (a + b);
        xings.clear();
        for &ei in idxs {
            let e = &edges[ei];
            if fy >= e.y0 && fy < e.y1 {
                let x = e.x0 + (fy - e.y0) * e.inv_slope;
                xings.push((x, e.dir));
            }
        }
        accumulate_xings(xings, x_min, x_max, rule, out_cov, (b - a) as f32);
    }
    for c in out_cov.iter_mut() {
        if *c > 1.0 {
            *c = 1.0;
        }
    }
}

#[inline]
fn accumulate_xings(
    xings: &mut [(f64, i32)],
    x_min: usize,
    x_max: usize,
    rule: FillRule,
    out_cov: &mut [f32],
    inv_sy: f32,
) {
    if xings.is_empty() {
        return;
    }
    xings.sort_unstable_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut winding = 0i32;
    let mut parity = 0i32;
    let mut i = 0;
    let x_min_f = x_min as f64;
    let x_max_f = x_max as f64;

    while i < xings.len() {
        let x_start = xings[i].0;
        winding += xings[i].1;
        parity ^= 1;
        let inside_after = match rule {
            FillRule::NonZero => winding != 0,
            FillRule::EvenOdd => (parity & 1) != 0,
        };
        if inside_after && i + 1 < xings.len() {
            let x_end = xings[i + 1].0;
            if x_end > x_start && x_end > x_min_f && x_start < x_max_f {
                let s = x_start.max(x_min_f);
                let e = x_end.min(x_max_f);
                let px_start = (s.floor() as usize).clamp(x_min, x_max - 1);
                let px_end = ((e.ceil() as usize).saturating_sub(1)).clamp(px_start, x_max - 1);
                if px_start == px_end {
                    out_cov[px_start - x_min] += (e - s) as f32 * inv_sy;
                } else {
                    out_cov[px_start - x_min] += ((px_start + 1) as f64 - s) as f32 * inv_sy;
                    for px in (px_start + 1)..px_end {
                        out_cov[px - x_min] += inv_sy;
                    }
                    out_cov[px_end - x_min] += (e - px_end as f64) as f32 * inv_sy;
                }
            }
        }
        i += 1;
    }
}

/// Sample-exact union of many tiny opaque marks of one colour (sub-pixel dots and squares, e.g.
/// CAD hatch point clouds). Painting each mark with its own anti-aliased coverage compounds
/// the coverage of overlapping marks (conflation), hardening the edges of the area they fill;
/// here every mark sets bits of an 8×8 sample mask per pixel and the union is composited once.
pub struct DotLayer {
    w: usize,
    h: usize,
    mask: Vec<u64>,
    /// Touched x-range of each row.
    spans: Vec<(u32, u32)>,
    y_lo: usize,
    y_hi: usize,
    rgb: [f32; 3],
    clip: Option<Arc<ClipMask>>,
}

impl DotLayer {
    pub const MAX_PIXELS: usize = 1 << 22;
    const SS: f64 = 8.0;

    pub fn new(width: u32, height: u32) -> Option<Self> {
        let (w, h) = (width as usize, height as usize);
        let n = w.checked_mul(h)?;
        if n == 0 || n > Self::MAX_PIXELS {
            return None;
        }
        Some(Self {
            w,
            h,
            mask: vec![0; n],
            spans: vec![(u32::MAX, 0); h],
            y_lo: h,
            y_hi: 0,
            rgb: [0.0; 3],
            clip: None,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.y_lo >= self.y_hi
    }

    pub fn fits(&self, width: u32, height: u32) -> bool {
        self.w == width as usize && self.h == height as usize
    }

    /// Whether marks painted with `rgb` under `clip` can join what the layer holds.
    pub fn accepts(&self, rgb: [f32; 3], clip: Option<&Arc<ClipMask>>) -> bool {
        self.is_empty()
            || (self.rgb == rgb
                && match (&self.clip, clip) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                })
    }

    /// Call after `accepts` (flushing first when it fails).
    pub fn set_paint(&mut self, rgb: [f32; 3], clip: Option<&Arc<ClipMask>>) {
        if self.is_empty() {
            self.rgb = rgb;
            self.clip = clip.cloned();
        }
    }

    #[inline]
    fn set_row_bits(&mut self, j: i64, i0: i64, i1: i64) {
        // Samples (i, j) for i in i0..=i1 of sample row j, clamped to the page.
        let ss = Self::SS as i64;
        let max_i = (self.w as i64) * ss - 1;
        let (i0, i1) = (i0.max(0), i1.min(max_i));
        if i0 > i1 || j < 0 || j >= (self.h as i64) * ss {
            return;
        }
        let y = (j / ss) as usize;
        let shift = ((j % ss) * 8) as u32;
        let row = y * self.w;
        let (px0, px1) = ((i0 / ss) as usize, (i1 / ss) as usize);
        for px in px0..=px1 {
            let lo = if px == px0 { i0 - px as i64 * ss } else { 0 };
            let hi = if px == px1 { i1 - px as i64 * ss } else { ss - 1 };
            let bits = ((1u64 << (hi - lo + 1)) - 1) << lo;
            self.mask[row + px] |= bits << shift;
        }
        let sp = &mut self.spans[y];
        sp.0 = sp.0.min(px0 as u32);
        sp.1 = sp.1.max(px1 as u32 + 1);
        self.y_lo = self.y_lo.min(y);
        self.y_hi = self.y_hi.max(y + 1);
    }

    /// Adds the disk of radius `r` centred at device point (`cx`, `cy`).
    pub fn add_disk(&mut self, cx: f64, cy: f64, r: f64) {
        if !(cx.is_finite() && cy.is_finite()) {
            return;
        }
        let ss = Self::SS;
        let j0 = ((cy - r) * ss - 0.5).ceil() as i64;
        let j1 = ((cy + r) * ss - 0.5).floor() as i64;
        let r2 = r * r;
        for j in j0..=j1 {
            let dy = (j as f64 + 0.5) / ss - cy;
            let hw2 = r2 - dy * dy;
            if hw2 < 0.0 {
                continue;
            }
            let hw = hw2.sqrt();
            let i0 = ((cx - hw) * ss - 0.5).ceil() as i64;
            let i1 = ((cx + hw) * ss - 0.5).floor() as i64;
            self.set_row_bits(j, i0, i1);
        }
    }

    /// Adds the axis-aligned device rectangle [`x0`, `x1`] × [`y0`, `y1`].
    pub fn add_rect(&mut self, x0: f64, y0: f64, x1: f64, y1: f64) {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return;
        }
        let ss = Self::SS;
        let j0 = (y0 * ss - 0.5).ceil() as i64;
        let j1 = (y1 * ss - 0.5).floor() as i64;
        let i0 = (x0 * ss - 0.5).ceil() as i64;
        let i1 = (x1 * ss - 0.5).floor() as i64;
        for j in j0..=j1 {
            self.set_row_bits(j, i0, i1);
        }
    }

    /// Composites the union over `pm` (Normal blend, opaque paint) and empties the layer.
    pub fn flush_into(&mut self, pm: &mut Pixmap) {
        if self.is_empty() {
            self.clip = None;
            return;
        }
        let clip = self.clip.take();
        let clip_ref = clip.as_deref().map_or(ClipRef::None, |c| c.clip_ref_all());
        let w = self.w;
        let same_size = pm.width as usize == w && pm.height as usize == self.h;
        let rgb = self.rgb;
        let su = rgb.map(|c| (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
        for y in self.y_lo..self.y_hi {
            let (x0, x1) = std::mem::replace(&mut self.spans[y], (u32::MAX, 0));
            if x0 >= x1 {
                continue;
            }
            let row = y * w;
            for x in x0 as usize..x1 as usize {
                let m = std::mem::take(&mut self.mask[row + x]);
                if m == 0 || !same_size {
                    continue;
                }
                let ca = clip_ref.at(row, x, y);
                if ca == 0 {
                    continue;
                }
                let off = (row + x) * 4;
                let d = &mut pm.data[off..off + 4];
                if m == u64::MAX && ca == 255 {
                    d[0] = su[0];
                    d[1] = su[1];
                    d[2] = su[2];
                    d[3] = 255;
                    continue;
                }
                let a = m.count_ones() as f32 * (1.0 / 64.0) * (ca as f32 / 255.0);
                if d[3] == 255 {
                    d[0] = over_f32(rgb[0], d[0], a);
                    d[1] = over_f32(rgb[1], d[1], a);
                    d[2] = over_f32(rgb[2], d[2], a);
                } else {
                    let bd = [
                        d[0] as f32 / 255.0,
                        d[1] as f32 / 255.0,
                        d[2] as f32 / 255.0,
                        d[3] as f32 / 255.0,
                    ];
                    let out = blend_pixel(bd, rgb, a, BlendMode::Normal);
                    for k in 0..4 {
                        d[k] = (out[k] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        self.y_lo = self.h;
        self.y_hi = 0;
    }
}

/// Conflation-free accumulation of non-overlapping translucent shapes.
///
/// Shapes that tile an area (abutting strips, a mesh of cells) are summed by coverage in a
/// premultiplied layer and composited once, so their shared anti-aliased edges add up to full
/// coverage instead of letting the backdrop leak through the seam. A shape that would push the
/// summed coverage of any pixel above 1 overlaps earlier ones: the caller must flush first.
pub struct CoverageLayer {
    w: usize,
    h: usize,
    cov: Vec<f32>,
    acc: Vec<[f32; 4]>,
    dirty: [usize; 4],
    /// Touched x-range of each row, so a flush only visits what was painted.
    spans: Vec<(u32, u32)>,
    rows: Vec<(usize, usize, usize, usize)>,
    scratch: Vec<f32>,
    xings: Vec<(f64, i32)>,
    /// Unrounded colour of opaque pixels as last flushed, reused as the backdrop of the next
    /// flush while the page still holds its rounding, so layers stacked over each other round
    /// once instead of once per layer. Allocated on the first flush.
    shadow: Vec<[f32; 3]>,
}

impl CoverageLayer {
    pub const MAX_PIXELS: usize = 1 << 22;
    pub const MAX_EDGES: usize = 256;

    pub fn new(width: u32, height: u32) -> Option<Self> {
        let (w, h) = (width as usize, height as usize);
        let n = w.checked_mul(h)?;
        if n == 0 || n > Self::MAX_PIXELS {
            return None;
        }
        Some(Self {
            w,
            h,
            cov: vec![0.0; n],
            acc: vec![[0.0; 4]; n],
            dirty: [w, h, 0, 0],
            spans: vec![(u32::MAX, 0); h],
            rows: Vec::new(),
            scratch: Vec::new(),
            xings: Vec::with_capacity(16),
            shadow: Vec::new(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.dirty[0] >= self.dirty[2]
    }

    /// Adds `path` painted with `rgb`·`alpha` (clipped by `clip`). Returns `false`, leaving the
    /// layer untouched, when the shape overlaps what the layer already holds.
    pub fn add_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        rgb: [f32; 3],
        alpha: f32,
        clip: Option<&ClipMask>,
    ) -> bool {
        let edges = build_edges_clipped(path, 0.0, self.h as f64);
        if edges.is_empty() {
            return true;
        }
        let y_lo = edges.iter().map(|e| e.y0).fold(f64::INFINITY, f64::min).floor().max(0.0) as usize;
        let y_hi = (edges.iter().map(|e| e.y1).fold(f64::NEG_INFINITY, f64::max).ceil().max(0.0) as usize)
            .min(self.h);
        self.rows.clear();
        self.scratch.clear();
        let clip_ref = clip.map(|c| c.clip_ref_all()).unwrap_or(ClipRef::None);
        let mut xings = std::mem::take(&mut self.xings);
        let all: Vec<usize> = (0..edges.len()).collect();
        for y in y_lo..y_hi {
            let (fy0, fy1) = (y as f64, y as f64 + 1.0);
            let mut xa = f64::INFINITY;
            let mut xb = f64::NEG_INFINITY;
            for e in &edges {
                if e.y1 <= fy0 || e.y0 >= fy1 {
                    continue;
                }
                for yy in [e.y0.max(fy0), e.y1.min(fy1)] {
                    let x = e.x0 + (yy - e.y0) * e.inv_slope;
                    xa = xa.min(x);
                    xb = xb.max(x);
                }
            }
            if xa > xb {
                continue;
            }
            let x0 = xa.floor().max(0.0) as usize;
            let x1 = ((xb.ceil().max(0.0) as usize) + 1).min(self.w);
            if x0 >= x1 {
                continue;
            }
            let off = self.scratch.len();
            self.scratch.resize(off + (x1 - x0), 0.0);
            rasterize_row_coverage_indexed(&edges, &all, y, x0, x1, rule, &mut self.scratch[off..], &mut xings);
            let row_off = y * self.w;
            for (i, c) in self.scratch[off..].iter_mut().enumerate() {
                if *c <= 0.0 {
                    continue;
                }
                let ca = clip_ref.at(row_off, x0 + i, y);
                if ca < 255 {
                    *c *= ca as f32 * (1.0 / 255.0);
                }
                if self.cov[row_off + x0 + i] + *c > 1.0 + 1.0 / 64.0 {
                    self.xings = xings;
                    return false;
                }
            }
            self.rows.push((y, x0, x1, off));
        }
        self.xings = xings;
        let a = alpha.clamp(0.0, 1.0);
        for &(y, x0, x1, off) in &self.rows {
            let row_off = y * self.w;
            let mut any = false;
            for (i, &c) in self.scratch[off..off + (x1 - x0)].iter().enumerate() {
                if c <= 0.0 {
                    continue;
                }
                any = true;
                let p = row_off + x0 + i;
                self.cov[p] += c;
                let ca = c * a;
                let s = &mut self.acc[p];
                s[0] += rgb[0] * ca;
                s[1] += rgb[1] * ca;
                s[2] += rgb[2] * ca;
                s[3] += ca;
            }
            if any {
                let sp = &mut self.spans[y];
                sp.0 = sp.0.min(x0 as u32);
                sp.1 = sp.1.max(x1 as u32);
                self.dirty[0] = self.dirty[0].min(x0);
                self.dirty[1] = self.dirty[1].min(y);
                self.dirty[2] = self.dirty[2].max(x1);
                self.dirty[3] = self.dirty[3].max(y + 1);
            }
        }
        true
    }

    /// Composites the accumulated layer over `pm` (Normal blend) and empties it.
    pub fn flush_into(&mut self, pm: &mut Pixmap) {
        if self.is_empty() {
            return;
        }
        let (y0, y1) = (self.dirty[1], self.dirty[3]);
        let same_size = pm.width as usize == self.w && pm.height as usize == self.h;
        if same_size && self.shadow.is_empty() {
            self.shadow = vec![[-1.0; 3]; self.w * self.h];
        }
        for y in y0..y1 {
            let (sx0, sx1) = std::mem::replace(&mut self.spans[y], (u32::MAX, 0));
            if sx0 >= sx1 {
                continue;
            }
            let r = y * self.w + sx0 as usize..y * self.w + sx1 as usize;
            if same_size {
                for p in r.clone() {
                    let s = self.acc[p];
                    if s[3] <= 0.0 {
                        continue;
                    }
                    let sa = s[3].min(1.0);
                    let d = &mut pm.data[p * 4..p * 4 + 4];
                    let da = d[3] as f32 * (1.0 / 255.0);
                    let dw = da * (1.0 - sa);
                    let out_a = sa + dw;
                    if out_a <= 0.0 {
                        continue;
                    }
                    let sh = &mut self.shadow[p];
                    let mut bd = [d[0] as f32, d[1] as f32, d[2] as f32];
                    if d[3] == 255 && (0..3).all(|k| sh[k] >= 0.0 && (sh[k] + 0.5) as u8 == d[k]) {
                        bd = *sh;
                    }
                    for k in 0..3 {
                        let v = ((s[k] + bd[k] * (1.0 / 255.0) * dw) / out_a * 255.0).clamp(0.0, 255.0);
                        d[k] = (v + 0.5) as u8;
                        sh[k] = v;
                    }
                    d[3] = (out_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    if d[3] != 255 {
                        *sh = [-1.0; 3];
                    }
                }
            }
            self.cov[r.clone()].fill(0.0);
            self.acc[r].fill([0.0; 4]);
        }
        self.dirty = [self.w, self.h, 0, 0];
    }
}

#[cfg(test)]
mod tests {
    use super::Pixmap;

    #[test]
    fn periodic_box_filter_averages_subpixel_checkerboard() {
        let mut p = Pixmap::new_transparent(8, 8).unwrap();
        for y in 0..8 {
            for x in 0..8 {
                let v = if (x + y) % 2 == 0 { 0 } else { 255 };
                p.data[(y * 8 + x) * 4..][..4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        p.periodic_box_filter(2.0, 2.0);
        for px in p.data.chunks_exact(4) {
            assert!((127..=128).contains(&px[0]) && px[3] == 255, "{px:?}");
        }
    }

    #[test]
    fn periodic_box_filter_wraps_around_edges() {
        let mut p = Pixmap::new_transparent(4, 1).unwrap();
        p.data[..4].copy_from_slice(&[255, 0, 0, 255]);
        p.periodic_box_filter(3.0, 1.0);
        assert_eq!(p.data[3 * 4 + 3], 85);
        assert_eq!(p.data[2 * 4 + 3], 0);
        assert_eq!(&p.data[3 * 4..3 * 4 + 3], &[255, 0, 0]);
    }

    #[test]
    fn coverage_layer_joins_abutting_translucent_shapes_without_seam() {
        let limits = crate::limits::Limits::default();
        let rect = |x0: f64, x1: f64| {
            let mut p = super::Path::new();
            p.move_to(x0, 0.0);
            p.line_to(x1, 0.0, &limits).unwrap();
            p.line_to(x1, 4.0, &limits).unwrap();
            p.line_to(x0, 4.0, &limits).unwrap();
            p.close();
            p
        };
        let mut pm = Pixmap::new_white(4, 4).unwrap();
        let mut layer = super::CoverageLayer::new(4, 4).unwrap();
        let black = [0.0, 0.0, 0.0];
        assert!(layer.add_path(&rect(0.0, 1.3), super::FillRule::NonZero, black, 0.5, None));
        assert!(layer.add_path(&rect(1.3, 4.0), super::FillRule::NonZero, black, 0.5, None));
        assert!(!layer.add_path(&rect(0.5, 1.0), super::FillRule::NonZero, black, 0.5, None));
        layer.flush_into(&mut pm);
        assert!(layer.is_empty());
        for px in pm.data.chunks_exact(4) {
            assert!((127..=128).contains(&px[0]) && px[3] == 255, "{px:?}");
        }
    }
}

#[cfg(test)]
mod text_knockout_tests {
    use super::*;

    #[test]
    fn knockout_layer_composites_each_pixel_over_the_backdrop_with_the_last_glyph() {
        let mut pix = Pixmap::new_white(20, 20).unwrap();
        let mut square = Path::new();
        square.rect(0.0, 0.0, 10.0, 10.0, &crate::limits::Limits::default()).unwrap();
        let square = Arc::new(square);
        let lin = [1.0, 0.0, 0.0, 1.0];
        let mut ko = TextKnockout::default();
        let (red, blue) = ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        for (origin, rgb) in [((2.0, 2.0), red), ((2.0, 2.0), blue), ((6.0, 6.0), red)] {
            ko.push_glyph(&mut pix, (1, 7, 1, [0; 4], 0, 0), || Arc::clone(&square), lin, origin, rgb, 0.5, None);
        }
        ko.flush(&mut pix);
        let px = |x: usize, y: usize| pix.data[(y * 20 + x) * 4..][..4].to_vec();
        assert_eq!(px(3, 3), [128, 128, 255, 255]);
        assert_eq!(px(8, 8), [255, 128, 128, 255]);
        assert_eq!(px(14, 14), [255, 128, 128, 255]);
        assert_eq!(px(0, 0), [255, 255, 255, 255]);
    }
}

/// Source taps `(index, weight)` of [`Pixmap::draw_image_with_mask`]'s box filter along one
/// image axis for a device pixel centred at image coordinate `c` (`flip` for the bottom-up
/// vertical axis), appended to `taps`. Returns `None` when the footprint misses the image,
/// else whether every source sample was visited (step 1).
fn box_taps(c: f64, half: f64, n: usize, flip: bool, taps: &mut Vec<(usize, f32)>) -> Option<bool> {
    if c + half <= 0.0 || c - half >= 1.0 {
        return None;
    }
    let (lo, hi) = if flip {
        ((1.0 - (c + half).min(1.0)) * n as f64, (1.0 - (c - half).max(0.0)) * n as f64)
    } else {
        ((c - half).max(0.0) * n as f64, (c + half).min(1.0) * n as f64)
    };
    if hi <= lo {
        return None;
    }
    let i0 = (lo.floor() as usize).min(n - 1);
    let i1 = (hi.ceil() as usize).clamp(i0 + 1, n);
    let step = ((i1 - i0) / 8).max(1);
    let mut i = i0;
    while i < i1 {
        let wgt = if step == 1 { ((i + 1) as f64).min(hi) - (i as f64).max(lo) } else { 1.0 }.max(0.0) as f32;
        taps.push((i, wgt));
        i += step;
    }
    Some(step == 1)
}
