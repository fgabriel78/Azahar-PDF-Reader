use crate::limits::{Limits, PdfError, Result};
use crate::object::{mat_invert, mat_transform_point};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FillRule {
    #[default]
    NonZero,
    EvenOdd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

#[derive(Debug, Clone)]
pub struct StrokeStyle {
    pub width: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    pub dash_array: std::sync::Arc<Vec<f64>>,
    pub dash_phase: f64,
}

impl Default for StrokeStyle {
    fn default() -> Self {
        Self {
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash_array: std::sync::Arc::new(Vec::new()),
            dash_phase: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SubpathSpan {
    pub start: usize,
    pub len: usize,
    pub closed: bool,
}

/// Vector path stored in `f64` using a flat contiguous point buffer (zero per-subpath heap
/// allocations, crucial for multi-million-subpath PDFs like `abismo` and `helipuerto`).
#[derive(Debug, Clone, Default)]
pub struct Path {
    pub points: Vec<(f64, f64)>,
    pub spans: Vec<SubpathSpan>,
    current: Option<(f64, f64)>,
}

impl Path {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn subpath_count(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    pub fn total_points(&self) -> usize {
        self.points.len()
    }

    #[inline]
    pub fn subpath_points(&self, idx: usize) -> &[(f64, f64)] {
        let sp = self.spans[idx];
        &self.points[sp.start..sp.start + sp.len]
    }

    #[inline]
    pub fn subpath_closed(&self, idx: usize) -> bool {
        self.spans[idx].closed
    }

    #[inline]
    pub fn iter_subpaths(&self) -> impl Iterator<Item = (&[(f64, f64)], bool)> {
        self.spans
            .iter()
            .map(move |sp| (&self.points[sp.start..sp.start + sp.len], sp.closed))
    }

    pub fn push_subpath(&mut self, pts: &[(f64, f64)], closed: bool) {
        if pts.is_empty() {
            return;
        }
        let start = self.points.len();
        self.points.extend_from_slice(pts);
        self.spans.push(SubpathSpan {
            start,
            len: pts.len(),
            closed,
        });
        self.current = if closed {
            pts.first().copied()
        } else {
            pts.last().copied()
        };
    }

    pub fn clear(&mut self) {
        self.points.clear();
        self.spans.clear();
        // Release unusually huge backing allocations (e.g. > 1M points after `abismo`),
        // while keeping small/medium buffers warm for reuse across shapes.
        if self.points.capacity() > 65_536 {
            self.points.shrink_to(4096);
        }
        if self.spans.capacity() > 16_384 {
            self.spans.shrink_to(1024);
        }
        self.current = None;
    }

    #[inline]
    pub fn current_point(&self) -> Option<(f64, f64)> {
        self.current
    }

    #[inline]
    pub fn move_to(&mut self, x: f64, y: f64) {
        if !(x.is_finite() && y.is_finite()) {
            return;
        }
        let start = self.points.len();
        self.points.push((x, y));
        self.spans.push(SubpathSpan {
            start,
            len: 1,
            closed: false,
        });
        self.current = Some((x, y));
    }

    #[inline]
    pub fn line_to(&mut self, x: f64, y: f64, limits: &Limits) -> Result<()> {
        if !(x.is_finite() && y.is_finite()) {
            return Ok(());
        }
        if self.points.len() >= limits.max_path_points {
            return Err(PdfError::LimitExceeded("path point count"));
        }
        if let Some(last) = self.spans.last_mut() {
            if last.closed {
                // ISO 32000 §8.5.2.1: `h` closes the current subpath and sets the current point
                // to its starting point; a subsequent `l` without `m` starts a new subpath there.
                if last.len > 0 {
                    let start_pt = self.points[last.start];
                    let start = self.points.len();
                    self.points.push(start_pt);
                    self.points.push((x, y));
                    self.spans.push(SubpathSpan {
                        start,
                        len: 2,
                        closed: false,
                    });
                } else {
                    self.move_to(x, y);
                }
            } else {
                self.points.push((x, y));
                last.len += 1;
            }
        } else {
            self.move_to(x, y);
        }
        self.current = Some((x, y));
        Ok(())
    }

    #[inline]
    pub fn close(&mut self) {
        if let Some(last) = self.spans.last_mut() {
            last.closed = true;
            if last.len > 0 {
                self.current = Some(self.points[last.start]);
            }
        }
    }

    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64, limits: &Limits) -> Result<()> {
        self.move_to(x, y);
        self.line_to(x + w, y, limits)?;
        self.line_to(x + w, y + h, limits)?;
        self.line_to(x, y + h, limits)?;
        self.close();
        Ok(())
    }

    /// Adaptive flattening of cubic Bezier curves into line segments (in current user space).
    pub fn cubic_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        x3: f64,
        y3: f64,
        tolerance: f64,
        limits: &Limits,
    ) -> Result<()> {
        let Some((x0, y0)) = self.current else {
            self.move_to(x3, y3);
            return Ok(());
        };
        if !(x1.is_finite()
            && y1.is_finite()
            && x2.is_finite()
            && y2.is_finite()
            && x3.is_finite()
            && y3.is_finite())
        {
            return Ok(());
        }
        let tol = tolerance.max(1e-4);
        flatten_cubic(
            self,
            (x0, y0),
            (x1, y1),
            (x2, y2),
            (x3, y3),
            tol,
            0,
            limits,
        )?;
        self.current = Some((x3, y3));
        Ok(())
    }

    pub fn quad_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        tolerance: f64,
        limits: &Limits,
    ) -> Result<()> {
        let Some((x0, y0)) = self.current else {
            self.move_to(x2, y2);
            return Ok(());
        };
        let cx1 = x0 + (2.0 / 3.0) * (x1 - x0);
        let cy1 = y0 + (2.0 / 3.0) * (y1 - y0);
        let cx2 = x2 + (2.0 / 3.0) * (x1 - x2);
        let cy2 = y2 + (2.0 / 3.0) * (y1 - y2);
        self.cubic_to(cx1, cy1, cx2, cy2, x2, y2, tolerance, limits)
    }

    pub fn transform(&self, mat: [f64; 6]) -> Path {
        let mut points = Vec::with_capacity(self.points.len());
        for &(x, y) in &self.points {
            points.push(mat_transform_point(mat, x, y));
        }
        Path {
            points,
            spans: self.spans.clone(),
            current: self.current.map(|(x, y)| mat_transform_point(mat, x, y)),
        }
    }

    pub fn append(&mut self, other: &Path) {
        let base = self.points.len();
        self.points.extend_from_slice(&other.points);
        self.spans.reserve(other.spans.len());
        for sp in &other.spans {
            self.spans.push(SubpathSpan {
                start: base + sp.start,
                len: sp.len,
                closed: sp.closed,
            });
        }
    }

    pub fn bounds(&self) -> Option<[f64; 4]> {
        if self.points.is_empty() {
            return None;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in &self.points {
            if x < min_x {
                min_x = x;
            }
            if y < min_y {
                min_y = y;
            }
            if x > max_x {
                max_x = x;
            }
            if y > max_y {
                max_y = y;
            }
        }
        if min_x.is_finite() {
            Some([min_x, min_y, max_x, max_y])
        } else {
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn flatten_cubic(
    path: &mut Path,
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    tol: f64,
    depth: usize,
    limits: &Limits,
) -> Result<()> {
    // Distance from control points p1, p2 to line segment p0-p3.
    let dx = p3.0 - p0.0;
    let dy = p3.1 - p0.1;
    let d1 = ((p1.0 - p3.0) * dy - (p1.1 - p3.1) * dx).abs();
    let d2 = ((p2.0 - p3.0) * dy - (p2.1 - p3.1) * dx).abs();
    let denom = dx * dx + dy * dy;
    let flat = if denom < 1e-18 {
        (p1.0 - p0.0).hypot(p1.1 - p0.1) <= tol && (p2.0 - p0.0).hypot(p2.1 - p0.1) <= tol
    } else {
        // The curve strays at most 3/4 of its farthest control point's distance from the chord.
        let m = d1.max(d2) * 0.75;
        m * m <= tol * tol * denom
    };
    if flat || depth >= 12 {
        return path.line_to(p3.0, p3.1, limits);
    }
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m0123 = mid(m012, m123);
    flatten_cubic(path, p0, m01, m012, m0123, tol, depth + 1, limits)?;
    flatten_cubic(path, m0123, m123, m23, p3, tol, depth + 1, limits)
}

#[inline]
fn mid(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5)
}

/// Convert a stroked path into a filled outline path in device space.
///
/// Expands the stroke in **user space** first and then transforms the resulting outline
/// by `ctm` per ISO 32000 §8.5.3.2, so non-uniform scaling and skew (`deforme`) render
/// accurately. Returns `(outline_path, effective_alpha_multiplier)` so subpixel dash
/// patterns blend with the exact ink duty cycle instead of exploding into billions of segments.
/// Whether every segment of `path` is horizontal or vertical on the device. Such strokes are filled
/// at their true sub-pixel width: their edges get exact coverage, with no dropouts to widen against.
fn device_axis_aligned(path: &Path, ctm: [f64; 6]) -> bool {
    let axis = |a: (f64, f64), b: (f64, f64)| {
        let (ax, ay) = mat_transform_point(ctm, a.0, a.1);
        let (bx, by) = mat_transform_point(ctm, b.0, b.1);
        (ax - bx).abs() < 1e-9 || (ay - by).abs() < 1e-9
    };
    (0..path.subpath_count()).all(|i| {
        let pts = path.subpath_points(i);
        pts.windows(2).all(|w| axis(w[0], w[1]))
            && (!path.subpath_closed(i) || pts.len() < 2 || axis(pts[pts.len() - 1], pts[0]))
    })
}

pub fn stroke_to_path(
    user_path: &Path,
    ctm: [f64; 6],
    viewport: (u32, u32),
    style: &StrokeStyle,
    limits: &Limits,
) -> Result<(Path, f32)> {
    // Average scale factor for minimum 1-device-pixel hairline & subpixel stroke/dash handling.
    let sx = ctm[0].hypot(ctm[1]);
    let sy = ctm[2].hypot(ctm[3]);
    let scale = (sx * sy).sqrt().max(1e-12);
    // ISO 32000 §8.4.3.2: explicit 0-width strokes render as 1-device-pixel hairlines at full alpha;
    // positive subpixel widths render at their real width down to 0.5px (with proportional alpha below 0.5px).
    let (user_width, subpx_alpha) = if style.width <= 0.0 {
        (1.0 / scale, 1.0f32)
    } else {
        let dev_w = style.width * scale;
        if dev_w < 0.5 && !device_axis_aligned(user_path, ctm) {
            // Detect tightly stacked/adjacent parallel thin strokes (e.g. sheet music beams
            // and staves drawn as many adjacent 0.06pt lines in a single `S` stroke): their
            // union forms a solid thick bar and must NOT be attenuated to faint gray.
            let mut stacked = false;
            let sc = user_path.subpath_count();
            if sc >= 3 {
                let lim = sc.min(32);
                let mut close_pairs = 0usize;
                for i in 1..lim {
                    let prev = user_path.subpath_points(i - 1);
                    let cur = user_path.subpath_points(i);
                    if let (Some(&(x0, y0)), Some(&(x1, y1))) = (prev.first(), cur.first()) {
                        let d = (x1 - x0).hypot(y1 - y0);
                        if d >= style.width * 0.05 && d <= style.width * 2.5 {
                            close_pairs += 1;
                            if close_pairs >= 2 {
                                stacked = true;
                                break;
                            }
                        }
                    }
                }
            }
            if stacked {
                (dev_w.max(0.28) / scale, 1.0f32)
            } else {
                (0.5 / scale, (dev_w / 0.5).clamp(0.1, 1.0) as f32)
            }
        } else {
            (style.width.min(16_000.0 / scale), 1.0f32)
        }
    };
    let half_w = user_width * 0.5;

    // Conservative viewport AABB in user space for clipping off-screen dash segments.
    let user_clip = mat_invert(ctm).map(|inv| {
        let vw = viewport.0 as f64;
        let vh = viewport.1 as f64;
        let corners = [
            mat_transform_point(inv, -4.0, -4.0),
            mat_transform_point(inv, vw + 4.0, -4.0),
            mat_transform_point(inv, vw + 4.0, vh + 4.0),
            mat_transform_point(inv, -4.0, vh + 4.0),
        ];
        let pad = half_w * 2.0 + 4.0;
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in corners {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        [min_x - pad, min_y - pad, max_x + pad, max_y + pad]
    });

    // Handle dash patterns in user space (including cap-aware subpixel dash duty cycle).
    let mut alpha_scale = subpx_alpha;
    let dashed_path = if !style.dash_array.is_empty() && style.dash_array.iter().any(|&d| d > 0.0) {
        let mut pattern: Vec<f64> = style.dash_array.iter().map(|&d| d.max(0.0)).collect();
        if pattern.len() % 2 == 1 {
            let copy = pattern.clone();
            pattern.extend(copy);
        }
        let period_user: f64 = pattern.iter().sum();
        let period_px = period_user * scale;
        if period_user > 0.0 && period_px < 0.5 {
            let cap_ext = match style.cap {
                LineCap::Butt => 0.0,
                LineCap::Square | LineCap::Round => user_width,
            };
            let mut eff_off = 0.0;
            for (i, &d) in pattern.iter().enumerate() {
                if i % 2 == 1 {
                    eff_off += (d - cap_ext).max(0.0);
                }
            }
            alpha_scale = ((period_user - eff_off) / period_user).clamp(0.0, 1.0) as f32;
            user_path.clone()
        } else {
            apply_dashes(
                user_path,
                &style.dash_array,
                style.dash_phase,
                1.0,
                user_clip,
                limits,
            )?
        }
    } else {
        user_path.clone()
    };

    let mut out = Path::new();
    for (sp_pts, sp_closed) in dashed_path.iter_subpaths() {
        if sp_pts.is_empty() {
            continue;
        }
        // Zero-length subpath handling (ISO 32000 §8.5.3.2 & PDF-Arena `helipuerto`/`punto_remate`):
        // A bare `x y m S` (unclosed single point) paints nothing; `x y m h S` or `x y m x y l S`
        // with Round cap paints a disk of diameter `width`. Square and Butt caps paint nothing.
        let is_zero_len = sp_pts.len() == 1
            || sp_pts
                .iter()
                .all(|&(x, y)| (x - sp_pts[0].0).hypot(y - sp_pts[0].1) < 1e-9);
        if is_zero_len {
            if style.cap == LineCap::Round && (sp_closed || sp_pts.len() >= 2) {
                let (cx, cy) = sp_pts[0];
                let scale = ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3]));
                append_circle(&mut out, cx, cy, half_w, half_w * scale, limits)?;
            }
            continue;
        }

        let mut pts = sp_pts.to_vec();
        pts.dedup_by(|a, b| (a.0 - b.0).hypot(a.1 - b.1) < 1e-9);
        if sp_closed {
            while pts.len() > 1
                && (pts[0].0 - pts[pts.len() - 1].0).hypot(pts[0].1 - pts[pts.len() - 1].1) < 1e-9
            {
                pts.pop();
            }
        }
        if pts.len() < 2 {
            if style.cap == LineCap::Round {
                let (cx, cy) = sp_pts[0];
                let scale = ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3]));
                append_circle(&mut out, cx, cy, half_w, half_w * scale, limits)?;
            }
            continue;
        }

        let seg_count = if sp_closed { pts.len() } else { pts.len() - 1 };
        for i in 0..seg_count {
            let p0 = pts[i];
            let p1 = pts[(i + 1) % pts.len()];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = dx.hypot(dy);
            if len < 1e-9 {
                continue;
            }
            let d1 = (dx / len, dy / len);
            let nx = -d1.1 * half_w;
            let ny = d1.0 * half_w;
            let tx = d1.0 * half_w;
            let ty = d1.1 * half_w;

            let (sx0, sy0, sx1, sy1) = if !sp_closed && style.cap == LineCap::Square {
                let s0 = if i == 0 { (p0.0 - tx, p0.1 - ty) } else { p0 };
                let s1 = if i + 1 == seg_count { (p1.0 + tx, p1.1 + ty) } else { p1 };
                (s0.0, s0.1, s1.0, s1.1)
            } else {
                (p0.0, p0.1, p1.0, p1.1)
            };

            push_polygon_ccw(
                &mut out,
                &[
                    (sx0 + nx, sy0 + ny),
                    (sx1 + nx, sy1 + ny),
                    (sx1 - nx, sy1 - ny),
                    (sx0 - nx, sy0 - ny),
                ],
                limits,
            )?;

            if style.cap == LineCap::Round && !sp_closed && (i == 0 || i + 1 == seg_count) {
                if i == 0 {
                    let scale = ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3]));
                    append_circle(&mut out, p0.0, p0.1, half_w, half_w * scale, limits)?;
                }
                if i + 1 == seg_count {
                    let scale = ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3]));
                    append_circle(&mut out, p1.0, p1.1, half_w, half_w * scale, limits)?;
                }
            }
            if i + 1 < seg_count || sp_closed {
                let p2 = pts[(i + 2) % pts.len()];
                let dx2 = p2.0 - p1.0;
                let dy2 = p2.1 - p1.1;
                let len2 = dx2.hypot(dy2);
                if len2 > 1e-9 {
                    let d2 = (dx2 / len2, dy2 / len2);
                    let cross = d1.0 * d2.1 - d1.1 * d2.0;
                    let dot = d1.0 * d2.0 + d1.1 * d2.1;
                    if cross.abs() < 1e-9 && dot > 0.0 {
                        continue;
                    }
                    let lado = if cross > 0.0 { -1.0 } else { 1.0 };
                    let n1 = (-d1.1 * lado * half_w, d1.0 * lado * half_w);
                    let n2 = (-d2.1 * lado * half_w, d2.0 * lado * half_w);
                    match style.join {
                        LineJoin::Round => {
                            let a0 = n1.1.atan2(n1.0);
                            let sweep = -lado * cross.abs().atan2(dot);
                            let steps = 2 + (24.0 * sweep.abs() / std::f64::consts::PI) as usize;
                            let mut poly = Vec::with_capacity(steps + 2);
                            poly.push(p1);
                            for s in 0..=steps {
                                let ang = a0 + sweep * (s as f64 / steps as f64);
                                poly.push((p1.0 + half_w * ang.cos(), p1.1 + half_w * ang.sin()));
                            }
                            push_polygon_ccw(&mut out, &poly, limits)?;
                        }
                        LineJoin::Miter => {
                            let half_sin = ((1.0 + dot) * 0.5).max(0.0).sqrt();
                            if half_sin > 1e-9
                                && (1.0 / half_sin) <= style.miter_limit
                                && (1.0 + dot) > 1e-12
                            {
                                let inv = 1.0 / (1.0 + dot);
                                let miter = (p1.0 + (n1.0 + n2.0) * inv, p1.1 + (n1.1 + n2.1) * inv);
                                push_polygon_ccw(
                                    &mut out,
                                    &[p1, (p1.0 + n1.0, p1.1 + n1.1), miter, (p1.0 + n2.0, p1.1 + n2.1)],
                                    limits,
                                )?;
                            } else {
                                push_polygon_ccw(
                                    &mut out,
                                    &[p1, (p1.0 + n1.0, p1.1 + n1.1), (p1.0 + n2.0, p1.1 + n2.1)],
                                    limits,
                                )?;
                            }
                        }
                        LineJoin::Bevel => {
                            push_polygon_ccw(
                                &mut out,
                                &[p1, (p1.0 + n1.0, p1.1 + n1.1), (p1.0 + n2.0, p1.1 + n2.1)],
                                limits,
                            )?;
                        }
                    }
                }
            }
        }
    }

    Ok((out.transform(ctm), alpha_scale))
}

fn push_polygon_ccw(path: &mut Path, pts: &[(f64, f64)], limits: &Limits) -> Result<()> {
    if pts.len() < 3 {
        return Ok(());
    }
    let mut area2 = 0.0;
    for i in 0..pts.len() {
        let j = (i + 1) % pts.len();
        area2 += pts[i].0 * pts[j].1 - pts[j].0 * pts[i].1;
    }
    if area2.abs() < 1e-18 {
        return Ok(());
    }
    if area2 > 0.0 {
        path.move_to(pts[0].0, pts[0].1);
        for &p in &pts[1..] {
            path.line_to(p.0, p.1, limits)?;
        }
    } else {
        let last = pts.len() - 1;
        path.move_to(pts[last].0, pts[last].1);
        for &p in pts[..last].iter().rev() {
            path.line_to(p.0, p.1, limits)?;
        }
    }
    path.close();
    Ok(())
}

fn append_circle(path: &mut Path, cx: f64, cy: f64, r: f64, r_dev: f64, limits: &Limits) -> Result<()> {
    let segs = if r_dev < 2.0 {
        12
    } else if r_dev < 8.0 {
        24
    } else if r_dev < 32.0 {
        48
    } else if r_dev < 128.0 {
        96
    } else {
        128
    };
    let step = std::f64::consts::TAU / segs as f64;
    for i in 0..segs {
        let a = i as f64 * step;
        let x = cx + r * a.cos();
        let y = cy + r * a.sin();
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y, limits)?;
        }
    }
    path.close();
    Ok(())
}

fn advance_dash(
    dist: f64,
    pattern: &[f64],
    period: f64,
    pat_idx: &mut usize,
    pat_rem: &mut f64,
    is_on: &mut bool,
) {
    if dist <= 0.0 || !dist.is_finite() {
        return;
    }
    let mut rem = dist % period;
    if rem <= 1e-12 {
        return;
    }
    let mut guard = 0usize;
    while rem > *pat_rem + 1e-12 && guard < pattern.len() * 4 + 4 {
        rem -= *pat_rem;
        *pat_idx = (*pat_idx + 1) % pattern.len();
        *pat_rem = pattern[*pat_idx];
        *is_on = *pat_idx % 2 == 0;
        guard += 1;
    }
    *pat_rem -= rem;
    if *pat_rem <= 1e-12 {
        *pat_idx = (*pat_idx + 1) % pattern.len();
        *pat_rem = pattern[*pat_idx];
        *is_on = *pat_idx % 2 == 0;
    }
}

fn clip_segment_aabb(p0: (f64, f64), p1: (f64, f64), bb: [f64; 4]) -> Option<(f64, f64)> {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    let checks = [
        (-dx, p0.0 - bb[0]),
        (dx, bb[2] - p0.0),
        (-dy, p0.1 - bb[1]),
        (dy, bb[3] - p0.1),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-18 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    if t0 <= t1 {
        Some((t0, t1))
    } else {
        None
    }
}

fn apply_dashes(
    dev_path: &Path,
    dash_array: &[f64],
    dash_phase: f64,
    scale: f64,
    user_clip: Option<[f64; 4]>,
    limits: &Limits,
) -> Result<Path> {
    let mut pattern: Vec<f64> = dash_array.iter().map(|&d| (d.max(0.0)) * scale).collect();
    if pattern.len() % 2 == 1 {
        let copy = pattern.clone();
        pattern.extend(copy);
    }
    let period: f64 = pattern.iter().sum();
    if period <= 1e-9 {
        return Ok(dev_path.clone());
    }

    let mut phase = (dash_phase * scale) % period;
    if phase < 0.0 {
        phase += period;
    }

    let mut out = Path::new();
    let mut total_emitted = 0usize;

    for (sp_pts, sp_closed) in dev_path.iter_subpaths() {
        let is_single_point = sp_pts.len() == 1
            || sp_pts
                .iter()
                .all(|&(x, y)| (x - sp_pts[0].0).hypot(y - sp_pts[0].1) < 1e-9);
        if is_single_point {
            out.push_subpath(sp_pts, sp_closed);
            continue;
        }
        if sp_pts.len() < 2 {
            out.push_subpath(sp_pts, sp_closed);
            continue;
        }
        // Locate initial pattern index & remaining length from phase
        let mut pat_idx = 0usize;
        let mut rem = phase;
        while rem > pattern[pat_idx] {
            rem -= pattern[pat_idx];
            pat_idx = (pat_idx + 1) % pattern.len();
        }
        let mut pat_rem = pattern[pat_idx] - rem;
        let mut is_on = pat_idx % 2 == 0;

        let seg_count = if sp_closed {
            sp_pts.len()
        } else {
            sp_pts.len() - 1
        };

        let mut hit_limit = false;
        let mut continuing_dash = false;
        for i in 0..seg_count {
            if hit_limit {
                break;
            }
            let p0 = sp_pts[i];
            let p1 = sp_pts[(i + 1) % sp_pts.len()];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let seg_len = dx.hypot(dy);
            if seg_len <= 1e-9 {
                continue;
            }
            let (start_len, end_len) = if let Some(bb) = user_clip {
                match clip_segment_aabb(p0, p1, bb) {
                    None => {
                        continuing_dash = false;
                        advance_dash(seg_len, &pattern, period, &mut pat_idx, &mut pat_rem, &mut is_on);
                        continue;
                    }
                    Some((t0, t1)) => (t0 * seg_len, t1 * seg_len),
                }
            } else {
                (0.0, seg_len)
            };
            if start_len > 0.0 {
                continuing_dash = false;
                advance_dash(start_len, &pattern, period, &mut pat_idx, &mut pat_rem, &mut is_on);
            }
            let ux = dx / seg_len;
            let uy = dy / seg_len;
            let mut walked = start_len;
            while walked < end_len - 1e-9 {
                if total_emitted >= limits.max_dash_segments {
                    hit_limit = true;
                    break;
                }
                let step = pat_rem.min(end_len - walked);
                let s0 = (p0.0 + ux * walked, p0.1 + uy * walked);
                let s1 = (p0.0 + ux * (walked + step), p0.1 + uy * (walked + step));
                if is_on {
                    if !continuing_dash {
                        out.move_to(s0.0, s0.1);
                    }
                    if step > 1e-9 {
                        out.line_to(s1.0, s1.1, limits)?;
                        continuing_dash = true;
                    } else {
                        // Zero-length dash (`[0 gap] d` with round cap paints dots — `puntos`).
                        out.line_to(s0.0, s0.1, limits)?;
                    }
                    total_emitted += 1;
                }
                walked += step;
                pat_rem -= step;
                if pat_rem <= 1e-9 {
                    continuing_dash = false;
                    pat_idx = (pat_idx + 1) % pattern.len();
                    pat_rem = pattern[pat_idx];
                    is_on = pat_idx % 2 == 0;
                    // Safety: prevent infinite loop if a dash entry is 0.
                    if step <= 1e-9 && pat_rem <= 1e-9 {
                        break;
                    }
                }
            }
            if !hit_limit && end_len < seg_len {
                continuing_dash = false;
                advance_dash(
                    seg_len - end_len,
                    &pattern,
                    period,
                    &mut pat_idx,
                    &mut pat_rem,
                    &mut is_on,
                );
            }
        }
    }

    Ok(out)
}
