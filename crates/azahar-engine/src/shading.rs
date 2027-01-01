use rayon::prelude::*;

use crate::color::{blend_pixel, BlendMode, ColorSpace};
use crate::function::PdfFunction;
use crate::limits::Limits;
use crate::object::{mat_invert, mat_transform_point};
use crate::raster::{ClipMask, ClipRef, Pixmap};

#[derive(Debug, Clone)]
pub struct MeshTriangle {
    pub p: [(f64, f64); 3],
    pub c: [[f32; 3]; 3],
}

#[derive(Debug, Clone)]
pub struct ParametricTriangle {
    pub p: [(f64, f64); 3],
    pub c: [[f64; 4]; 3],
}

#[derive(Debug, Clone)]
pub enum Shading {
    FunctionBased {
        domain: [f64; 4], // x0, x1, y0, y1
        matrix: [f64; 6],
        color_space: ColorSpace,
        function: PdfFunction,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
    Axial {
        coords: [f64; 4], // x0, y0, x1, y1
        domain: [f64; 2],
        extend: [bool; 2],
        color_space: ColorSpace,
        function: PdfFunction,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
    Radial {
        coords: [f64; 6], // x0, y0, r0, x1, y1, r1
        domain: [f64; 2],
        extend: [bool; 2],
        color_space: ColorSpace,
        function: PdfFunction,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
    Mesh {
        triangles: Vec<MeshTriangle>,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
    ParametricMesh {
        triangles: Vec<ParametricTriangle>,
        n_comp: usize,
        color_space: ColorSpace,
        function: Option<PdfFunction>,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
    /// Streaming Type 5 lattice-form Gouraud mesh: renders arbitrarily large grids (e.g.
    /// 3000×3000 = 18M triangles) row-by-row in O(row) RAM with exact painter's order and
    /// single-pass group compositing (ISO 32000 §8.7.4.5.6).
    LatticeMesh {
        data: Vec<u8>,
        bp_coord: usize,
        bp_comp: usize,
        verts_per_row: usize,
        decode: Vec<(f64, f64)>,
        color_space: ColorSpace,
        function: Option<PdfFunction>,
        bbox: Option<[f64; 4]>,
        background: Option<[f32; 3]>,
    },
}

impl Shading {
    pub fn background_rgb(&self) -> Option<[f32; 3]> {
        match self {
            Shading::FunctionBased { background, .. }
            | Shading::Axial { background, .. }
            | Shading::Radial { background, .. }
            | Shading::Mesh { background, .. }
            | Shading::ParametricMesh { background, .. }
            | Shading::LatticeMesh { background, .. } => *background,
        }
    }

    /// Drops /Background: it applies only when the shading is used through a shading pattern,
    /// never with the `sh` operator (ISO 32000 Table 78).
    pub fn clear_background(&mut self) {
        match self {
            Shading::FunctionBased { background, .. }
            | Shading::Axial { background, .. }
            | Shading::Radial { background, .. }
            | Shading::Mesh { background, .. }
            | Shading::ParametricMesh { background, .. }
            | Shading::LatticeMesh { background, .. } => *background = None,
        }
    }

    pub fn render(
        &self,
        pixmap: &mut Pixmap,
        ctm: [f64; 6],
        alpha: f32,
        mode: BlendMode,
        clip: Option<&ClipMask>,
        limits: &Limits,
    ) {
        if let Shading::Mesh {
            triangles,
            bbox,
            background,
        } = self
        {
            if let Some(bg) = *background {
                fill_background(pixmap, bg, alpha, mode, clip);
            }
            render_mesh(pixmap, triangles, ctm, *bbox, alpha, mode, clip);
            return;
        }
        if let Shading::ParametricMesh {
            triangles,
            n_comp,
            color_space,
            function,
            bbox,
            background,
        } = self
        {
            if let Some(bg) = *background {
                fill_background(pixmap, bg, alpha, mode, clip);
            }
            render_parametric_mesh(
                pixmap,
                triangles,
                *n_comp,
                color_space,
                function.as_ref(),
                ctm,
                *bbox,
                alpha,
                mode,
                clip,
            );
            return;
        }
        if let Shading::LatticeMesh {
            data,
            bp_coord,
            bp_comp,
            verts_per_row,
            decode,
            color_space,
            function,
            bbox,
            background,
        } = self
        {
            if let Some(bg) = *background {
                fill_background(pixmap, bg, alpha, mode, clip);
            }
            render_lattice_mesh(
                pixmap,
                data,
                *bp_coord,
                *bp_comp,
                *verts_per_row,
                decode,
                color_space,
                function.as_ref(),
                ctm,
                *bbox,
                alpha,
                mode,
                clip,
            );
            return;
        }

        let Some(inv_ctm) = mat_invert(ctm) else {
            return;
        };
        let w = pixmap.width as usize;
        let h = pixmap.height as usize;
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref_all());
        let (rx0, ry0, rx1, ry1) = if let Some(c) = clip {
            match c.non_zero_bounds() {
                Some((a, b, d, e)) => (a as usize, b as usize, d as usize, e as usize),
                None => return,
            }
        } else {
            (0, 0, w, h)
        };

        let (bbox, background) = match self {
            Shading::FunctionBased { bbox, background, .. }
            | Shading::Axial { bbox, background, .. }
            | Shading::Radial { bbox, background, .. } => (*bbox, *background),
            Shading::Mesh { .. } | Shading::ParametricMesh { .. } | Shading::LatticeMesh { .. } => unreachable!(),
        };

        let inv_func_mat = match self {
            Shading::FunctionBased { matrix, .. } => mat_invert(*matrix).map(|_| *matrix),
            _ => None,
        };

        // Fast batched path for ShadingType 1 (FunctionBased) shadings: evaluates 64 pixels at a time
        // per row in parallel (enables SIMD vectorization for Type 4 loops and integer recurrences,
        // and zero-alloc VM reuse for branching Type 4 programs).
        if let Shading::FunctionBased {
            domain,
            color_space,
            function,
            ..
        } = self
        {
            if let Some(inv_m) = inv_func_mat {
                // Chaotic functions (escape-time fractals) amplify every rounding of the sample
                // point, so map pixel centres with the most direct formulas: divide by an
                // axis-aligned CTM's scale and undo a /Matrix's translation before its inverse.
                let dev_to_user = PointInverse::of_ctm(ctm, inv_ctm);
                let inv_m = PointInverse::of_matrix(inv_m);
                let row_cap = (rx1 - rx0).max(1);
                pixmap.data[ry0 * w * 4..ry1 * w * 4]
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(dy, row)| {
                        let y = ry0 + dy;
                        let py = y as f64 + 0.5;
                        let row_off = y * w;
                        let mut bx = Vec::with_capacity(row_cap);
                        let mut bca = Vec::with_capacity(row_cap);
                        let mut bu = Vec::with_capacity(row_cap);
                        let mut bv = Vec::with_capacity(row_cap);

                        for x in rx0..rx1 {
                            let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                            if ca <= 0.0005 {
                                continue;
                            }
                            let px = x as f64 + 0.5;
                            let (ux, uy) = dev_to_user.apply(px, py);
                            let in_bbox = bbox
                                .map(|bb| ux >= bb[0] && ux <= bb[2] && uy >= bb[1] && uy <= bb[3])
                                .unwrap_or(true);
                            let (fx, fy) = inv_m.apply(ux, uy);
                            let in_dom = in_bbox
                                && fx >= domain[0]
                                && fx <= domain[1]
                                && fy >= domain[2]
                                && fy <= domain[3];
                            if in_dom {
                                bx.push(x);
                                bca.push(ca);
                                bu.push(fx);
                                bv.push(fy);
                            } else if let Some(rgb) = background {
                                let off = x * 4;
                                let bd = [
                                    row[off] as f32 / 255.0,
                                    row[off + 1] as f32 / 255.0,
                                    row[off + 2] as f32 / 255.0,
                                    row[off + 3] as f32 / 255.0,
                                ];
                                let out = blend_pixel(bd, rgb, alpha * ca, mode);
                                row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            }
                        }
                        if !bx.is_empty() {
                            let mut bout = vec![[0.0f64; 4]; bx.len()];
                            if let Ok(n_out) =
                                function.eval_batch_2d(&bu, &bv, &mut bout, limits)
                            {
                                for k in 0..bx.len() {
                                    let rgb = color_space.to_rgb(&bout[k][..n_out]);
                                    let off = bx[k] * 4;
                                    let bd = [
                                        row[off] as f32 / 255.0,
                                        row[off + 1] as f32 / 255.0,
                                        row[off + 2] as f32 / 255.0,
                                        row[off + 3] as f32 / 255.0,
                                    ];
                                    let out = blend_pixel(bd, rgb, alpha * bca[k], mode);
                                    row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                    row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                    row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                    row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                                }
                            }
                        }
                    });
                return;
            }
        }

        // Fast parallel 1D LUT path for Axial shadings: samples the function in parallel instead
        // of calling eval_with_limits per pixel (prevents timeouts on 1008x1008 pages with
        // 80,000-op Type 4 functions like `ps4_larga`). The table only spans the part of the
        // axis that is visible, at about one sample per device pixel along it, so axes much
        // longer than the page keep sharp colour changes.
        if let Shading::Axial {
            coords,
            domain,
            extend,
            color_space,
            function,
            ..
        } = self
        {
            let dx = coords[2] - coords[0];
            let dy = coords[3] - coords[1];
            let denom = dx * dx + dy * dy;
            if denom < 1e-18 {
                return;
            }
            let t_at = |ux: f64, uy: f64| ((ux - coords[0]) * dx + (uy - coords[1]) * dy) / denom;
            let (mut t_lo, mut t_hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for (cx, cy) in [(rx0, ry0), (rx1, ry0), (rx0, ry1), (rx1, ry1)] {
                let (ux, uy) = mat_transform_point(inv_ctm, cx as f64, cy as f64);
                let t = t_at(ux, uy);
                t_lo = t_lo.min(t);
                t_hi = t_hi.max(t);
            }
            t_lo = t_lo.max(0.0);
            t_hi = t_hi.min(1.0);
            if !(t_hi > t_lo) {
                t_lo = 0.0;
                t_hi = 1.0;
            }
            let axis_px = (ctm[0] * dx + ctm[2] * dy).hypot(ctm[1] * dx + ctm[3] * dy);
            let span_px = (t_hi - t_lo) * axis_px;
            let lut_n: usize = if span_px.is_finite() { (span_px.ceil() as usize).clamp(512, 4096) } else { 512 };
            let eval_t = |t: f64| -> Option<[f32; 3]> {
                let u = domain[0] + t * (domain[1] - domain[0]);
                let out = function.eval_with_limits(&[u], limits).ok()?;
                Some(color_space.to_rgb(&out))
            };
            let lut: Vec<Option<[f32; 3]>> = (0..=lut_n)
                .into_par_iter()
                .map(|i| eval_t(t_lo + (t_hi - t_lo) * (i as f64 / lut_n as f64)))
                .collect();
            let c_start = if extend[0] && t_lo > 0.0 { eval_t(0.0) } else { lut[0] };
            let c_end = if extend[1] && t_hi < 1.0 { eval_t(1.0) } else { lut[lut_n] };
            let lookup = |t: f64| -> Option<[f32; 3]> {
                if t < 0.0 {
                    return if extend[0] { c_start } else { None };
                }
                if t > 1.0 {
                    return if extend[1] { c_end } else { None };
                }
                if t <= 0.0 && t_lo > 0.0 {
                    return c_start;
                }
                if t >= 1.0 && t_hi < 1.0 {
                    return c_end;
                }
                let f = ((t - t_lo) / (t_hi - t_lo)).clamp(0.0, 1.0) * lut_n as f64;
                let i0 = (f.floor() as usize).min(lut_n);
                let i1 = (i0 + 1).min(lut_n);
                let frac = (f - i0 as f64) as f32;
                match (lut[i0], lut[i1]) {
                    (Some(c0), Some(c1)) => Some([
                        c0[0] + (c1[0] - c0[0]) * frac,
                        c0[1] + (c1[1] - c0[1]) * frac,
                        c0[2] + (c1[2] - c0[2]) * frac,
                    ]),
                    (Some(c0), None) => Some(c0),
                    _ => None,
                }
            };
            pixmap.data[ry0 * w * 4..ry1 * w * 4]
                .par_chunks_mut(w * 4)
                .enumerate()
                .for_each(|(dy_i, row)| {
                    let y = ry0 + dy_i;
                    let py = y as f64 + 0.5;
                    let row_off = y * w;
                    for x in rx0..rx1 {
                        let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                        if ca <= 0.0005 {
                            continue;
                        }
                        let px = x as f64 + 0.5;
                        let (ux, uy) = mat_transform_point(inv_ctm, px, py);
                        let in_bbox = bbox
                            .map(|bb| ux >= bb[0] && ux <= bb[2] && uy >= bb[1] && uy <= bb[3])
                            .unwrap_or(true);
                        let mut rgb = if in_bbox { lookup(t_at(ux, uy)) } else { None };
                        if rgb.is_none() {
                            rgb = background;
                        }
                        let Some(rgb) = rgb else {
                            continue;
                        };
                        let off = x * 4;
                        let bd = [
                            row[off] as f32 / 255.0,
                            row[off + 1] as f32 / 255.0,
                            row[off + 2] as f32 / 255.0,
                            row[off + 3] as f32 / 255.0,
                        ];
                        let out = blend_pixel(bd, rgb, alpha * ca, mode);
                        row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                });
            return;
        }

        // Radial shadings over many pixels: like the axial path, sample the function once per
        // step of a fine table over t ∈ [0, 1] instead of at every pixel.
        const RADIAL_LUT: usize = 4096;
        if let Shading::Radial {
            coords,
            domain,
            extend,
            color_space,
            function,
            ..
        } = self
        {
            if (rx1 - rx0) * (ry1 - ry0) >= 4 * RADIAL_LUT {
                let lut: Vec<Option<[f32; 3]>> = (0..=RADIAL_LUT)
                    .into_par_iter()
                    .map(|i| {
                        let t = i as f64 / RADIAL_LUT as f64;
                        let u = domain[0] + t * (domain[1] - domain[0]);
                        let out = function.eval_with_limits(&[u], limits).ok()?;
                        Some(color_space.to_rgb(&out))
                    })
                    .collect();
                let lookup = |t: f64| -> Option<[f32; 3]> {
                    let f = t.clamp(0.0, 1.0) * RADIAL_LUT as f64;
                    let i0 = (f.floor() as usize).min(RADIAL_LUT);
                    let i1 = (i0 + 1).min(RADIAL_LUT);
                    let frac = (f - i0 as f64) as f32;
                    match (lut[i0], lut[i1]) {
                        (Some(c0), Some(c1)) => Some([
                            c0[0] + (c1[0] - c0[0]) * frac,
                            c0[1] + (c1[1] - c0[1]) * frac,
                            c0[2] + (c1[2] - c0[2]) * frac,
                        ]),
                        (Some(c0), None) => Some(c0),
                        _ => None,
                    }
                };
                pixmap.data[ry0 * w * 4..ry1 * w * 4]
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(dy_i, row)| {
                        let y = ry0 + dy_i;
                        let py = y as f64 + 0.5;
                        let row_off = y * w;
                        for x in rx0..rx1 {
                            let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                            if ca <= 0.0005 {
                                continue;
                            }
                            let px = x as f64 + 0.5;
                            let (ux, uy) = mat_transform_point(inv_ctm, px, py);
                            let in_bbox = bbox
                                .map(|bb| ux >= bb[0] && ux <= bb[2] && uy >= bb[1] && uy <= bb[3])
                                .unwrap_or(true);
                            let mut rgb = if in_bbox {
                                radial_t(coords, extend, ux, uy).and_then(lookup)
                            } else {
                                None
                            };
                            if rgb.is_none() {
                                rgb = background;
                            }
                            let Some(rgb) = rgb else {
                                continue;
                            };
                            let off = x * 4;
                            let bd = [
                                row[off] as f32 / 255.0,
                                row[off + 1] as f32 / 255.0,
                                row[off + 2] as f32 / 255.0,
                                row[off + 3] as f32 / 255.0,
                            ];
                            let out = blend_pixel(bd, rgb, alpha * ca, mode);
                            row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        }
                    });
                return;
            }
        }

        pixmap.data[ry0 * w * 4..ry1 * w * 4]
            .par_chunks_mut(w * 4)
            .enumerate()
            .for_each(|(dy, row)| {
                let y = ry0 + dy;
                let py = y as f64 + 0.5;
                let row_off = y * w;
                for x in rx0..rx1 {
                    let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                    if ca <= 0.0005 {
                        continue;
                    }
                    let px = x as f64 + 0.5;
                    let (ux, uy) = mat_transform_point(inv_ctm, px, py);
                    let mut rgb = if let Some(bb) = bbox {
                        if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                            None
                        } else {
                            self.eval_at(ux, uy, inv_func_mat, limits)
                        }
                    } else {
                        self.eval_at(ux, uy, inv_func_mat, limits)
                    };
                    if rgb.is_none() {
                        rgb = background;
                    }
                    let Some(rgb) = rgb else {
                        continue;
                    };
                    let off = x * 4;
                    let bd = [
                        row[off] as f32 / 255.0,
                        row[off + 1] as f32 / 255.0,
                        row[off + 2] as f32 / 255.0,
                        row[off + 3] as f32 / 255.0,
                    ];
                    let out = blend_pixel(bd, rgb, alpha * ca, mode);
                    row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                }
            });
    }

    fn eval_at(
        &self,
        ux: f64,
        uy: f64,
        inv_func_mat: Option<[f64; 6]>,
        limits: &Limits,
    ) -> Option<[f32; 3]> {
        match self {
            Shading::FunctionBased {
                domain,
                color_space,
                function,
                ..
            } => {
                let (dx, dy) = if let Some(im) = inv_func_mat {
                    mat_transform_point(im, ux, uy)
                } else {
                    (ux, uy)
                };
                if dx < domain[0] || dx > domain[1] || dy < domain[2] || dy > domain[3] {
                    return None;
                }
                let out = function.eval_with_limits(&[dx, dy], limits).ok()?;
                Some(color_space.to_rgb(&out))
            }
            Shading::Axial {
                coords,
                domain,
                extend,
                color_space,
                function,
                ..
            } => {
                let dx = coords[2] - coords[0];
                let dy = coords[3] - coords[1];
                let denom = dx * dx + dy * dy;
                if denom < 1e-18 {
                    return None;
                }
                let mut t = ((ux - coords[0]) * dx + (uy - coords[1]) * dy) / denom;
                if t < 0.0 {
                    if !extend[0] {
                        return None;
                    }
                    t = 0.0;
                } else if t > 1.0 {
                    if !extend[1] {
                        return None;
                    }
                    t = 1.0;
                }
                let u = domain[0] + t * (domain[1] - domain[0]);
                let out = function.eval_with_limits(&[u], limits).ok()?;
                Some(color_space.to_rgb(&out))
            }
            Shading::Radial {
                coords,
                domain,
                extend,
                color_space,
                function,
                ..
            } => {
                let t_clamped = radial_t(coords, extend, ux, uy)?;
                let u = domain[0] + t_clamped * (domain[1] - domain[0]);
                let out = function.eval_with_limits(&[u], limits).ok()?;
                Some(color_space.to_rgb(&out))
            }
            Shading::Mesh { .. } | Shading::ParametricMesh { .. } | Shading::LatticeMesh { .. } => None,
        }
    }
}

/// The radial shading parameter `t` (clamped to `[0, 1]` by `/Extend`) of the circle that
/// paints user-space point `(ux, uy)` (ISO 32000 §8.7.4.5.4), or `None` outside the shading.
#[inline]
fn radial_t(coords: &[f64; 6], extend: &[bool; 2], ux: f64, uy: f64) -> Option<f64> {
    let [x0, y0, r0, x1, y1, r1] = *coords;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let dr = r1 - r0;
    let px = ux - x0;
    let py = uy - y0;
    let a = dx * dx + dy * dy - dr * dr;
    let b = -2.0 * (px * dx + py * dy + r0 * dr);
    let c = px * px + py * py - r0 * r0;
    let t = if a.abs() < 1e-12 {
        if b.abs() < 1e-12 {
            return None;
        }
        -c / b
    } else {
        let disc = b * b - 4.0 * a * c;
        if disc < 0.0 {
            return None;
        }
        let sqrt_d = disc.sqrt();
        let t1 = (-b + sqrt_d) / (2.0 * a);
        let t2 = (-b - sqrt_d) / (2.0 * a);
        let tmax = t1.max(t2);
        let tmin = t1.min(t2);
        let valid = |s: f64| {
            r0 + s * dr >= 0.0 && (s >= 0.0 || extend[0]) && (s <= 1.0 || extend[1])
        };
        if valid(tmax) {
            tmax
        } else if valid(tmin) {
            tmin
        } else {
            return None;
        }
    };
    let t_clamped = if t < 0.0 {
        if !extend[0] {
            return None;
        }
        0.0
    } else if t > 1.0 {
        if !extend[1] {
            return None;
        }
        1.0
    } else {
        t
    };
    Some(t_clamped)
}

fn fill_background(
    pixmap: &mut Pixmap,
    rgb: [f32; 3],
    alpha: f32,
    mode: BlendMode,
    clip: Option<&ClipMask>,
) {
    let w = pixmap.width as usize;
        let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref_all());
    pixmap.data.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let row_off = y * w;
        for x in 0..w {
            let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
            if ca <= 0.0005 {
                continue;
            }
            let off = x * 4;
            let bd = [
                row[off] as f32 / 255.0,
                row[off + 1] as f32 / 255.0,
                row[off + 2] as f32 / 255.0,
                row[off + 3] as f32 / 255.0,
            ];
            let out = blend_pixel(bd, rgb, alpha * ca, mode);
            row[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            row[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
    });
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn rasterize_gouraud_tri_opaque(
    buf: &mut [u8],
    w: usize,
    h: usize,
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    c0: [f32; 3],
    c1: [f32; 3],
    c2: [f32; 3],
    bb: Option<[f64; 4]>,
    inv_ctm: Option<[f64; 6]>,
) {
    let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
    if area.abs() < 1e-6 {
        return;
    }
    let inv_area = 1.0 / area;

    let min_x = p0.0.min(p1.0).min(p2.0);
    let max_x = p0.0.max(p1.0).max(p2.0);
    let min_y = p0.1.min(p1.1).min(p2.1);
    let max_y = p0.1.max(p1.1).max(p2.1);
    if max_x <= 0.0 || min_x >= w as f64 || max_y <= 0.0 || min_y >= h as f64 {
        return;
    }
    let x0 = (min_x.floor() as isize).clamp(0, w as isize) as usize;
    let x1 = (max_x.ceil() as isize).clamp(0, w as isize) as usize;
    let y0 = (min_y.floor() as isize).clamp(0, h as isize) as usize;
    let y1 = (max_y.ceil() as isize).clamp(0, h as isize) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    for y in y0..y1 {
        let py = y as f64 + 0.5;
        let row_off = y * w;
        for x in x0..x1 {
            let px = x as f64 + 0.5;
            let w0 = ((p1.0 - px) * (p2.1 - py) - (p2.0 - px) * (p1.1 - py)) * inv_area;
            let w1 = ((p2.0 - px) * (p0.1 - py) - (p0.0 - px) * (p2.1 - py)) * inv_area;
            let w2 = 1.0 - w0 - w1;
            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                continue;
            }
            if let (Some(bb), Some(inv)) = (bb, inv_ctm) {
                let (ux, uy) = mat_transform_point(inv, px, py);
                if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                    continue;
                }
            }
            let r = ((w0 as f32 * c0[0] + w1 as f32 * c1[0] + w2 as f32 * c2[0]) * 255.0 + 0.5)
                .clamp(0.0, 255.0) as u8;
            let g = ((w0 as f32 * c0[1] + w1 as f32 * c1[1] + w2 as f32 * c2[1]) * 255.0 + 0.5)
                .clamp(0.0, 255.0) as u8;
            let b = ((w0 as f32 * c0[2] + w1 as f32 * c1[2] + w2 as f32 * c2[2]) * 255.0 + 0.5)
                .clamp(0.0, 255.0) as u8;
            let off = (row_off + x) * 4;
            buf[off] = r;
            buf[off + 1] = g;
            buf[off + 2] = b;
            buf[off + 3] = 255;
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn rasterize_gouraud_tri_f32_strip(
    strip: &mut [u8],
    w: usize,
    sy0: usize,
    sy1: usize,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    c0: [u8; 3],
    c1: [u8; 3],
    c2: [u8; 3],
    bb: Option<[f64; 4]>,
    inv_ctm: Option<[f64; 6]>,
) {
    let min_y = p0.1.min(p1.1).min(p2.1);
    let max_y = p0.1.max(p1.1).max(p2.1);
    let eps_y = (max_y - min_y) * 2e-4 + 1e-5;
    let y0_i = ((min_y - eps_y - 0.5).ceil() as isize).max(sy0 as isize);
    let y1_i = ((max_y + eps_y - 0.5).floor() as isize + 1).min(sy1 as isize);
    if y0_i >= y1_i {
        return;
    }
    let min_x = p0.0.min(p1.0).min(p2.0);
    let max_x = p0.0.max(p1.0).max(p2.0);
    let eps_x = (max_x - min_x) * 2e-4 + 1e-5;
    let x0_i = ((min_x - eps_x - 0.5).ceil() as isize).max(0);
    let x1_i = ((max_x + eps_x - 0.5).floor() as isize + 1).min(w as isize);
    if x0_i >= x1_i {
        return;
    }

    let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
    if area.abs() < 1e-5 {
        return;
    }

    let x0 = x0_i as usize;
    let x1 = x1_i as usize;
    let y0 = y0_i as usize;
    let y1 = y1_i as usize;

    // Fast single-pixel-center path (common for dense sub-pixel lattice meshes):
    // tests inclusion without float division; only divides when the pixel is actually hit.
    if x0 + 1 == x1 && y0 + 1 == y1 {
        let px = x0 as f32 + 0.5;
        let py = y0 as f32 + 0.5;
        let e0 = (p1.0 - px) * (p2.1 - py) - (p2.0 - px) * (p1.1 - py);
        let e1 = (p2.0 - px) * (p0.1 - py) - (p0.0 - px) * (p2.1 - py);
        let e2 = area - e0 - e1;
        let thr = -1e-4 * area.abs();
        let inside = if area > 0.0 {
            e0 >= thr && e1 >= thr && e2 >= thr
        } else {
            e0 <= -thr && e1 <= -thr && e2 <= -thr
        };
        if !inside {
            return;
        }
        if let (Some(bb), Some(inv)) = (bb, inv_ctm) {
            let (ux, uy) = mat_transform_point(inv, px as f64, py as f64);
            if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                return;
            }
        }
        let inv_area = 1.0f32 / area;
        let w0 = e0 * inv_area;
        let w1 = e1 * inv_area;
        let w2 = 1.0 - w0 - w1;
        let off = ((y0 - sy0) * w + x0) * 4;
        strip[off] = (w0 * c0[0] as f32 + w1 * c1[0] as f32 + w2 * c2[0] as f32 + 0.5)
            .clamp(0.0, 255.0) as u8;
        strip[off + 1] = (w0 * c0[1] as f32 + w1 * c1[1] as f32 + w2 * c2[1] as f32 + 0.5)
            .clamp(0.0, 255.0) as u8;
        strip[off + 2] = (w0 * c0[2] as f32 + w1 * c1[2] as f32 + w2 * c2[2] as f32 + 0.5)
            .clamp(0.0, 255.0) as u8;
        strip[off + 3] = 255;
        return;
    }

    let inv_area = 1.0f32 / area;
    let c0r = c0[0] as f32;
    let c0g = c0[1] as f32;
    let c0b = c0[2] as f32;
    let c1r = c1[0] as f32;
    let c1g = c1[1] as f32;
    let c1b = c1[2] as f32;
    let c2r = c2[0] as f32;
    let c2g = c2[1] as f32;
    let c2b = c2[2] as f32;

    let dw0_dx = (p1.1 - p2.1) * inv_area;
    let dw1_dx = (p2.1 - p0.1) * inv_area;

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row_off = (y - sy0) * w;
        let px0 = x0 as f32 + 0.5;
        let mut w0 = ((p1.0 - px0) * (p2.1 - py) - (p2.0 - px0) * (p1.1 - py)) * inv_area;
        let mut w1 = ((p2.0 - px0) * (p0.1 - py) - (p0.0 - px0) * (p2.1 - py)) * inv_area;
        for x in x0..x1 {
            let w2 = 1.0 - w0 - w1;
            if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 {
                let mut ok = true;
                if let (Some(bb), Some(inv)) = (bb, inv_ctm) {
                    let (ux, uy) = mat_transform_point(inv, x as f64 + 0.5, py as f64);
                    if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                        ok = false;
                    }
                }
                if ok {
                    let off = (row_off + x) * 4;
                    strip[off] = (w0 * c0r + w1 * c1r + w2 * c2r + 0.5).clamp(0.0, 255.0) as u8;
                    strip[off + 1] = (w0 * c0g + w1 * c1g + w2 * c2g + 0.5).clamp(0.0, 255.0) as u8;
                    strip[off + 2] = (w0 * c0b + w1 * c1b + w2 * c2b + 0.5).clamp(0.0, 255.0) as u8;
                    strip[off + 3] = 255;
                }
            }
            w0 += dw0_dx;
            w1 += dw1_dx;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_lattice_mesh(
    pixmap: &mut Pixmap,
    data: &[u8],
    bp_coord: usize,
    bp_comp: usize,
    verts_per_row: usize,
    decode: &[(f64, f64)],
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
    ctm: [f64; 6],
    bbox: Option<[f64; 4]>,
    alpha: f32,
    mode: BlendMode,
    clip: Option<&ClipMask>,
) {
    if bp_coord == 0
        || verts_per_row < 2
        || verts_per_row > 100_000
        || bp_coord > 32
        || bp_comp > 32
    {
        return;
    }
    let w = pixmap.width as usize;
    let h = pixmap.height as usize;
    let Some(mut mesh_pix) = Pixmap::new_transparent(pixmap.width, pixmap.height) else {
        return;
    };
    let bb = bbox.map(|b| [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])]);
    let inv_ctm = if bb.is_some() {
        match mat_invert(ctm) {
            Some(inv) => Some(inv),
            None => return,
        }
    } else {
        None
    };

    let n_comp = if func.is_some() { 1 } else { cs.n_components() };
    let (x0, x1) = decode.first().copied().unwrap_or((0.0, 1.0));
    let (y0, y1) = decode.get(1).copied().unwrap_or((0.0, 1.0));
    const MAX_LATTICE_VERTS: usize = 20_000_000;

    let fast_u16_rgb8 = bp_coord == 16
        && bp_comp == 8
        && matches!(cs, ColorSpace::DeviceRGB)
        && func.is_none();

    if fast_u16_rgb8 {
        let row_bytes = verts_per_row * 7;
        let max_rows = (MAX_LATTICE_VERTS / verts_per_row).max(2);
        let n_rows = (data.len() / row_bytes).min(max_rows);
        if n_rows < 2 {
            return;
        }
        let sx = (x1 - x0) / 65535.0;
        let sy = (y1 - y0) / 65535.0;
        let (r0, r1) = decode.get(2).copied().unwrap_or((0.0, 1.0));
        let (g0, g1) = decode.get(3).copied().unwrap_or((0.0, 1.0));
        let (b0, b1) = decode.get(4).copied().unwrap_or((0.0, 1.0));
        let default_rgb_decode = r0 == 0.0 && r1 == 1.0 && g0 == 0.0 && g1 == 1.0 && b0 == 0.0 && b1 == 1.0;
        let sr = (r1 - r0) as f32;
        let sg = (g1 - g0) as f32;
        let sb = (b1 - b0) as f32;
        let r0_255 = (r0 * 255.0) as f32;
        let g0_255 = (g0 * 255.0) as f32;
        let b0_255 = (b0 * 255.0) as f32;

        // Decode all rows in parallel into compact device-space vertices + 32-vertex block Y bounds.
        #[derive(Clone, Copy)]
        struct LVert {
            x: f32,
            y: f32,
            c: [u8; 3],
        }
        const BLOCK_W: usize = 32;
        let n_blocks = (verts_per_row.saturating_sub(1) + BLOCK_W - 1) / BLOCK_W;
        let mut verts: Vec<LVert> = vec![
            LVert {
                x: 0.0,
                y: 0.0,
                c: [0, 0, 0]
            };
            n_rows * verts_per_row
        ];
        let mut block_bounds: Vec<(f32, f32)> =
            vec![(f32::INFINITY, f32::NEG_INFINITY); n_rows * n_blocks];

        verts
            .par_chunks_mut(verts_per_row)
            .zip(block_bounds.par_chunks_mut(n_blocks))
            .enumerate()
            .for_each(|(ri, (vrow, bbounds))| {
                let slice = &data[ri * row_bytes..(ri + 1) * row_bytes];
                for (dst, ch) in vrow.iter_mut().zip(slice.chunks_exact(7)) {
                    let ux = x0 + u16::from_be_bytes([ch[0], ch[1]]) as f64 * sx;
                    let uy = y0 + u16::from_be_bytes([ch[2], ch[3]]) as f64 * sy;
                    let (px, py) = mat_transform_point(ctm, ux, uy);
                    let col = if default_rgb_decode {
                        [ch[4], ch[5], ch[6]]
                    } else {
                        [
                            (r0_255 + ch[4] as f32 * sr + 0.5).clamp(0.0, 255.0) as u8,
                            (g0_255 + ch[5] as f32 * sg + 0.5).clamp(0.0, 255.0) as u8,
                            (b0_255 + ch[6] as f32 * sb + 0.5).clamp(0.0, 255.0) as u8,
                        ]
                    };
                    *dst = LVert {
                        x: px as f32,
                        y: py as f32,
                        c: col,
                    };
                }
                for (bi, slot) in bbounds.iter_mut().enumerate() {
                    let c0 = bi * BLOCK_W;
                    let c1 = (c0 + BLOCK_W + 1).min(verts_per_row);
                    let mut min_y = f32::INFINITY;
                    let mut max_y = f32::NEG_INFINITY;
                    for v in &vrow[c0..c1] {
                        min_y = min_y.min(v.y);
                        max_y = max_y.max(v.y);
                    }
                    *slot = (min_y, max_y);
                }
            });

        // Parallel horizontal-strip rasterization in exact painter's order (zero locks!):
        // each strip skips >95% of blocks via O(1) 32-vertex block Y-range culling.
        let strip_h = ((h + 15) / 16).max(16);
        let verts_ref = &verts;
        let bbounds_ref = &block_bounds;
        mesh_pix
            .data
            .par_chunks_mut(w * 4 * strip_h)
            .enumerate()
            .for_each(|(si, strip)| {
                let sy0 = si * strip_h;
                let sh = strip.len() / (w * 4);
                let sy1 = sy0 + sh;
                let sy0_f = sy0 as f32;
                let sy1_f = sy1 as f32;
                for j in 0..n_rows - 1 {
                    let bb0 = &bbounds_ref[j * n_blocks..(j + 1) * n_blocks];
                    let bb1 = &bbounds_ref[(j + 1) * n_blocks..(j + 2) * n_blocks];
                    let prev_r = &verts_ref[j * verts_per_row..(j + 1) * verts_per_row];
                    let cur_r = &verts_ref[(j + 1) * verts_per_row..(j + 2) * verts_per_row];
                    for bi in 0..n_blocks {
                        let (r0_min, r0_max) = bb0[bi];
                        let (r1_min, r1_max) = bb1[bi];
                        if r0_max.max(r1_max) <= sy0_f || r0_min.min(r1_min) >= sy1_f {
                            continue;
                        }
                        let c0 = bi * BLOCK_W;
                        let c1 = (c0 + BLOCK_W).min(verts_per_row - 1);
                        for i in c0..c1 {
                            let a = prev_r[i];
                            let b = prev_r[i + 1];
                            let c = cur_r[i];
                            let d = cur_r[i + 1];
                            let q_min_y = a.y.min(b.y).min(c.y).min(d.y);
                            let q_max_y = a.y.max(b.y).max(c.y).max(d.y);
                            if q_max_y < sy0_f + 0.49
                                || q_min_y > sy1_f - 0.49
                                || (q_min_y - 0.502).ceil() > (q_max_y - 0.498).floor()
                            {
                                continue;
                            }
                            let q_min_x = a.x.min(b.x).min(c.x).min(d.x);
                            let q_max_x = a.x.max(b.x).max(c.x).max(d.x);
                            if (q_min_x - 0.502).ceil() > (q_max_x - 0.498).floor() {
                                continue;
                            }
                            rasterize_gouraud_tri_f32_strip(
                                strip, w, sy0, sy1, (a.x, a.y), (b.x, b.y), (c.x, c.y), a.c, b.c, c.c, bb, inv_ctm,
                            );
                            rasterize_gouraud_tri_f32_strip(
                                strip, w, sy0, sy1, (b.x, b.y), (d.x, d.y), (c.x, c.y), b.c, d.c, c.c, bb, inv_ctm,
                            );
                        }
                    }
                }
            });
    } else {
        let mut prev_row: Vec<((f64, f64), [f32; 3])> = Vec::with_capacity(verts_per_row);
        let mut cur_row: Vec<((f64, f64), [f32; 3])> = Vec::with_capacity(verts_per_row);
        let mut total_verts = 0usize;
        let mut r = MeshBitReader::new(data);
        while total_verts < MAX_LATTICE_VERTS {
            cur_row.clear();
            let mut complete = true;
            for _ in 0..verts_per_row {
                let (Some(rx), Some(ry)) = (r.read_bits(bp_coord), r.read_bits(bp_coord)) else {
                    complete = false;
                    break;
                };
                let Some(c) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) else {
                    complete = false;
                    break;
                };
                let ux = decode_val(rx, bp_coord, x0, x1);
                let uy = decode_val(ry, bp_coord, y0, y1);
                cur_row.push((mat_transform_point(ctm, ux, uy), c));
            }
            if !complete {
                break;
            }
            total_verts += verts_per_row;
            if !prev_row.is_empty() {
                for i in 0..verts_per_row - 1 {
                    let (pa, ca) = prev_row[i];
                    let (pb, cb) = prev_row[i + 1];
                    let (pc, cc) = cur_row[i];
                    let (pd, cd) = cur_row[i + 1];
                    rasterize_gouraud_tri_opaque(&mut mesh_pix.data, w, h, pa, pb, pc, ca, cb, cc, bb, inv_ctm);
                    rasterize_gouraud_tri_opaque(&mut mesh_pix.data, w, h, pb, pd, pc, cb, cd, cc, bb, inv_ctm);
                }
            }
            std::mem::swap(&mut prev_row, &mut cur_row);
        }
    }

    pixmap.composite_over(&mesh_pix, alpha, mode, clip);
}

fn render_mesh(
    pixmap: &mut Pixmap,
    triangles: &[MeshTriangle],
    ctm: [f64; 6],
    bbox: Option<[f64; 4]>,
    alpha: f32,
    mode: BlendMode,
    clip: Option<&ClipMask>,
) {
    let w = pixmap.width as usize;
    let h = pixmap.height as usize;
    let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref_all());
    let bb = bbox.map(|b| [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])]);
    let inv_ctm = if bb.is_some() {
        match mat_invert(ctm) {
            Some(inv) => Some(inv),
            None => return,
        }
    } else {
        None
    };

    for tri in triangles {
        let p0 = mat_transform_point(ctm, tri.p[0].0, tri.p[0].1);
        let p1 = mat_transform_point(ctm, tri.p[1].0, tri.p[1].1);
        let p2 = mat_transform_point(ctm, tri.p[2].0, tri.p[2].1);

        let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
        if area.abs() < 1e-6 {
            continue;
        }
        let inv_area = 1.0 / area;

        let x0 = (p0.0.min(p1.0).min(p2.0).floor() as isize).clamp(0, w as isize) as usize;
        let x1 = (p0.0.max(p1.0).max(p2.0).ceil() as isize).clamp(0, w as isize) as usize;
        let y0 = (p0.1.min(p1.1).min(p2.1).floor() as isize).clamp(0, h as isize) as usize;
        let y1 = (p0.1.max(p1.1).max(p2.1).ceil() as isize).clamp(0, h as isize) as usize;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        for y in y0..y1 {
            let py = y as f64 + 0.5;
            let row_off = y * w;
            for x in x0..x1 {
                let px = x as f64 + 0.5;
                let w0 = ((p1.0 - px) * (p2.1 - py) - (p2.0 - px) * (p1.1 - py)) * inv_area;
                let w1 = ((p2.0 - px) * (p0.1 - py) - (p0.0 - px) * (p2.1 - py)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                if let (Some(bb), Some(inv)) = (bb, inv_ctm) {
                    let (ux, uy) = mat_transform_point(inv, px, py);
                    if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                        continue;
                    }
                }
                let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                if ca <= 0.0005 {
                    continue;
                }
                let rgb = [
                    (w0 as f32 * tri.c[0][0] + w1 as f32 * tri.c[1][0] + w2 as f32 * tri.c[2][0])
                        .clamp(0.0, 1.0),
                    (w0 as f32 * tri.c[0][1] + w1 as f32 * tri.c[1][1] + w2 as f32 * tri.c[2][1])
                        .clamp(0.0, 1.0),
                    (w0 as f32 * tri.c[0][2] + w1 as f32 * tri.c[1][2] + w2 as f32 * tri.c[2][2])
                        .clamp(0.0, 1.0),
                ];
                let off = (row_off + x) * 4;
                let bd = [
                    pixmap.data[off] as f32 / 255.0,
                    pixmap.data[off + 1] as f32 / 255.0,
                    pixmap.data[off + 2] as f32 / 255.0,
                    pixmap.data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, rgb, alpha * ca, mode);
                pixmap.data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_parametric_mesh(
    pixmap: &mut Pixmap,
    triangles: &[ParametricTriangle],
    n_comp: usize,
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
    ctm: [f64; 6],
    bbox: Option<[f64; 4]>,
    alpha: f32,
    mode: BlendMode,
    clip: Option<&ClipMask>,
) {
    let w = pixmap.width as usize;
    let h = pixmap.height as usize;
    let clip_ref = clip.map_or(ClipRef::None, |c| c.clip_ref_all());
    let bb = bbox.map(|b| [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])]);
    let inv_ctm = if bb.is_some() {
        match mat_invert(ctm) {
            Some(inv) => Some(inv),
            None => return,
        }
    } else {
        None
    };

    for tri in triangles {
        let p0 = mat_transform_point(ctm, tri.p[0].0, tri.p[0].1);
        let p1 = mat_transform_point(ctm, tri.p[1].0, tri.p[1].1);
        let p2 = mat_transform_point(ctm, tri.p[2].0, tri.p[2].1);

        let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1);
        if area.abs() < 1e-6 {
            continue;
        }
        let inv_area = 1.0 / area;

        let x0 = (p0.0.min(p1.0).min(p2.0).floor() as isize).clamp(0, w as isize) as usize;
        let x1 = (p0.0.max(p1.0).max(p2.0).ceil() as isize).clamp(0, w as isize) as usize;
        let y0 = (p0.1.min(p1.1).min(p2.1).floor() as isize).clamp(0, h as isize) as usize;
        let y1 = (p0.1.max(p1.1).max(p2.1).ceil() as isize).clamp(0, h as isize) as usize;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        let nc = n_comp.min(4);
        for y in y0..y1 {
            let py = y as f64 + 0.5;
            let row_off = y * w;
            for x in x0..x1 {
                let px = x as f64 + 0.5;
                let w0 = ((p1.0 - px) * (p2.1 - py) - (p2.0 - px) * (p1.1 - py)) * inv_area;
                let w1 = ((p2.0 - px) * (p0.1 - py) - (p0.0 - px) * (p2.1 - py)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                if let (Some(bb), Some(inv)) = (bb, inv_ctm) {
                    let (ux, uy) = mat_transform_point(inv, px, py);
                    if ux < bb[0] || ux > bb[2] || uy < bb[1] || uy > bb[3] {
                        continue;
                    }
                }
                let ca = clip_ref.at(row_off, x, y) as f32 / 255.0;
                if ca <= 0.0005 {
                    continue;
                }
                let mut comps = [0.0f64; 4];
                for k in 0..nc {
                    comps[k] = w0 * tri.c[0][k] + w1 * tri.c[1][k] + w2 * tri.c[2][k];
                }
                let rgb = if let Some(f) = func {
                    if let Ok(out) = f.eval(&comps[..nc]) {
                        cs.to_rgb(&out)
                    } else {
                        [0.0, 0.0, 0.0]
                    }
                } else {
                    cs.to_rgb(&comps[..nc])
                };
                let off = (row_off + x) * 4;
                let bd = [
                    pixmap.data[off] as f32 / 255.0,
                    pixmap.data[off + 1] as f32 / 255.0,
                    pixmap.data[off + 2] as f32 / 255.0,
                    pixmap.data[off + 3] as f32 / 255.0,
                ];
                let out = blend_pixel(bd, rgb, alpha * ca, mode);
                pixmap.data[off] = (out[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 1] = (out[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 2] = (out[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                pixmap.data[off + 3] = (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

pub fn parse_type4_mesh_parametric(
    data: &[u8],
    bp_coord: usize,
    bp_comp: usize,
    bp_flag: usize,
    decode: &[(f64, f64)],
    n_comp: usize,
    max_tris: usize,
) -> Vec<ParametricTriangle> {
    if bp_coord == 0 || bp_flag == 0 || bp_coord > 32 || bp_comp > 32 || bp_flag > 8 {
        return Vec::new();
    }
    let nc = n_comp.min(4);
    let (x0, x1) = decode.first().copied().unwrap_or((0.0, 1.0));
    let (y0, y1) = decode.get(1).copied().unwrap_or((0.0, 1.0));
    let mut r = MeshBitReader::new(data);
    let mut tris = Vec::new();
    let mut prev: Vec<((f64, f64), [f64; 4])> = Vec::with_capacity(3);
    let read_comps = |r: &mut MeshBitReader<'_>| -> Option<[f64; 4]> {
        let mut c = [0.0f64; 4];
        for i in 0..nc {
            let raw = r.read_bits(bp_comp)?;
            let (d0, d1) = decode.get(2 + i).copied().unwrap_or((0.0, 1.0));
            c[i] = decode_val(raw, bp_comp, d0, d1);
        }
        Some(c)
    };
    while tris.len() < max_tris {
        let Some(flag) = r.read_bits(bp_flag).map(|f| f & 3) else { break };
        let Some(rx) = r.read_bits(bp_coord) else { break };
        let Some(ry) = r.read_bits(bp_coord) else { break };
        let Some(c) = read_comps(&mut r) else { break };
        r.align_byte();
        let v = ((decode_val(rx, bp_coord, x0, x1), decode_val(ry, bp_coord, y0, y1)), c);
        match flag {
            0 => {
                let Some(_f2) = r.read_bits(bp_flag) else { break };
                let Some(rx2) = r.read_bits(bp_coord) else { break };
                let Some(ry2) = r.read_bits(bp_coord) else { break };
                let Some(c2) = read_comps(&mut r) else { break };
                r.align_byte();
                let v2 = ((decode_val(rx2, bp_coord, x0, x1), decode_val(ry2, bp_coord, y0, y1)), c2);
                let Some(_f3) = r.read_bits(bp_flag) else { break };
                let Some(rx3) = r.read_bits(bp_coord) else { break };
                let Some(ry3) = r.read_bits(bp_coord) else { break };
                let Some(c3) = read_comps(&mut r) else { break };
                r.align_byte();
                let v3 = ((decode_val(rx3, bp_coord, x0, x1), decode_val(ry3, bp_coord, y0, y1)), c3);
                tris.push(ParametricTriangle {
                    p: [v.0, v2.0, v3.0],
                    c: [v.1, v2.1, v3.1],
                });
                prev.clear();
                prev.push(v);
                prev.push(v2);
                prev.push(v3);
            }
            1 if prev.len() >= 3 => {
                let va = prev[1];
                let vb = prev[2];
                tris.push(ParametricTriangle {
                    p: [va.0, vb.0, v.0],
                    c: [va.1, vb.1, v.1],
                });
                prev[0] = va;
                prev[1] = vb;
                prev[2] = v;
            }
            2 if prev.len() >= 3 => {
                let va = prev[0];
                let vb = prev[2];
                tris.push(ParametricTriangle {
                    p: [va.0, vb.0, v.0],
                    c: [va.1, vb.1, v.1],
                });
                prev[0] = va;
                prev[1] = vb;
                prev[2] = v;
            }
            _ => break,
        }
    }
    tris
}

struct MeshBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> MeshBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bits(&mut self, n: usize) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 || self.bit_pos + n > self.data.len() * 8 {
            return None;
        }
        let mut val = 0u64;
        let mut left = n;
        while left > 0 {
            let byte = self.data[self.bit_pos / 8];
            let off = self.bit_pos % 8;
            let take = (8 - off).min(left);
            let bits = (byte >> (8 - off - take)) & (0xFFu8 >> (8 - take));
            val = (val << take) | bits as u64;
            self.bit_pos += take;
            left -= take;
        }
        Some(val)
    }

    fn align_byte(&mut self) {
        let r = self.bit_pos % 8;
        if r != 0 {
            self.bit_pos += 8 - r;
        }
    }
}

fn decode_val(raw: u64, bits: usize, lo: f64, hi: f64) -> f64 {
    if bits == 0 {
        return lo;
    }
    let max_v = if bits >= 64 {
        u64::MAX as f64
    } else {
        ((1u64 << bits) - 1) as f64
    };
    lo + (raw as f64 / max_v) * (hi - lo)
}

#[derive(Clone)]
struct Vertex {
    p: (f64, f64),
    c: [f32; 3],
}

fn read_vertex_color(
    r: &mut MeshBitReader<'_>,
    bpc: usize,
    decode: &[(f64, f64)],
    n_comp: usize,
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
) -> Option<[f32; 3]> {
    let mut buf = [0.0f64; 8];
    let mut heap = Vec::new();
    if n_comp > buf.len() {
        heap.resize(n_comp, 0.0);
    }
    let comps: &mut [f64] = if n_comp > buf.len() { &mut heap } else { &mut buf[..n_comp] };
    for (i, slot) in comps.iter_mut().enumerate() {
        let raw = r.read_bits(bpc)?;
        let (d0, d1) = decode.get(2 + i).copied().unwrap_or((0.0, 1.0));
        *slot = decode_val(raw, bpc, d0, d1);
    }
    let comps = &*comps;
    if let Some(f) = func {
        let out = f.eval(comps).ok()?;
        Some(cs.to_rgb(&out))
    } else {
        Some(cs.to_rgb(comps))
    }
}

/// Parse ShadingType 4 (Free-form Gouraud-shaded triangle mesh).
pub fn parse_type4_mesh(
    data: &[u8],
    bp_coord: usize,
    bp_comp: usize,
    bp_flag: usize,
    decode: &[(f64, f64)],
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
    max_tris: usize,
) -> Vec<MeshTriangle> {
    if bp_coord == 0 || bp_flag == 0 || bp_coord > 32 || bp_comp > 32 || bp_flag > 8 {
        return Vec::new();
    }
    let n_comp = if func.is_some() { 1 } else { cs.n_components() };
    let (x0, x1) = decode.first().copied().unwrap_or((0.0, 1.0));
    let (y0, y1) = decode.get(1).copied().unwrap_or((0.0, 1.0));
    let mut r = MeshBitReader::new(data);
    let mut tris = Vec::new();
    let mut prev: Vec<Vertex> = Vec::with_capacity(3);

    while tris.len() < max_tris {
        // Only the low 2 bits of an edge flag are significant (ISO 32000 Tables 82 and 84).
        let Some(flag) = r.read_bits(bp_flag).map(|f| f & 3) else {
            break;
        };
        let Some(rx) = r.read_bits(bp_coord) else {
            break;
        };
        let Some(ry) = r.read_bits(bp_coord) else {
            break;
        };
        let Some(c) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) else {
            break;
        };
        r.align_byte();
        let v = Vertex {
            p: (decode_val(rx, bp_coord, x0, x1), decode_val(ry, bp_coord, y0, y1)),
            c,
        };
        match flag {
            0 => {
                // ISO 32000 §8.7.4.5.5: each vertex in a Type 4 mesh starts on a byte boundary
                // and each of the 2 following vertices in a flag=0 triangle has its own flag bits.
                let Some(_f2) = r.read_bits(bp_flag) else { break };
                let Some(rx2) = r.read_bits(bp_coord) else { break };
                let Some(ry2) = r.read_bits(bp_coord) else { break };
                let Some(c2) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) else { break };
                r.align_byte();
                let v2 = Vertex {
                    p: (decode_val(rx2, bp_coord, x0, x1), decode_val(ry2, bp_coord, y0, y1)),
                    c: c2,
                };
                let Some(_f3) = r.read_bits(bp_flag) else { break };
                let Some(rx3) = r.read_bits(bp_coord) else { break };
                let Some(ry3) = r.read_bits(bp_coord) else { break };
                let Some(c3) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) else { break };
                r.align_byte();
                let v3 = Vertex {
                    p: (decode_val(rx3, bp_coord, x0, x1), decode_val(ry3, bp_coord, y0, y1)),
                    c: c3,
                };
                tris.push(MeshTriangle {
                    p: [v.p, v2.p, v3.p],
                    c: [v.c, v2.c, v3.c],
                });
                prev.clear();
                prev.push(v);
                prev.push(v2);
                prev.push(v3);
            }
            1 if prev.len() >= 3 => {
                let va = prev[1].clone();
                let vb = prev[2].clone();
                tris.push(MeshTriangle {
                    p: [va.p, vb.p, v.p],
                    c: [va.c, vb.c, v.c],
                });
                prev[0] = va;
                prev[1] = vb;
                prev[2] = v;
            }
            2 if prev.len() >= 3 => {
                let va = prev[0].clone();
                let vb = prev[2].clone();
                tris.push(MeshTriangle {
                    p: [va.p, vb.p, v.p],
                    c: [va.c, vb.c, v.c],
                });
                prev[0] = va;
                prev[1] = vb;
                prev[2] = v;
            }
            _ => break,
        }
    }
    tris
}

/// Parse ShadingType 5 (Lattice-form Gouraud-shaded triangle mesh).
pub fn parse_type5_mesh(
    data: &[u8],
    bp_coord: usize,
    bp_comp: usize,
    verts_per_row: usize,
    decode: &[(f64, f64)],
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
    max_tris: usize,
) -> Vec<MeshTriangle> {
    if bp_coord == 0 || verts_per_row < 2 || verts_per_row > 100_000 || bp_coord > 32 || bp_comp > 32 {
        return Vec::new();
    }
    let n_comp = if func.is_some() { 1 } else { cs.n_components() };
    let (x0, x1) = decode.first().copied().unwrap_or((0.0, 1.0));
    let (y0, y1) = decode.get(1).copied().unwrap_or((0.0, 1.0));
    let mut r = MeshBitReader::new(data);
    let mut rows: Vec<Vec<Vertex>> = Vec::new();
    let max_verts = max_tris.saturating_add(verts_per_row * 2);
    let mut count = 0usize;

    while count < max_verts {
        let mut row = Vec::with_capacity(verts_per_row);
        let mut complete = true;
        for _ in 0..verts_per_row {
            let (Some(rx), Some(ry)) = (r.read_bits(bp_coord), r.read_bits(bp_coord)) else {
                complete = false;
                break;
            };
            let Some(c) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) else {
                complete = false;
                break;
            };
            row.push(Vertex {
                p: (decode_val(rx, bp_coord, x0, x1), decode_val(ry, bp_coord, y0, y1)),
                c,
            });
            count += 1;
        }
        if !complete {
            break;
        }
        rows.push(row);
    }

    let mut tris = Vec::new();
    for j in 0..rows.len().saturating_sub(1) {
        for i in 0..verts_per_row - 1 {
            if tris.len() >= max_tris {
                return tris;
            }
            let a = &rows[j][i];
            let b = &rows[j][i + 1];
            let c = &rows[j + 1][i];
            let d = &rows[j + 1][i + 1];
            tris.push(MeshTriangle {
                p: [a.p, b.p, c.p],
                c: [a.c, b.c, c.c],
            });
            tris.push(MeshTriangle {
                p: [b.p, d.p, c.p],
                c: [b.c, d.c, c.c],
            });
        }
    }
    tris
}

/// Parse ShadingType 6 (Coons patch mesh) and ShadingType 7 (Tensor-product patch mesh)
/// by subdividing each patch into a fine Gouraud grid.
pub fn parse_patch_mesh(
    data: &[u8],
    is_tensor: bool,
    bp_coord: usize,
    bp_comp: usize,
    bp_flag: usize,
    decode: &[(f64, f64)],
    cs: &ColorSpace,
    func: Option<&PdfFunction>,
    max_tris: usize,
) -> Vec<MeshTriangle> {
    if bp_coord == 0 || bp_flag == 0 || bp_coord > 32 || bp_comp > 32 || bp_flag > 8 {
        return Vec::new();
    }
    let n_comp = if func.is_some() { 1 } else { cs.n_components() };
    let (x0, x1) = decode.first().copied().unwrap_or((0.0, 1.0));
    let (y0, y1) = decode.get(1).copied().unwrap_or((0.0, 1.0));
    let mut r = MeshBitReader::new(data);
    let mut tris = Vec::new();
    let mut last_pts: Option<[(f64, f64); 16]> = None;
    let mut last_cols: Option<[[f32; 3]; 4]> = None;

    let read_pt = |r: &mut MeshBitReader<'_>| -> Option<(f64, f64)> {
        let rx = r.read_bits(bp_coord)?;
        let ry = r.read_bits(bp_coord)?;
        Some((decode_val(rx, bp_coord, x0, x1), decode_val(ry, bp_coord, y0, y1)))
    };

    while tris.len() < max_tris {
        // Only the low 2 bits of an edge flag are significant (ISO 32000 Tables 82 and 84).
        let Some(flag) = r.read_bits(bp_flag).map(|f| f & 3) else {
            break;
        };
        let (pts, cols) = if flag == 0 {
            let n_pts = if is_tensor { 16 } else { 12 };
            let mut p = [(0.0, 0.0); 16];
            let mut ok = true;
            for slot in &mut p[..n_pts] {
                if let Some(pt) = read_pt(&mut r) {
                    *slot = pt;
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            let mut c = [[0.0f32; 3]; 4];
            for slot in &mut c {
                if let Some(col) = read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func) {
                    *slot = col;
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            if !is_tensor {
                // Convert Coons 12 control points to bilinear-blended 16 tensor points.
                p = coons_to_tensor(&p);
            } else {
                // ISO 32000 §8.7.4.5.8: Type 7 stores the 12 boundary points in Coons order,
                // followed by the 4 interior control points (p11, p12, p22, p21).
                let raw = p;
                p[0] = raw[0];
                p[1] = raw[1];
                p[2] = raw[2];
                p[3] = raw[3];
                p[7] = raw[4];
                p[11] = raw[5];
                p[15] = raw[6];
                p[14] = raw[7];
                p[13] = raw[8];
                p[12] = raw[9];
                p[8] = raw[10];
                p[4] = raw[11];
                p[5] = raw[12];
                p[6] = raw[13];
                p[10] = raw[14];
                p[9] = raw[15];
            }
            (p, c)
        } else if let (Some(lp), Some(lc)) = (last_pts, last_cols) {
            // Read continuation edge points & 2 new colors.
            let n_new_pts = if is_tensor { 12 } else { 8 };
            let mut np = [(0.0, 0.0); 12];
            let mut ok = true;
            for slot in &mut np[..n_new_pts] {
                if let Some(pt) = read_pt(&mut r) {
                    *slot = pt;
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            let (Some(c2), Some(c3)) = (
                read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func),
                read_vertex_color(&mut r, bp_comp, decode, n_comp, cs, func),
            ) else {
                break;
            };
            let mut p = [(0.0, 0.0); 16];
            let mut c = [[0.0f32; 3]; 4];
            // Simplified continuation sharing edge based on flag (1, 2, 3)
            match flag {
                1 => {
                    p[0] = lp[3];
                    p[1] = lp[7];
                    p[2] = lp[11];
                    p[3] = lp[15];
                    c[0] = lc[1];
                    c[1] = lc[2];
                }
                2 => {
                    p[0] = lp[15];
                    p[1] = lp[14];
                    p[2] = lp[13];
                    p[3] = lp[12];
                    c[0] = lc[2];
                    c[1] = lc[3];
                }
                _ => {
                    p[0] = lp[12];
                    p[1] = lp[8];
                    p[2] = lp[4];
                    p[3] = lp[0];
                    c[0] = lc[3];
                    c[1] = lc[0];
                }
            }
            c[2] = c2;
            c[3] = c3;
            if is_tensor {
                // ISO 32000 §8.7.4.5.8: continuation patches provide the remaining 8 boundary
                // points in Coons order followed by the 4 interior control points (p11, p12, p22, p21).
                p[7] = np[0];
                p[11] = np[1];
                p[15] = np[2];
                p[14] = np[3];
                p[13] = np[4];
                p[12] = np[5];
                p[8] = np[6];
                p[4] = np[7];
                p[5] = np[8];
                p[6] = np[9];
                p[10] = np[10];
                p[9] = np[11];
            } else {
                let mut raw12 = [(0.0, 0.0); 16];
                raw12[0..4].copy_from_slice(&p[0..4]);
                raw12[4..12].copy_from_slice(&np[..8]);
                p = coons_to_tensor(&raw12);
            }
            (p, c)
        } else {
            break;
        };

        last_pts = Some(pts);
        last_cols = Some(cols);
        let steps = adaptive_patch_steps(&pts);
        tessellate_bicubic(&pts, &cols, steps, &mut tris, max_tris);
        r.align_byte();
    }

    tris
}

/// Choose exact minimal subdivision for a bicubic tensor patch: flat bilinear patches
/// use `steps = 1` (2 exact triangles instead of 72), gentle curves use `3`, curved patches `6`.
fn adaptive_patch_steps(pts: &[(f64, f64); 16]) -> usize {
    let p00 = pts[0];
    let p03 = pts[3];
    let p30 = pts[12];
    let p33 = pts[15];
    let diag = (p33.0 - p00.0)
        .hypot(p33.1 - p00.1)
        .max((p30.0 - p03.0).hypot(p30.1 - p03.1));
    if diag < 1e-9 {
        return 1;
    }
    let mut max_dev = 0.0f64;
    for i in 0..4 {
        let u = i as f64 / 3.0;
        let iu = 1.0 - u;
        for j in 0..4 {
            let v = j as f64 / 3.0;
            let iv = 1.0 - v;
            let bx = iu * (iv * p00.0 + v * p03.0) + u * (iv * p30.0 + v * p33.0);
            let by = iu * (iv * p00.1 + v * p03.1) + u * (iv * p30.1 + v * p33.1);
            let p = pts[i * 4 + j];
            let d = (p.0 - bx).hypot(p.1 - by);
            if d > max_dev {
                max_dev = d;
            }
        }
    }
    if max_dev <= diag * 1e-3 {
        1
    } else if max_dev <= diag * 2e-2 {
        3
    } else {
        6
    }
}

fn coons_to_tensor(c: &[(f64, f64); 16]) -> [(f64, f64); 16] {
    // PDF Coons control point ordering:
    // bottom: c[0], c[11], c[10], c[9]  | left: c[0], c[1], c[2], c[3]
    // top:    c[3], c[4], c[5], c[6]    | right: c[9], c[8], c[7], c[6]
    let mut p = [(0.0, 0.0); 16];
    p[0] = c[0];
    p[1] = c[1];
    p[2] = c[2];
    p[3] = c[3];
    p[7] = c[4];
    p[11] = c[5];
    p[15] = c[6];
    p[14] = c[7];
    p[13] = c[8];
    p[12] = c[9];
    p[8] = c[10];
    p[4] = c[11];
    // Interior points via standard Coons bilinear formula (ISO 32000 §8.7.4.5.7)
    let base = p;
    let interp = |i: usize, j: usize| -> (f64, f64) {
        let u = i as f64 / 3.0;
        let v = j as f64 / 3.0;
        let c00 = base[0];
        let c03 = base[3];
        let c30 = base[12];
        let c33 = base[15];
        let sx = (1.0 - v) * base[i * 4].0 + v * base[i * 4 + 3].0;
        let sy = (1.0 - v) * base[i * 4].1 + v * base[i * 4 + 3].1;
        let tx = (1.0 - u) * base[j].0 + u * base[12 + j].0;
        let ty = (1.0 - u) * base[j].1 + u * base[12 + j].1;
        let bx = (1.0 - u) * (1.0 - v) * c00.0
            + (1.0 - u) * v * c03.0
            + u * (1.0 - v) * c30.0
            + u * v * c33.0;
        let by = (1.0 - u) * (1.0 - v) * c00.1
            + (1.0 - u) * v * c03.1
            + u * (1.0 - v) * c30.1
            + u * v * c33.1;
        (sx + tx - bx, sy + ty - by)
    };
    p[5] = interp(1, 1);
    p[6] = interp(1, 2);
    p[9] = interp(2, 1);
    p[10] = interp(2, 2);
    p
}

fn bernstein3(t: f64) -> [f64; 4] {
    let it = 1.0 - t;
    [it * it * it, 3.0 * t * it * it, 3.0 * t * t * it, t * t * t]
}

fn eval_tensor_patch(pts: &[(f64, f64); 16], u: f64, v: f64) -> (f64, f64) {
    let bu = bernstein3(u);
    let bv = bernstein3(v);
    let mut x = 0.0;
    let mut y = 0.0;
    for i in 0..4 {
        for j in 0..4 {
            let w = bu[i] * bv[j];
            let pt = pts[i * 4 + j];
            x += w * pt.0;
            y += w * pt.1;
        }
    }
    (x, y)
}

fn eval_patch_color(cols: &[[f32; 3]; 4], u: f64, v: f64) -> [f32; 3] {
    // Corner colors: c0=(0,0), c1=(0,1), c2=(1,1), c3=(1,0)
    let w0 = ((1.0 - u) * (1.0 - v)) as f32;
    let w1 = ((1.0 - u) * v) as f32;
    let w2 = (u * v) as f32;
    let w3 = (u * (1.0 - v)) as f32;
    [
        w0 * cols[0][0] + w1 * cols[1][0] + w2 * cols[2][0] + w3 * cols[3][0],
        w0 * cols[0][1] + w1 * cols[1][1] + w2 * cols[2][1] + w3 * cols[3][1],
        w0 * cols[0][2] + w1 * cols[1][2] + w2 * cols[2][2] + w3 * cols[3][2],
    ]
}

fn tessellate_bicubic(
    pts: &[(f64, f64); 16],
    cols: &[[f32; 3]; 4],
    steps: usize,
    out: &mut Vec<MeshTriangle>,
    max_tris: usize,
) {
    let inv = 1.0 / steps as f64;
    for i in 0..steps {
        let u0 = i as f64 * inv;
        let u1 = (i + 1) as f64 * inv;
        for j in 0..steps {
            if out.len() >= max_tris {
                return;
            }
            let v0 = j as f64 * inv;
            let v1 = (j + 1) as f64 * inv;
            let p00 = eval_tensor_patch(pts, u0, v0);
            let p10 = eval_tensor_patch(pts, u1, v0);
            let p01 = eval_tensor_patch(pts, u0, v1);
            let p11 = eval_tensor_patch(pts, u1, v1);
            let c00 = eval_patch_color(cols, u0, v0);
            let c10 = eval_patch_color(cols, u1, v0);
            let c01 = eval_patch_color(cols, u0, v1);
            let c11 = eval_patch_color(cols, u1, v1);
            out.push(MeshTriangle {
                p: [p00, p10, p01],
                c: [c00, c10, c01],
            });
            out.push(MeshTriangle {
                p: [p10, p11, p01],
                c: [c10, c11, c01],
            });
        }
    }
}

/// `(num, den)` with `num / den == v` exactly (as rounded doubles) and `den` small, when `v` is
/// such a ratio (device pixels per point are usually one: 992 px over a 1000 pt page).
fn small_ratio(v: f64) -> Option<(f64, f64)> {
    if !(v.is_finite() && v > 0.0) {
        return None;
    }
    for den in 1..=4096u32 {
        let den = den as f64;
        let num = (v * den).round();
        if num >= 1.0 && num <= 1e6 && num / den == v {
            return Some((num, den));
        }
    }
    None
}

/// Maps device points back through a matrix with as few roundings as the matrix allows.
#[derive(Clone, Copy)]
enum PointInverse {
    /// `u = p / a − e / a` per axis (an axis-aligned CTM: each coordinate is one correctly
    /// rounded quotient plus a constant).
    AxisDiv { a: f64, d: f64, tx: f64, ty: f64 },
    /// As `AxisDiv` for a scale that is exactly the ratio of small integers `num / den` (e.g.
    /// device width over page width): `u = p·den / num − e / a`, one rounding of the exact
    /// quotient instead of dividing by an already rounded scale.
    AxisRatio { nx: f64, ny: f64, den: f64, tx: f64, ty: f64 },
    /// `u = L⁻¹ (p − t)`: the translation is removed first, then the inverse linear part (exact
    /// reciprocals for axis-aligned or quarter-turn matrices).
    Solve { m: [f64; 6], lin: [f64; 4] },
    Matrix([f64; 6]),
}

impl PointInverse {
    fn of_ctm(ctm: [f64; 6], inv: [f64; 6]) -> Self {
        if ctm[1] == 0.0 && ctm[2] == 0.0 && ctm[0] != 0.0 && ctm[3] != 0.0 {
            if ctm[0].abs() == ctm[3].abs() {
                if let Some((num, den)) = small_ratio(ctm[0].abs()) {
                    let (nx, ny) = (num * ctm[0].signum(), num * ctm[3].signum());
                    return PointInverse::AxisRatio {
                        nx,
                        ny,
                        den,
                        tx: ctm[4] * den / nx,
                        ty: ctm[5] * den / ny,
                    };
                }
            }
            PointInverse::AxisDiv {
                a: ctm[0],
                d: ctm[3],
                tx: ctm[4] / ctm[0],
                ty: ctm[5] / ctm[3],
            }
        } else {
            PointInverse::Matrix(inv)
        }
    }

    fn of_matrix(m: [f64; 6]) -> Self {
        let [a, b, c, d, _, _] = m;
        let lin = if b == 0.0 && c == 0.0 {
            [1.0 / a, 0.0, 0.0, 1.0 / d]
        } else if a == 0.0 && d == 0.0 {
            [0.0, 1.0 / b, 1.0 / c, 0.0]
        } else {
            let det = a * d - b * c;
            [d / det, -c / det, -b / det, a / det]
        };
        PointInverse::Solve { m, lin }
    }

    #[inline]
    fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        match *self {
            PointInverse::AxisDiv { a, d, tx, ty } => (x / a - tx, y / d - ty),
            PointInverse::AxisRatio { nx, ny, den, tx, ty } => (x * den / nx - tx, y * den / ny - ty),
            PointInverse::Solve { m, lin } => {
                let (dx, dy) = (x - m[4], y - m[5]);
                (lin[0] * dx + lin[1] * dy, lin[2] * dx + lin[3] * dy)
            }
            PointInverse::Matrix(inv) => mat_transform_point(inv, x, y),
        }
    }
}
