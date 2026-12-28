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
        let y_min = (bounds[1].floor() as isize).clamp(0, h as isize) as usize;
        let y_max = (bounds[3].ceil() as isize).clamp(0, h as isize) as usize;
        let x_min = (bounds[0].floor() as isize).clamp(0, w as isize) as usize;
        let x_max = (bounds[2].ceil() as isize).clamp(0, w as isize) as usize;
        if y_min >= y_max || x_min >= x_max {
            return;
        }

        let edges = build_edges(path);
        if edges.is_empty() {
            return;
        }

        let row_count = y_max - y_min;
        let clip_slice = clip.map(|c| c.alpha.as_slice());
        let parallel = row_count >= 64 && edges.len() >= 128;

        let paint_row = |y: usize, row_data: &mut [u8]| {
            let mut cov = vec![0.0f32; x_max - x_min];
            rasterize_row_coverage(&edges, y, x_min, x_max, rule, &mut cov);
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
        if parallel {
            slice
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy, row_data)| paint_row(y_min + dy, row_data));
        } else {
            for (dy, row_data) in slice.chunks_mut(w * 4).enumerate() {
                paint_row(y_min + dy, row_data);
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

/// 8-bit alpha clipping mask intersected in-place to handle long chains of clips cleanly (`cebolla`).
#[derive(Debug, Clone)]
pub struct ClipMask {
    pub width: u32,
    pub height: u32,
    pub alpha: Vec<u8>,
}

impl ClipMask {
    pub fn full(width: u32, height: u32) -> Option<Self> {
        let len = (width as usize).checked_mul(height as usize)?;
        Some(Self {
            width,
            height,
            alpha: vec![255u8; len],
        })
    }

    /// Intersect this mask in place with the filled coverage of `path`.
    pub fn intersect_path(&mut self, path: &Path, rule: FillRule) {
        let w = self.width as usize;
        let h = self.height as usize;
        let edges = build_edges(path);
        if edges.is_empty() {
            self.alpha.fill(0);
            return;
        }
        let bounds = path.bounds().unwrap_or([0.0, 0.0, 0.0, 0.0]);
        let y_min = (bounds[1].floor() as isize).clamp(0, h as isize) as usize;
        let y_max = (bounds[3].ceil() as isize).clamp(0, h as isize) as usize;
        let x_min = (bounds[0].floor() as isize).clamp(0, w as isize) as usize;
        let x_max = (bounds[2].ceil() as isize).clamp(0, w as isize) as usize;

        // Zero rows outside path bounds
        self.alpha[..y_min * w].fill(0);
        if y_max < h {
            self.alpha[y_max * w..].fill(0);
        }

        if y_min >= y_max || x_min >= x_max {
            self.alpha.fill(0);
            return;
        }

        // Fast skip if mask is already completely empty.
        if self.alpha.iter().all(|&a| a == 0) {
            return;
        }
        let slice = &mut self.alpha[y_min * w..y_max * w];
        let parallel = (y_max - y_min) >= 64 && edges.len() >= 128;
        let work = |(dy, row): (usize, &mut [u8])| {
            let y = y_min + dy;
            row[..x_min].fill(0);
            row[x_max..].fill(0);
            let mut cov = vec![0.0f32; x_max - x_min];
            rasterize_row_coverage(&edges, y, x_min, x_max, rule, &mut cov);
            for (dx, &c) in cov.iter().enumerate() {
                let x = x_min + dx;
                let prev = row[x] as f32 / 255.0;
                row[x] = (prev * c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        };
        if parallel {
            slice.par_chunks_mut(w).enumerate().for_each(work);
        } else {
            slice.chunks_mut(w).enumerate().for_each(work);
        }
    }

    pub fn intersect_mask(&mut self, other: &[u8]) {
        for (a, &b) in self.alpha.iter_mut().zip(other.iter()) {
            *a = ((*a as u16 * b as u16 + 127) / 255) as u8;
        }
    }

    /// Tight bounding box `(min_x, min_y, max_x_excl, max_y_excl)` of pixels with `alpha > 0`.
    pub fn non_zero_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut min_x = w;
        let mut max_x = 0usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        for y in 0..h {
            let row = &self.alpha[y * w..(y + 1) * w];
            if let Some(first) = row.iter().position(|&a| a > 0) {
                let last = row.iter().rposition(|&a| a > 0).unwrap_or(first);
                if y < min_y {
                    min_y = y;
                }
                if y + 1 > max_y {
                    max_y = y + 1;
                }
                if first < min_x {
                    min_x = first;
                }
                if last + 1 > max_x {
                    max_x = last + 1;
                }
            }
        }
        if min_x < max_x && min_y < max_y {
            Some((min_x as u32, min_y as u32, max_x as u32, max_y as u32))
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

fn build_edges(path: &Path) -> Vec<Edge> {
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

/// 4× vertical supersampled analytic scanline rasterizer (smooth anti-aliased edges + exact coverage).
fn rasterize_row_coverage(
    edges: &[Edge],
    y: usize,
    x_min: usize,
    x_max: usize,
    rule: FillRule,
    out_cov: &mut [f32],
) {
    const SAMPLES_Y: usize = 4;
    let width = x_max - x_min;
    let mut xings: Vec<(f64, i32)> = Vec::new();

    for sy in 0..SAMPLES_Y {
        let fy = y as f64 + (sy as f64 + 0.5) / SAMPLES_Y as f64;
        xings.clear();
        for e in edges {
            if fy >= e.y0 && fy < e.y1 {
                let x = e.x0 + (fy - e.y0) * e.inv_slope;
                xings.push((x, e.dir));
            }
        }
        if xings.is_empty() {
            continue;
        }
        xings.sort_unstable_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        let mut winding = 0i32;
        let mut parity = 0i32;
        let mut i = 0;
        let x_min_f = x_min as f64;
        let x_max_f = x_max as f64;

        while i < xings.len() {
            let x_start = xings[i].0;
            let inside_before = match rule {
                FillRule::NonZero => winding != 0,
                FillRule::EvenOdd => (parity & 1) != 0,
            };
            winding += xings[i].1;
            parity ^= 1;
            let inside_after = match rule {
                FillRule::NonZero => winding != 0,
                FillRule::EvenOdd => (parity & 1) != 0,
            };
            let _ = inside_before;
            if inside_after && i + 1 < xings.len() {
                let x_end = xings[i + 1].0;
                if x_end > x_start && x_end > x_min_f && x_start < x_max_f {
                    let s = x_start.max(x_min_f);
                    let e = x_end.min(x_max_f);
                    let px_start = (s.floor() as usize).clamp(x_min, x_max - 1);
                    let px_end = ((e.ceil() as usize).saturating_sub(1)).clamp(px_start, x_max - 1);
                    let inv_sy = 1.0 / SAMPLES_Y as f32;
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

    for c in out_cov.iter_mut() {
        if *c > 1.0 {
            *c = 1.0;
        }
    }
    let _ = width;
}
