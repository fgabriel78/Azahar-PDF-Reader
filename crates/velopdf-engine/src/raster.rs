use rayon::prelude::*;

use crate::color::{blend_pixel, BlendMode};
use crate::object::{mat_invert, mat_transform_point};
use crate::path::{FillRule, Path};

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
        let mut rgb = Vec::with_capacity(n * 3);
        for px in self.data.chunks_exact(4) {
            let a = px[3] as f32 / 255.0;
            let inv = 1.0 - a;
            rgb.push((px[0] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
            rgb.push((px[1] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
            rgb.push((px[2] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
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
        if path.is_empty() || alpha <= 0.0 {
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

        // Fast path: axis-aligned opaque rectangle covering [x_min..x_max] x [y_min..y_max].
        if !knockout
            && blend_mode == BlendMode::Normal
            && alpha >= 0.999
            && path_covers_rect(path, x_min as f64, y_min as f64, x_max as f64, y_max as f64)
        {
            let sr = (color_rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let sg = (color_rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let sb = (color_rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            let px_rgba = [sr, sg, sb, 255u8];
            let clip_slice = clip.map(|c| c.alpha.as_slice());
            for y in y_min..y_max {
                let row_off = y * w;
                let dst_row = &mut self.data[row_off * 4..(row_off + w) * 4];
                if let Some(cs) = clip_slice {
                    for x in x_min..x_max {
                        let ca = cs[row_off + x];
                        if ca == 0 {
                            continue;
                        }
                        let off = x * 4;
                        if ca == 255 {
                            dst_row[off..off + 4].copy_from_slice(&px_rgba);
                        } else {
                            let a = ca as u32;
                            let inv = 255 - a;
                            dst_row[off] = ((sr as u32 * a + dst_row[off] as u32 * inv + 127) / 255) as u8;
                            dst_row[off + 1] = ((sg as u32 * a + dst_row[off + 1] as u32 * inv + 127) / 255) as u8;
                            dst_row[off + 2] = ((sb as u32 * a + dst_row[off + 2] as u32 * inv + 127) / 255) as u8;
                            dst_row[off + 3] = ((255 * a + dst_row[off + 3] as u32 * inv + 127) / 255) as u8;
                        }
                    }
                } else {
                    for x in x_min..x_max {
                        let off = x * 4;
                        dst_row[off..off + 4].copy_from_slice(&px_rgba);
                    }
                }
            }
            return;
        }

        let edges = build_edges_clipped(path, y_min as f64, y_max as f64);
        if edges.is_empty() {
            return;
        }

        let row_count = y_max - y_min;
        let clip_slice = clip.map(|c| c.alpha.as_slice());

        // Bucket edges into vertical bands when edge count is large (e.g., `ovillo` with 1M edges)
        // so each scanline only inspects edges intersecting its band.
        const BAND_H: usize = 16;
        let use_buckets = edges.len() >= 1024 && row_count >= BAND_H;
        let n_bands = (row_count + BAND_H - 1) / BAND_H;
        let band_buckets: Vec<Vec<usize>> = if use_buckets {
            let mut b = vec![Vec::new(); n_bands];
            for (ei, e) in edges.iter().enumerate() {
                let b0 = ((e.y0.floor() as isize - y_min as isize).max(0) as usize) / BAND_H;
                let b1 = (((e.y1.ceil() as isize - 1 - y_min as isize).max(0) as usize) / BAND_H)
                    .min(n_bands - 1);
                for slot in &mut b[b0.min(n_bands - 1)..=b1] {
                    slot.push(ei);
                }
            }
            b
        } else {
            Vec::new()
        };

        let paint_row = |y: usize, row_data: &mut [u8], cov: &mut [f32], xings: &mut Vec<(f64, i32)>, band_edges: Option<&[usize]>| {
            cov.fill(0.0);
            match band_edges {
                Some(idxs) => rasterize_row_coverage_indexed(&edges, idxs, y, x_min, x_max, rule, cov, xings),
                None => rasterize_row_coverage_buf(&edges, y, x_min, x_max, rule, cov, xings),
            }
            let row_off = y * w;
            for (dx, &c) in cov.iter().enumerate() {
                if c <= 0.0 {
                    continue;
                }
                let x = x_min + dx;
                let clip_a = match clip_slice {
                    Some(cs) => cs[row_off + x] as f32 / 255.0,
                    None => 1.0,
                };
                let eff_a = c * alpha * clip_a;
                if eff_a <= 0.0005 {
                    continue;
                }
                let off = x * 4;
                if knockout {
                    // Per ISO 32000 §11.4.6, inside a knockout group each object composites over
                    // the group's initial transparent backdrop (interpolating by coverage*clip).
                    let m = (c * clip_a).clamp(0.0, 1.0);
                    let inv = 1.0 - m;
                    let src_a = alpha.clamp(0.0, 1.0);
                    row_data[off] = ((color_rgb[0] * 255.0 * m + row_data[off] as f32 * inv) + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 1] = ((color_rgb[1] * 255.0 * m + row_data[off + 1] as f32 * inv) + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 2] = ((color_rgb[2] * 255.0 * m + row_data[off + 2] as f32 * inv) + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 3] = ((src_a * 255.0 * m + row_data[off + 3] as f32 * inv) + 0.5).clamp(0.0, 255.0) as u8;
                } else {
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
        };

        let start_byte = y_min * w * 4;
        let end_byte = y_max * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        let parallel = row_count >= 64 && edges.len() >= 128;
        if use_buckets {
            slice
                .par_chunks_mut(w * 4 * BAND_H)
                .enumerate()
                .for_each(|(bi, band_data)| {
                    let idxs = &band_buckets[bi];
                    if idxs.is_empty() {
                        return;
                    }
                    let mut cov = vec![0.0f32; x_max - x_min];
                    let mut xings = Vec::with_capacity(64);
                    for (dy, row_data) in band_data.chunks_mut(w * 4).enumerate() {
                        paint_row(y_min + bi * BAND_H + dy, row_data, &mut cov, &mut xings, Some(idxs));
                    }
                });
        } else if parallel {
            slice
                .par_chunks_mut(w * 4 * BAND_H)
                .enumerate()
                .for_each(|(bi, band_data)| {
                    let mut cov = vec![0.0f32; x_max - x_min];
                    let mut xings = Vec::with_capacity(64);
                    for (dy, row_data) in band_data.chunks_mut(w * 4).enumerate() {
                        paint_row(y_min + bi * BAND_H + dy, row_data, &mut cov, &mut xings, None);
                    }
                });
        } else {
            let mut cov = vec![0.0f32; x_max - x_min];
            let mut xings = Vec::with_capacity(32);
            for (dy, row_data) in slice.chunks_mut(w * 4).enumerate() {
                paint_row(y_min + dy, row_data, &mut cov, &mut xings, None);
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
    pub fn composite_over_at(
        &mut self,
        src: &Pixmap,
        dst_x: u32,
        dst_y: u32,
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
    ) {
        if dst_x >= self.width || dst_y >= self.height || alpha <= 0.0 {
            return;
        }
        let copy_w = src.width.min(self.width - dst_x) as usize;
        let copy_h = src.height.min(self.height - dst_y) as usize;
        let dw = self.width as usize;
        let sw = src.width as usize;
        let clip_slice = clip.map(|c| c.alpha.as_slice());

        for sy in 0..copy_h {
            let dy = dst_y as usize + sy;
            let dst_row_off = dy * dw;
            let src_row_off = sy * sw;
            for sx in 0..copy_w {
                let soff = (src_row_off + sx) * 4;
                let sa = (src.data[soff + 3] as f32 / 255.0) * alpha;
                if sa <= 0.0005 {
                    continue;
                }
                let dx = dst_x as usize + sx;
                let ca = clip_slice
                    .map(|cs| cs[dst_row_off + dx] as f32 / 255.0)
                    .unwrap_or(1.0);
                let eff_a = sa * ca;
                if eff_a <= 0.0005 {
                    continue;
                }
                let doff = (dst_row_off + dx) * 4;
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
                let out = blend_pixel(bd, srgb, eff_a, mode);
                self.data[doff] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                self.data[doff + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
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
        let clip_slice = clip.map(|c| c.alpha.as_slice());

        // Compute source pixel footprint per device pixel to enable box area-averaging
        // when downscaling (prevents aliasing/moiré on downscaled 1-bit masks and bitmaps).
        let src_dx = (inv[0].abs() + inv[2].abs()) * iw as f64;
        let src_dy = (inv[1].abs() + inv[3].abs()) * ih as f64;
        let downscale = (src_dx > 1.15 || src_dy > 1.15) && iw > 1 && ih > 1;
        let half_du = 0.5 * (inv[0].abs() + inv[2].abs());
        let half_dv = 0.5 * (inv[1].abs() + inv[3].abs());
        let mask_downscale = hi_mask.is_some_and(|(mw, mh, _)| {
            let mdx = (inv[0].abs() + inv[2].abs()) * mw as f64;
            let mdy = (inv[1].abs() + inv[3].abs()) * mh as f64;
            (mdx > 1.15 || mdy > 1.15) && mw > 1 && mh > 1
        });

        let start_byte = y0 * w * 4;
        let end_byte = y1 * w * 4;
        let slice = &mut self.data[start_byte..end_byte];
        slice
            .par_chunks_mut(w * 4)
            .enumerate()
            .for_each(|(dy, row_data)| {
                let y = y0 + dy;
                let row_off = y * w;
                let py = y as f64 + 0.5;
                for x in x0..x1 {
                    let px = x as f64 + 0.5;
                    let (u, v) = mat_transform_point(inv, px, py);
                    let (sr, sg, sb, sa_img) = if downscale {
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
                                    let a_s = img_rgba[ioff + 3] as f32 / 255.0;
                                    let wa = wt * a_s;
                                    acc_r += (img_rgba[ioff] as f32 / 255.0) * wa;
                                    acc_g += (img_rgba[ioff + 1] as f32 / 255.0) * wa;
                                    acc_b += (img_rgba[ioff + 2] as f32 / 255.0) * wa;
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
                        // so edge pixels get exact partial coverage instead of being dropped or over-darkened.
                        let foot_area = if step_x == 1 && step_y == 1 {
                            ((2.0 * half_du * iw as f64) * (2.0 * half_dv * ih as f64)) as f32
                        } else {
                            total_w
                        };
                        let avg_a = acc_a / foot_area.max(total_w);
                        (acc_r / acc_a, acc_g / acc_a, acc_b / acc_a, avg_a)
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
                            img_rgba[ioff] as f32 / 255.0,
                            img_rgba[ioff + 1] as f32 / 255.0,
                            img_rgba[ioff + 2] as f32 / 255.0,
                            img_rgba[ioff + 3] as f32 / 255.0,
                        )
                    };
                    let ca = clip_slice
                        .map(|cs| cs[row_off + x] as f32 / 255.0)
                        .unwrap_or(1.0);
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
                                        m_sum += mv as f32 / 255.0;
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
                            mbuf.get(my * mw as usize + mx).copied().unwrap_or(255) as f32 / 255.0
                        }
                        None => 1.0,
                    };
                    let eff_a = sa_img * mask_a * alpha * ca;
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
                    let srgb = [sr, sg, sb];
                    let out = blend_pixel(bd, srgb, eff_a, mode);
                    row_data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row_data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
            });
    }
}

/// 8-bit alpha clipping mask intersected in-place with an incrementally maintained
/// active bounding box `(bx0..bx1, by0..by1)` to handle long chains of clips cleanly (`cebolla`).
#[derive(Debug, Clone)]
pub struct ClipMask {
    pub width: u32,
    pub height: u32,
    pub alpha: Vec<u8>,
    pub bx0: usize,
    pub by0: usize,
    pub bx1: usize,
    pub by1: usize,
}

impl ClipMask {
    pub fn full(width: u32, height: u32) -> Option<Self> {
        let len = (width as usize).checked_mul(height as usize)?;
        Some(Self {
            width,
            height,
            alpha: vec![255u8; len],
            bx0: 0,
            by0: 0,
            bx1: width as usize,
            by1: height as usize,
        })
    }

    pub fn from_alpha(width: u32, height: u32, alpha: Vec<u8>) -> Self {
        let mut m = Self {
            width,
            height,
            alpha,
            bx0: 0,
            by0: 0,
            bx1: width as usize,
            by1: height as usize,
        };
        m.recompute_bounds(0, 0, width as usize, height as usize);
        m
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bx0 >= self.bx1 || self.by0 >= self.by1
    }

    fn recompute_bounds(&mut self, rx0: usize, ry0: usize, rx1: usize, ry1: usize) {
        let w = self.width as usize;
        let mut min_x = rx1;
        let mut max_x = rx0;
        let mut min_y = ry1;
        let mut max_y = ry0;
        for y in ry0..ry1 {
            let row = &self.alpha[y * w + rx0..y * w + rx1];
            if let Some(first) = row.iter().position(|&a| a > 0) {
                let last = row.iter().rposition(|&a| a > 0).unwrap_or(first);
                if y < min_y {
                    min_y = y;
                }
                if y + 1 > max_y {
                    max_y = y + 1;
                }
                let fx = rx0 + first;
                let lx = rx0 + last + 1;
                if fx < min_x {
                    min_x = fx;
                }
                if lx > max_x {
                    max_x = lx;
                }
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

    /// Intersect this mask in place with the filled coverage of `path`.
    pub fn intersect_path(&mut self, path: &Path, rule: FillRule) {
        if self.is_empty() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let old_x0 = self.bx0;
        let old_y0 = self.by0;
        let old_x1 = self.bx1;
        let old_y1 = self.by1;

        let Some(bounds) = path.bounds() else {
            for y in old_y0..old_y1 {
                self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
            }
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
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

        // Zero only the previously active rows outside the new intersection bounds.
        for y in old_y0..iy0.min(old_y1) {
            self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
        }
        for y in iy1.max(old_y0)..old_y1 {
            self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
        }

        if iy0 >= iy1 || ix0 >= ix1 {
            for y in iy0..iy1 {
                self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
            }
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            return;
        }

        let edges = build_edges_clipped(path, iy0 as f64, iy1 as f64);
        if edges.is_empty() {
            for y in iy0..iy1 {
                self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
            }
            self.bx0 = 0;
            self.by0 = 0;
            self.bx1 = 0;
            self.by1 = 0;
            return;
        }

        // Exact Jordan-curve fast path: if no edge of `path` intersects the active box
        // [ix0..ix1] x [iy0..iy1], the entire box is either 100% inside (no-op) or 100% outside (empty).
        let rx0 = ix0 as f64;
        let ry0 = iy0 as f64;
        let rx1 = ix1 as f64;
        let ry1 = iy1 as f64;
        let mut any_edge_in_box = false;
        for e in &edges {
            let x_at_y0 = e.x0;
            let x_at_y1 = e.x0 + (e.y1 - e.y0) * e.inv_slope;
            let ex_min = x_at_y0.min(x_at_y1);
            let ex_max = x_at_y0.max(x_at_y1);
            if ex_max <= rx0 || ex_min >= rx1 {
                continue;
            }
            // Refine segment y-interval clipped to [ry0, ry1]
            let cy0 = e.y0.max(ry0);
            let cy1 = e.y1.min(ry1);
            if cy1 <= cy0 {
                continue;
            }
            let cx0 = e.x0 + (cy0 - e.y0) * e.inv_slope;
            let cx1 = e.x0 + (cy1 - e.y0) * e.inv_slope;
            if cx0.max(cx1) > rx0 && cx0.min(cx1) < rx1 {
                any_edge_in_box = true;
                break;
            }
        }
        if !any_edge_in_box {
            // Test center point of [ix0..ix1] x [iy0..iy1] by ray-casting to +x.
            let tx = 0.5 * (rx0 + rx1);
            let ty = 0.5 * (ry0 + ry1);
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
                // Zero only the strips outside [ix0..ix1] if the box shrank horizontally.
                if ix0 > old_x0 || ix1 < old_x1 {
                    for y in iy0..iy1 {
                        self.alpha[y * w + old_x0..y * w + ix0].fill(0);
                        self.alpha[y * w + ix1..y * w + old_x1].fill(0);
                    }
                    self.recompute_bounds(ix0, iy0, ix1, iy1);
                } else if iy0 > old_y0 || iy1 < old_y1 {
                    self.recompute_bounds(ix0, iy0, ix1, iy1);
                }
                return;
            } else {
                for y in iy0..iy1 {
                    self.alpha[y * w + old_x0..y * w + old_x1].fill(0);
                }
                self.bx0 = 0;
                self.by0 = 0;
                self.bx1 = 0;
                self.by1 = 0;
                return;
            }
        }

        let slice = &mut self.alpha[iy0 * w..iy1 * w];
        let parallel = (iy1 - iy0) >= 64 && edges.len() >= 128;
        if parallel {
            slice.par_chunks_mut(w).enumerate().for_each(|(dy, row)| {
                let y = iy0 + dy;
                row[old_x0..ix0].fill(0);
                row[ix1..old_x1].fill(0);
                let mut cov = vec![0.0f32; ix1 - ix0];
                let mut xings = Vec::with_capacity(32);
                rasterize_row_coverage_buf(&edges, y, ix0, ix1, rule, &mut cov, &mut xings);
                for (dx, &c) in cov.iter().enumerate() {
                    let x = ix0 + dx;
                    let prev = row[x];
                    if prev > 0 {
                        row[x] = (prev as f32 * c + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }
            });
        } else {
            let mut cov = vec![0.0f32; ix1 - ix0];
            let mut xings = Vec::with_capacity(32);
            for (dy, row) in slice.chunks_mut(w).enumerate() {
                let y = iy0 + dy;
                row[old_x0..ix0].fill(0);
                row[ix1..old_x1].fill(0);
                cov.fill(0.0);
                rasterize_row_coverage_buf(&edges, y, ix0, ix1, rule, &mut cov, &mut xings);
                for (dx, &c) in cov.iter().enumerate() {
                    let x = ix0 + dx;
                    let prev = row[x];
                    if prev > 0 {
                        row[x] = (prev as f32 * c + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        self.recompute_bounds(ix0, iy0, ix1, iy1);
    }

    pub fn intersect_mask(&mut self, other: &[u8]) {
        if self.is_empty() {
            return;
        }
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
        self.recompute_bounds(self.bx0, self.by0, self.bx1, self.by1);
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
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    x0: f64,
    y0: f64,
    y1: f64,
    dir: i32, // +1 downward, -1 upward
    inv_slope: f64,
}

fn path_covers_rect(path: &Path, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
    if path.subpaths.len() != 1 {
        return false;
    }
    let pts = &path.subpaths[0].points;
    let n = pts.len();
    // Accept 4-point (or 5-point closed) axis-aligned rectangle.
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
    }
    rx0 <= x0 + 1e-6 && ry0 <= y0 + 1e-6 && rx1 >= x1 - 1e-6 && ry1 >= y1 - 1e-6
}

fn build_edges_clipped(path: &Path, clip_y0: f64, clip_y1: f64) -> Vec<Edge> {
    let mut edges = Vec::new();
    for sp in &path.subpaths {
        let n = sp.points.len();
        if n < 2 {
            continue;
        }
        // PDF implicitly closes open subpaths when filling.
        for i in 0..n {
            let (mut x0, mut y0) = sp.points[i];
            let (mut x1, mut y1) = sp.points[(i + 1) % n];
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
fn rasterize_row_coverage_buf(
    edges: &[Edge],
    y: usize,
    x_min: usize,
    x_max: usize,
    rule: FillRule,
    out_cov: &mut [f32],
    xings: &mut Vec<(f64, i32)>,
) {
    const SAMPLES_Y: usize = 4;
    for sy in 0..SAMPLES_Y {
        let fy = y as f64 + (sy as f64 + 0.5) / SAMPLES_Y as f64;
        xings.clear();
        for e in edges {
            if fy >= e.y0 && fy < e.y1 {
                let x = e.x0 + (fy - e.y0) * e.inv_slope;
                xings.push((x, e.dir));
            }
        }
        accumulate_xings(xings, x_min, x_max, rule, out_cov, 1.0 / SAMPLES_Y as f32);
    }
    for c in out_cov.iter_mut() {
        if *c > 1.0 {
            *c = 1.0;
        }
    }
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
    for sy in 0..SAMPLES_Y {
        let fy = y as f64 + (sy as f64 + 0.5) / SAMPLES_Y as f64;
        xings.clear();
        for &ei in idxs {
            let e = &edges[ei];
            if fy >= e.y0 && fy < e.y1 {
                let x = e.x0 + (fy - e.y0) * e.inv_slope;
                xings.push((x, e.dir));
            }
        }
        accumulate_xings(xings, x_min, x_max, rule, out_cov, 1.0 / SAMPLES_Y as f32);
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
