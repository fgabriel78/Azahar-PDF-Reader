use std::sync::Arc;

#[derive(Clone)]
pub struct IccRgbLut(Arc<moxcms::TransformF32Executor>);

impl std::fmt::Debug for IccRgbLut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IccRgbLut")
    }
}

/// Transfer curve parsed from an ICC `curv` or `para` tag.
#[derive(Debug, Clone)]
pub enum IccTrc {
    Identity,
    Gamma(f64),
    Lut(Arc<Vec<f64>>),
    Para {
        func_type: u16,
        g: f64,
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        e: f64,
        f: f64,
    },
}

impl IccTrc {
    #[inline]
    pub fn eval(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        match self {
            IccTrc::Identity => x,
            IccTrc::Gamma(g) => x.powf(*g),
            IccTrc::Lut(tbl) => {
                let n = tbl.len();
                if n == 0 {
                    return x;
                }
                if n == 1 {
                    return tbl[0];
                }
                let pos = x * (n - 1) as f64;
                let i0 = (pos.floor() as usize).min(n - 2);
                let frac = pos - i0 as f64;
                tbl[i0] * (1.0 - frac) + tbl[i0 + 1] * frac
            }
            IccTrc::Para {
                func_type,
                g,
                a,
                b,
                c,
                d,
                e,
                f,
            } => {
                let v = match func_type {
                    0 => x.powf(*g),
                    1 => {
                        if *a > 0.0 && x >= -b / a {
                            (a * x + b).max(0.0).powf(*g)
                        } else {
                            0.0
                        }
                    }
                    2 => {
                        if *a > 0.0 && x >= -b / a {
                            (a * x + b).max(0.0).powf(*g) + c
                        } else {
                            *c
                        }
                    }
                    3 => {
                        if x >= *d {
                            (a * x + b).max(0.0).powf(*g)
                        } else {
                            c * x
                        }
                    }
                    4 => {
                        if x >= *d {
                            (a * x + b).max(0.0).powf(*g) + e
                        } else {
                            c * x + f
                        }
                    }
                    _ => x,
                };
                v.clamp(0.0, 1.0)
            }
        }
    }
}

/// Color spaces and PDF blend modes (ISO 32000 §8.6 & §11.3.5).
#[derive(Debug, Clone)]
pub enum ColorSpace {
    DeviceGray,
    DeviceRGB,
    DeviceCMYK,
    Indexed {
        base: Box<ColorSpace>,
        hival: usize,
        lookup: Vec<u8>,
    },
    Separation {
        is_none: bool,
        alternate: Box<ColorSpace>,
        tint_transform: Option<crate::function::PdfFunction>,
    },
    DeviceN {
        n_components: usize,
        all_none: bool,
        alternate: Box<ColorSpace>,
        tint_transform: Option<crate::function::PdfFunction>,
    },
    CalGray {
        gamma: f64,
    },
    CalRGB {
        white_point: [f64; 3],
        gamma: [f64; 3],
        matrix: [f64; 9],
    },
    Lab {
        white_point: [f64; 3],
        range: [f64; 4],
    },
    IccGray {
        trc: Box<IccTrc>,
    },
    IccRgb {
        /// Row-major 3x3 matrix mapping linearized profile RGB -> linear sRGB (D65).
        matrix: [f64; 9],
        trc: Box<[IccTrc; 3]>,
    },
    IccRgbLut(IccRgbLut),
}

impl ColorSpace {
    pub fn n_components(&self) -> usize {
        match self {
            ColorSpace::DeviceGray
            | ColorSpace::CalGray { .. }
            | ColorSpace::IccGray { .. }
            | ColorSpace::Indexed { .. } => 1,
            ColorSpace::Separation { .. } => 1,
            ColorSpace::DeviceRGB
            | ColorSpace::CalRGB { .. }
            | ColorSpace::IccRgb { .. }
            | ColorSpace::IccRgbLut(_)
            | ColorSpace::Lab { .. } => 3,
            ColorSpace::DeviceCMYK => 4,
            ColorSpace::DeviceN { n_components, .. } => *n_components,
        }
    }

    pub fn is_none(&self) -> bool {
        match self {
            ColorSpace::Separation { is_none, .. } => *is_none,
            ColorSpace::DeviceN { all_none, .. } => *all_none,
            _ => false,
        }
    }

    pub fn component_range(&self, idx: usize) -> (f64, f64) {
        match self {
            ColorSpace::Lab { range, .. } => match idx {
                0 => (0.0, 100.0),
                1 => (range[0], range[1]),
                _ => (range[2], range[3]),
            },
            _ => (0.0, 1.0),
        }
    }

    /// Initial color value when a color space is selected via `cs`/`CS` without `sc`/`scn`
    /// (ISO 32000 §8.6.3, Table 74).
    pub fn default_color(&self) -> Vec<f64> {
        match self {
            ColorSpace::Separation { .. } => vec![1.0],
            ColorSpace::DeviceN { n_components, .. } => vec![1.0; *n_components],
            ColorSpace::DeviceCMYK => vec![0.0, 0.0, 0.0, 1.0],
            _ => vec![0.0; self.n_components()],
        }
    }

    pub fn to_rgb(&self, components: &[f64]) -> [f32; 3] {
        match self {
            ColorSpace::DeviceGray => {
                let g = components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) as f32;
                [g, g, g]
            }
            ColorSpace::CalGray { gamma } => {
                let g = components
                    .first()
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0)
                    .powf(*gamma) as f32;
                [g, g, g]
            }
            ColorSpace::DeviceRGB => [
                components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                components.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                components.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0) as f32,
            ],
            ColorSpace::CalRGB {
                white_point,
                gamma,
                matrix,
            } => {
                let a = components
                    .first()
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0)
                    .powf(gamma[0]);
                let b = components
                    .get(1)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0)
                    .powf(gamma[1]);
                let c = components
                    .get(2)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0)
                    .powf(gamma[2]);
                let x = matrix[0] * a + matrix[3] * b + matrix[6] * c;
                let y = matrix[1] * a + matrix[4] * b + matrix[7] * c;
                let z = matrix[2] * a + matrix[5] * b + matrix[8] * c;
                xyz_to_srgb(x, y, z, *white_point)
            }
            ColorSpace::DeviceCMYK => {
                let c = components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let m = components.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let y = components.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let k = components.get(3).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                cmyk_to_rgb(c, m, y, k)
            }
            ColorSpace::Indexed {
                base,
                hival,
                lookup,
            } => {
                let idx = (components.first().copied().unwrap_or(0.0).round() as isize)
                    .clamp(0, *hival as isize) as usize;
                let n = base.n_components();
                let start = idx * n;
                if start + n <= lookup.len() {
                    let mut c = [0.0f64; 4];
                    for i in 0..n.min(4) {
                        let (lo, hi) = base.component_range(i);
                        c[i] = lo + (lookup[start + i] as f64 / 255.0) * (hi - lo);
                    }
                    base.to_rgb(&c[..n.min(4)])
                } else {
                    [0.0, 0.0, 0.0]
                }
            }
            ColorSpace::Separation {
                alternate,
                tint_transform,
                ..
            } => {
                let tint = components.first().copied().unwrap_or(1.0).clamp(0.0, 1.0);
                if let Some(func) = tint_transform {
                    if let Ok(out) = func.eval(&[tint]) {
                        return alternate.to_rgb(&out);
                    }
                }
                let g = (1.0 - tint) as f32;
                [g, g, g]
            }
            ColorSpace::DeviceN {
                alternate,
                tint_transform,
                ..
            } => {
                if let Some(func) = tint_transform {
                    if let Ok(out) = func.eval(components) {
                        return alternate.to_rgb(&out);
                    }
                }
                alternate.to_rgb(components)
            }
            ColorSpace::Lab { white_point, range } => {
                let l = components.first().copied().unwrap_or(0.0).clamp(0.0, 100.0);
                let a = components
                    .get(1)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(range[0], range[1]);
                let b = components
                    .get(2)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(range[2], range[3]);
                lab_to_rgb(l, a, b, *white_point)
            }
            ColorSpace::IccGray { trc } => {
                let y_lin = trc.eval(components.first().copied().unwrap_or(0.0));
                let g = linear_to_srgb(y_lin) as f32;
                [g, g, g]
            }
            ColorSpace::IccRgb { matrix, trc } => {
                let r = trc[0].eval(components.first().copied().unwrap_or(0.0));
                let g = trc[1].eval(components.get(1).copied().unwrap_or(0.0));
                let b = trc[2].eval(components.get(2).copied().unwrap_or(0.0));
                let rl = matrix[0] * r + matrix[1] * g + matrix[2] * b;
                let gl = matrix[3] * r + matrix[4] * g + matrix[5] * b;
                let bl = matrix[6] * r + matrix[7] * g + matrix[8] * b;
                [
                    linear_to_srgb(rl) as f32,
                    linear_to_srgb(gl) as f32,
                    linear_to_srgb(bl) as f32,
                ]
            }
            ColorSpace::IccRgbLut(lut) => {
                let input: [f32; 3] = std::array::from_fn(|i| {
                    let v = components.get(i).copied().unwrap_or(0.0);
                    if v.is_finite() {
                        v.clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    }
                });
                let mut rgb = [0.0; 3];
                // Both buffers contain exactly one RGB sample, as required by the executor.
                lut.0.transform(&input, &mut rgb).expect("matching RGB sample layouts");
                rgb.map(|v| v.clamp(0.0, 1.0))
            }
        }
    }
}

#[inline]
fn linear_to_srgb(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    if u <= 0.0031308 {
        12.92 * u
    } else {
        1.055 * u.powf(1.0 / 2.4) - 0.055
    }
}

fn parse_icc_s15fixed16(bytes: &[u8]) -> f64 {
    let v = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    v as f64 / 65536.0
}

fn parse_icc_trc(data: &[u8]) -> Option<IccTrc> {
    if data.len() < 12 {
        return None;
    }
    match &data[0..4] {
        b"curv" => {
            let count = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
            if count == 0 {
                Some(IccTrc::Identity)
            } else if count == 1 {
                if data.len() < 14 {
                    return None;
                }
                let g = u16::from_be_bytes([data[12], data[13]]) as f64 / 256.0;
                if (g - 1.0).abs() < 1e-4 {
                    Some(IccTrc::Identity)
                } else {
                    Some(IccTrc::Gamma(g))
                }
            } else {
                if count > 65536 || data.len() < 12 + count * 2 {
                    return None;
                }
                let mut tbl = Vec::with_capacity(count);
                for i in 0..count {
                    let v = u16::from_be_bytes([data[12 + i * 2], data[13 + i * 2]]);
                    tbl.push(v as f64 / 65535.0);
                }
                Some(IccTrc::Lut(Arc::new(tbl)))
            }
        }
        b"para" => {
            let func_type = u16::from_be_bytes([data[8], data[9]]);
            let need = match func_type {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            if data.len() < 12 + need * 4 {
                return None;
            }
            let p = |idx: usize| -> f64 {
                if idx < need {
                    parse_icc_s15fixed16(&data[12 + idx * 4..16 + idx * 4])
                } else {
                    0.0
                }
            };
            Some(IccTrc::Para {
                func_type,
                g: p(0),
                a: p(1),
                b: p(2),
                c: p(3),
                d: p(4),
                e: p(5),
                f: p(6),
            })
        }
        _ => None,
    }
}

/// Parse an ICC v2/v4 Gray matrix-shaper or RGB matrix-shaper/LUT profile.
/// Returns `None` for unsupported profiles, allowing the caller to use its device fallback.
pub fn parse_icc_profile(icc: &[u8], expected_n: i64) -> Option<ColorSpace> {
    if icc.len() < 132 {
        return None;
    }
    let cs_sig = &icc[16..20];
    let pcs_sig = &icc[20..24];
    let ntags = u32::from_be_bytes([icc[128], icc[129], icc[130], icc[131]]) as usize;
    if ntags == 0 || ntags > 512 || icc.len() < 132 + ntags * 12 {
        return None;
    }
    let find_tag = |sig: &[u8; 4]| -> Option<&[u8]> {
        for i in 0..ntags {
            let off = 132 + i * 12;
            if &icc[off..off + 4] == sig {
                let toff = u32::from_be_bytes([icc[off + 4], icc[off + 5], icc[off + 6], icc[off + 7]]) as usize;
                let tlen = u32::from_be_bytes([icc[off + 8], icc[off + 9], icc[off + 10], icc[off + 11]]) as usize;
                if toff.checked_add(tlen).is_some_and(|end| end <= icc.len()) {
                    return Some(&icc[toff..toff + tlen]);
                }
            }
        }
        None
    };

    if expected_n == 3
        && cs_sig == b"RGB "
        && [b"A2B0", b"A2B1", b"A2B2"].iter().any(|sig| find_tag(sig).is_some())
    {
        use moxcms::{ColorProfile, Layout, RenderingIntent, TransformOptions};
        if let Ok(profile) = ColorProfile::new_from_slice(icc) {
            let intent = if profile.lut_a_to_b_colorimetric.is_some() {
                RenderingIntent::RelativeColorimetric
            } else if profile.lut_a_to_b_perceptual.is_some() {
                RenderingIntent::Perceptual
            } else {
                RenderingIntent::Saturation
            };
            let options = TransformOptions {
                rendering_intent: intent,
                ..Default::default()
            };
            if let Ok(transform) = profile.create_transform_f32(
                Layout::Rgb,
                &ColorProfile::new_srgb(),
                Layout::Rgb,
                options,
            ) {
                return Some(ColorSpace::IccRgbLut(IccRgbLut(transform)));
            }
        }
    }

    if expected_n == 1 && cs_sig == b"GRAY" && pcs_sig == b"XYZ " {
        let ktrc = parse_icc_trc(find_tag(b"kTRC")?)?;
        // Fast-path standard sRGB-like gray TRC directly to DeviceGray.
        if (ktrc.eval(0.5) - 0.214).abs() < 0.015 && (ktrc.eval(0.25) - 0.051).abs() < 0.015 {
            return Some(ColorSpace::DeviceGray);
        }
        return Some(ColorSpace::IccGray {
            trc: Box::new(ktrc),
        });
    }

    if expected_n == 3 && cs_sig == b"RGB " && pcs_sig == b"XYZ " {
        let parse_xyz = |sig: &[u8; 4]| -> Option<[f64; 3]> {
            let d = find_tag(sig)?;
            if d.len() < 20 || &d[0..4] != b"XYZ " {
                return None;
            }
            Some([
                parse_icc_s15fixed16(&d[8..12]),
                parse_icc_s15fixed16(&d[12..16]),
                parse_icc_s15fixed16(&d[16..20]),
            ])
        };
        let rxyz = parse_xyz(b"rXYZ")?;
        let gxyz = parse_xyz(b"gXYZ")?;
        let bxyz = parse_xyz(b"bXYZ")?;
        let rtrc = parse_icc_trc(find_tag(b"rTRC")?)?;
        let gtrc = parse_icc_trc(find_tag(b"gTRC")?)?;
        let btrc = parse_icc_trc(find_tag(b"bTRC")?)?;

        // Bradford D50 -> D65 * XYZ_D65 -> Linear sRGB matrix (ICC.1 standard).
        const M_D50_TO_SRGB: [[f64; 3]; 3] = [
            [3.1338561, -1.6168667, -0.4906146],
            [-0.9787684, 1.9161415, 0.0334540],
            [0.0719453, -0.2289914, 1.4052427],
        ];
        let cols = [rxyz, gxyz, bxyz];
        let mut mat = [0.0f64; 9];
        for row in 0..3 {
            for col in 0..3 {
                mat[row * 3 + col] = M_D50_TO_SRGB[row][0] * cols[col][0]
                    + M_D50_TO_SRGB[row][1] * cols[col][1]
                    + M_D50_TO_SRGB[row][2] * cols[col][2];
            }
        }
        let is_id_mat = (mat[0] - 1.0).abs() < 0.02
            && mat[1].abs() < 0.02
            && mat[2].abs() < 0.02
            && mat[3].abs() < 0.02
            && (mat[4] - 1.0).abs() < 0.02
            && mat[5].abs() < 0.02
            && mat[6].abs() < 0.02
            && mat[7].abs() < 0.02
            && (mat[8] - 1.0).abs() < 0.02;
        let is_srgb_trc = [&rtrc, &gtrc, &btrc].iter().all(|t| {
            (t.eval(0.5) - 0.214).abs() < 0.015 && (t.eval(0.25) - 0.051).abs() < 0.015
        });
        if is_id_mat && is_srgb_trc {
            return Some(ColorSpace::DeviceRGB);
        }
        return Some(ColorSpace::IccRgb {
            matrix: mat,
            trc: Box::new([rtrc, gtrc, btrc]),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::parse_icc_profile;

    #[test]
    fn cmyk_to_rgb_matches_full_corner_interpolation_bit_for_bit() {
        use crate::cmyk_lut::{CMYK_LUT, CMYK_LUT_N};
        fn full(v: [f64; 4]) -> [f32; 3] {
            let n = CMYK_LUT_N;
            let mut idx0 = [0usize; 4];
            let mut frac = [0.0f64; 4];
            for (i, v) in v.into_iter().enumerate() {
                let t = if v.is_finite() { v.clamp(0.0, 1.0) * (n - 1) as f64 } else { 0.0 };
                idx0[i] = (t.floor() as usize).min(n - 2);
                frac[i] = t - idx0[i] as f64;
            }
            let mut acc = [0.0f64; 3];
            for corner in 0..16usize {
                let mut w = 1.0f64;
                let mut off = 0usize;
                for d in 0..4 {
                    let bit = (corner >> d) & 1;
                    w *= if bit == 1 { frac[d] } else { 1.0 - frac[d] };
                    off = off * n + idx0[d] + bit;
                }
                if w > 0.0 {
                    for ch in 0..3 {
                        acc[ch] += w * CMYK_LUT[off * 3 + ch] as f64;
                    }
                }
            }
            acc.map(|a| (a / 255.0).clamp(0.0, 1.0) as f32)
        }
        // Grid points (zero fractions), the top edge (fraction one), bytes, and invalid input.
        let mut vals: Vec<f64> = (0..=8).map(|i| i as f64 / 8.0).collect();
        vals.extend((0..=255).step_by(15).map(|b| b as f64 / 255.0));
        vals.extend([-0.5, 1.5, f64::NAN, 1e-300]);
        for &c in &vals {
            for &m in &vals {
                for &y in vals.iter().step_by(3) {
                    for &k in vals.iter().step_by(4) {
                        let got = super::cmyk_to_rgb(c, m, y, k).map(f32::to_bits);
                        assert_eq!(got, full([c, m, y, k]).map(f32::to_bits), "{c} {m} {y} {k}");
                    }
                }
            }
        }
    }

    #[test]
    fn converts_rgb_through_an_icc_lab_lookup_table() {
        use moxcms::{ColorProfile, DataColorSpace, LutDataType, LutStore, LutType, LutWarehouse, Matrix3d};

        let mut profile = ColorProfile::new_srgb();
        profile.pcs = DataColorSpace::Lab;
        profile.lut_a_to_b_perceptual = Some(LutWarehouse::Lut(LutDataType {
            num_input_channels: 3,
            num_output_channels: 3,
            num_clut_grid_points: 2,
            matrix: Matrix3d::IDENTITY,
            num_input_table_entries: 2,
            num_output_table_entries: 2,
            input_table: LutStore::Store16([0, u16::MAX].repeat(3)),
            // Map every input to neutral mid-lightness Lab.
            clut_table: LutStore::Store16([32768, 32768, 32768].repeat(8)),
            output_table: LutStore::Store16([0, u16::MAX].repeat(3)),
            lut_type: LutType::Lut16,
        }));
        let cs = parse_icc_profile(&profile.encode().unwrap(), 3).unwrap();
        for sample in [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]] {
            for channel in cs.to_rgb(&sample) {
                assert!((channel - 0.466).abs() < 0.03, "channel: {channel}");
            }
        }
    }
}

pub fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> [f32; 3] {
    use crate::cmyk_lut::{CMYK_LUT, CMYK_LUT_N};
    let n = CMYK_LUT_N;
    let span = (n - 1) as f64;
    let mut idx0 = [0usize; 4];
    // Per axis: interpolation weights for the low/high grid point, and the range of corner bits
    // whose weight can be non-zero (a zero weight contributes nothing to the sum).
    let mut wts = [[0.0f64; 2]; 4];
    let mut bits = [(0usize, 1usize); 4];
    for (i, v) in [c, m, y, k].into_iter().enumerate() {
        let t = if v.is_finite() { v.clamp(0.0, 1.0) * span } else { 0.0 };
        let i0 = (t.floor() as usize).min(n - 2);
        idx0[i] = i0;
        let frac = t - i0 as f64;
        wts[i] = [1.0 - frac, frac];
        bits[i] = (usize::from(wts[i][0] <= 0.0), usize::from(frac > 0.0));
    }
    // Corners are visited in the same order, and weights multiplied in the same order, as the
    // full 16-corner loop, so the result is bit-identical while skipping zero-weight corners.
    let mut acc = [0.0f64; 3];
    for b3 in bits[3].0..=bits[3].1 {
        for b2 in bits[2].0..=bits[2].1 {
            for b1 in bits[1].0..=bits[1].1 {
                for b0 in bits[0].0..=bits[0].1 {
                    let w = 1.0 * wts[0][b0] * wts[1][b1] * wts[2][b2] * wts[3][b3];
                    if w <= 0.0 {
                        continue;
                    }
                    let off = ((((idx0[0] + b0) * n + idx0[1] + b1) * n + idx0[2] + b2) * n)
                        + idx0[3]
                        + b3;
                    let base = off * 3;
                    acc[0] += w * CMYK_LUT[base] as f64;
                    acc[1] += w * CMYK_LUT[base + 1] as f64;
                    acc[2] += w * CMYK_LUT[base + 2] as f64;
                }
            }
        }
    }
    [
        (acc[0] / 255.0).clamp(0.0, 1.0) as f32,
        (acc[1] / 255.0).clamp(0.0, 1.0) as f32,
        (acc[2] / 255.0).clamp(0.0, 1.0) as f32,
    ]
}

/// `cmyk_to_rgb` for 8-bit samples: per byte and axis, the grid offset and interpolation
/// weights are precomputed, so a pixel costs one branch-free quadrilinear blend.
pub struct CmykByteLut {
    axes: [[(u32, f32, f32); 256]; 4],
}

impl CmykByteLut {
    /// `comp(byte, axis)` maps a sample byte to its component value (0-1) on that axis.
    pub fn new(comp: impl Fn(u8, usize) -> f64) -> Self {
        use crate::cmyk_lut::CMYK_LUT_N;
        let n = CMYK_LUT_N;
        let span = (n - 1) as f64;
        let strides = [n * n * n * 3, n * n * 3, n * 3, 3];
        let axes = std::array::from_fn(|a| {
            std::array::from_fn(|b| {
                let v = comp(b as u8, a);
                let t = if v.is_finite() { v.clamp(0.0, 1.0) * span } else { 0.0 };
                let i0 = (t.floor() as usize).min(n - 2);
                let frac = (t - i0 as f64) as f32;
                ((i0 * strides[a]) as u32, 1.0 - frac, frac)
            })
        });
        CmykByteLut { axes }
    }

    pub fn eval(&self, raw: [u8; 4]) -> [u8; 3] {
        use crate::cmyk_lut::{CMYK_LUT, CMYK_LUT_N};
        let n = CMYK_LUT_N;
        let (oc, c0, c1) = self.axes[0][raw[0] as usize];
        let (om, m0, m1) = self.axes[1][raw[1] as usize];
        let (oy, y0, y1) = self.axes[2][raw[2] as usize];
        let (ok, k0, k1) = self.axes[3][raw[3] as usize];
        let base = (oc + om + oy + ok) as usize;
        let lut = &CMYK_LUT[..];
        let mut acc = [0.0f32; 3];
        for (dc, wc) in [(0, c0), (n * n * n * 3, c1)] {
            for (dm, wm) in [(0, m0), (n * n * 3, m1)] {
                let wcm = wc * wm;
                for (dy, wy) in [(0, y0), (n * 3, y1)] {
                    let w = wcm * wy;
                    let p = base + dc + dm + dy;
                    let q = &lut[p..p + 6];
                    for ch in 0..3 {
                        acc[ch] += w * (k0 * q[ch] as f32 + k1 * q[ch + 3] as f32);
                    }
                }
            }
        }
        acc.map(|v| (v.clamp(0.0, 255.0) + 0.5) as u8)
    }
}

fn xyz_to_srgb(x: f64, y: f64, z: f64, wp: [f64; 3]) -> [f32; 3] {
    let sx = x * (0.95047 / wp[0].max(1e-6));
    let sy = y * (1.00000 / wp[1].max(1e-6));
    let sz = z * (1.08883 / wp[2].max(1e-6));
    let r_lin = 3.2406 * sx - 1.5372 * sy - 0.4986 * sz;
    let g_lin = -0.9689 * sx + 1.8758 * sy + 0.0415 * sz;
    let b_lin = 0.0557 * sx - 0.2040 * sy + 1.0570 * sz;
    let srgb = |u: f64| {
        let u = u.clamp(0.0, 1.0);
        if u <= 0.0031308 {
            12.92 * u
        } else {
            1.055 * u.powf(1.0 / 2.4) - 0.055
        }
    };
    [srgb(r_lin) as f32, srgb(g_lin) as f32, srgb(b_lin) as f32]
}

fn lab_to_rgb(l: f64, a: f64, b: f64, wp: [f64; 3]) -> [f32; 3] {
    let m = (l + 16.0) / 116.0;
    let l_val = m + a / 500.0;
    let n = m - b / 200.0;
    let g = |x: f64| {
        if x >= 6.0 / 29.0 {
            x * x * x
        } else {
            (108.0 / 841.0) * (x - 4.0 / 29.0)
        }
    };
    let x = wp[0] * g(l_val);
    let y = wp[1] * g(m);
    let z = wp[2] * g(n);
    xyz_to_srgb(x, y, z, wp)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    /// Parse a PDF blend mode name. Returns `None` for unrecognized names so `/BM [...]`
    /// arrays select the first recognized mode per ISO 32000 §11.6.3.
    pub fn try_from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Normal" | "Compatible" => BlendMode::Normal,
            "Multiply" => BlendMode::Multiply,
            "Screen" => BlendMode::Screen,
            "Overlay" => BlendMode::Overlay,
            "Darken" => BlendMode::Darken,
            "Lighten" => BlendMode::Lighten,
            "ColorDodge" => BlendMode::ColorDodge,
            "ColorBurn" => BlendMode::ColorBurn,
            "HardLight" => BlendMode::HardLight,
            "SoftLight" => BlendMode::SoftLight,
            "Difference" => BlendMode::Difference,
            "Exclusion" => BlendMode::Exclusion,
            "Hue" => BlendMode::Hue,
            "Saturation" => BlendMode::Saturation,
            "Color" => BlendMode::Color,
            "Luminosity" => BlendMode::Luminosity,
            _ => return None,
        })
    }

    pub fn from_name(name: &str) -> Self {
        Self::try_from_name(name).unwrap_or(BlendMode::Normal)
    }

    #[inline]
    pub fn apply_rgb(self, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
        match self {
            BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
            BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
            BlendMode::Color => set_lum(cs, lum(cb)),
            BlendMode::Luminosity => set_lum(cb, lum(cs)),
            _ => [
                self.apply_channel(cb[0], cs[0]),
                self.apply_channel(cb[1], cs[1]),
                self.apply_channel(cb[2], cs[2]),
            ],
        }
    }

    #[inline]
    pub fn apply_channel(self, cb: f32, cs: f32) -> f32 {
        match self {
            BlendMode::Normal => cs,
            BlendMode::Multiply => cb * cs,
            BlendMode::Screen => cb + cs - cb * cs,
            BlendMode::Overlay => hard_light(cs, cb),
            BlendMode::Darken => cb.min(cs),
            BlendMode::Lighten => cb.max(cs),
            BlendMode::ColorDodge => {
                if cb == 0.0 {
                    0.0
                } else if cs >= 1.0 {
                    1.0
                } else {
                    (cb / (1.0 - cs)).min(1.0)
                }
            }
            BlendMode::ColorBurn => {
                if cb >= 1.0 {
                    1.0
                } else if cs == 0.0 {
                    0.0
                } else {
                    1.0 - ((1.0 - cb) / cs).min(1.0)
                }
            }
            BlendMode::HardLight => hard_light(cb, cs),
            BlendMode::SoftLight => {
                if cs <= 0.5 {
                    cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
                } else {
                    let d = if cb <= 0.25 {
                        ((16.0 * cb - 12.0) * cb + 4.0) * cb
                    } else {
                        cb.sqrt()
                    };
                    cb + (2.0 * cs - 1.0) * (d - cb)
                }
            }
            BlendMode::Difference => (cb - cs).abs(),
            BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
            _ => cs,
        }
    }
}

#[inline]
fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * (2.0 * cs)
    } else {
        let s = 2.0 * cs - 1.0;
        cb + s - cb * s
    }
}

// Non-separable blend mode helpers (ISO 32000 §11.3.5.3).
#[inline]
pub fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

#[inline]
fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

#[inline]
fn clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 && (l - n).abs() > 1e-6 {
        for ch in &mut c {
            *ch = l + ((*ch - l) * l) / (l - n);
        }
    }
    if x > 1.0 && (x - l).abs() > 1e-6 {
        for ch in &mut c {
            *ch = l + ((*ch - l) * (1.0 - l)) / (x - l);
        }
    }
    c
}

#[inline]
fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

#[inline]
fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].partial_cmp(&c[b]).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = [0.0f32; 3];
    let c_min = c[idx[0]];
    let c_mid = c[idx[1]];
    let c_max = c[idx[2]];
    if c_max > c_min {
        out[idx[1]] = ((c_mid - c_min) * s) / (c_max - c_min);
        out[idx[2]] = s;
    }
    out[idx[0]] = 0.0;
    out
}

/// Composite straight RGBA source (`src_rgb`, `src_alpha`) over straight RGBA backdrop.
#[inline]
pub fn blend_pixel(
    backdrop: [f32; 4],
    src_rgb: [f32; 3],
    src_alpha: f32,
    mode: BlendMode,
) -> [f32; 4] {
    let sa = src_alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return backdrop;
    }
    let ba = backdrop[3].clamp(0.0, 1.0);
    let out_a = sa + ba * (1.0 - sa);
    if out_a <= 0.0 {
        return [0.0, 0.0, 0.0, 0.0];
    }
    if matches!(mode, BlendMode::Normal) || ba <= 0.0 {
        let inv = 1.0 / out_a;
        let k_s = sa * inv;
        let k_b = ba * (1.0 - sa) * inv;
        return [
            (src_rgb[0] * k_s + backdrop[0] * k_b).clamp(0.0, 1.0),
            (src_rgb[1] * k_s + backdrop[1] * k_b).clamp(0.0, 1.0),
            (src_rgb[2] * k_s + backdrop[2] * k_b).clamp(0.0, 1.0),
            out_a,
        ];
    }
    let cb = [backdrop[0], backdrop[1], backdrop[2]];
    let b_res = mode.apply_rgb(cb, src_rgb);
    let inv = 1.0 / out_a;
    [
        (((1.0 - sa) * ba * cb[0] + (1.0 - ba) * sa * src_rgb[0] + sa * ba * b_res[0]) * inv)
            .clamp(0.0, 1.0),
        (((1.0 - sa) * ba * cb[1] + (1.0 - ba) * sa * src_rgb[1] + sa * ba * b_res[1]) * inv)
            .clamp(0.0, 1.0),
        (((1.0 - sa) * ba * cb[2] + (1.0 - ba) * sa * src_rgb[2] + sa * ba * b_res[2]) * inv)
            .clamp(0.0, 1.0),
        out_a,
    ]
}
