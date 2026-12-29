use std::collections::HashMap;
use std::sync::Arc;

use crate::limits::{Limits, PdfError, Result};
use crate::object::{Dict, ObjRef, PdfObject};

#[derive(Debug, Clone)]
pub enum PdfFunction {
    Type0Sampled {
        domain: Vec<(f64, f64)>,
        range: Vec<(f64, f64)>,
        size: Vec<usize>,
        bits_per_sample: usize,
        encode: Vec<(f64, f64)>,
        decode: Vec<(f64, f64)>,
        samples: Vec<u8>,
    },
    Type2Exponential {
        domain: Vec<(f64, f64)>,
        range: Option<Vec<(f64, f64)>>,
        c0: Vec<f64>,
        c1: Vec<f64>,
        n: f64,
    },
    Type3Stitching {
        domain: Vec<(f64, f64)>,
        range: Option<Vec<(f64, f64)>>,
        functions: Vec<Arc<PdfFunction>>,
        bounds: Vec<f64>,
        encode: Vec<(f64, f64)>,
    },
    Type4PostScript {
        domain: Vec<(f64, f64)>,
        range: Vec<(f64, f64)>,
        program: Arc<CompiledPs>,
    },
    Array(Vec<Arc<PdfFunction>>),
}

#[derive(Debug, Clone)]
pub enum PsOp {
    Push(f64),
    PushBool(bool),
    Proc(Vec<PsOp>),
    Abs,
    Add,
    And,
    Atan,
    Bitshift,
    Ceiling,
    Copy,
    Cos,
    Cvi,
    Cvr,
    Div,
    Dup,
    Eq,
    Exch,
    Exp,
    Floor,
    Ge,
    Gt,
    Idiv,
    If,
    IfElse,
    Index,
    Le,
    Ln,
    Log,
    Lt,
    Mod,
    Mul,
    Ne,
    Neg,
    Not,
    Or,
    Pop,
    Roll,
    Round,
    Sin,
    Sqrt,
    Sub,
    Truncate,
    Xor,
}

impl PdfFunction {
    pub fn from_object(
        obj: &PdfObject,
        stream_data: Option<&[u8]>,
        limits: &Limits,
    ) -> Result<Self> {
        let mut cache = HashMap::new();
        let mut nodes = 0usize;
        Self::from_object_resolved(obj, stream_data, limits, &|_| None, &mut cache, &mut nodes, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_object_resolved(
        obj: &PdfObject,
        stream_data: Option<&[u8]>,
        limits: &Limits,
        resolve: &dyn Fn(&PdfObject) -> Option<(PdfObject, Option<Vec<u8>>)>,
        cache: &mut HashMap<ObjRef, Arc<PdfFunction>>,
        nodes: &mut usize,
        depth: usize,
    ) -> Result<Self> {
        let mut obj_cache = HashMap::new();
        Self::from_object_resolved_inner(
            obj,
            stream_data,
            limits,
            resolve,
            cache,
            &mut obj_cache,
            nodes,
            depth,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_object_resolved_inner(
        obj: &PdfObject,
        stream_data: Option<&[u8]>,
        limits: &Limits,
        resolve: &dyn Fn(&PdfObject) -> Option<(PdfObject, Option<Vec<u8>>)>,
        cache: &mut HashMap<ObjRef, Arc<PdfFunction>>,
        obj_cache: &mut HashMap<ObjRef, PdfObject>,
        nodes: &mut usize,
        depth: usize,
    ) -> Result<Self> {
        if depth > limits.max_recursion_depth {
            return Err(PdfError::LimitExceeded("function nesting depth"));
        }
        *nodes += 1;
        if *nodes > 25_000 {
            return Err(PdfError::LimitExceeded("function graph node count"));
        }
        if let PdfObject::Array(arr) = obj {
            let mut fns = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(r) = item.as_ref() {
                    if let Some(c) = cache.get(&r) {
                        fns.push(Arc::clone(c));
                        continue;
                    }
                    let (ro, sd) = resolve(item).ok_or_else(|| {
                        PdfError::FunctionError("failed to resolve function array element".to_string())
                    })?;
                    let sub = Arc::new(Self::from_object_resolved_inner(
                        &ro,
                        sd.as_deref(),
                        limits,
                        resolve,
                        cache,
                        obj_cache,
                        nodes,
                        depth + 1,
                    )?);
                    cache.insert(r, Arc::clone(&sub));
                    fns.push(sub);
                } else {
                    let sub = Arc::new(Self::from_object_resolved_inner(
                        item,
                        None,
                        limits,
                        resolve,
                        cache,
                        obj_cache,
                        nodes,
                        depth + 1,
                    )?);
                    fns.push(sub);
                }
            }
            return Ok(PdfFunction::Array(fns));
        }
        let raw_dict = obj
            .as_dict()
            .ok_or_else(|| PdfError::FunctionError("function is not a dict/stream".to_string()))?;
        // Resolve indirect references in function entries (e.g. `/Bounds 25 0 R`, `/Encode 26 0 R`),
        // memoizing resolved indirect objects to prevent O(N*M) re-parsing of shared arrays.
        let mut owned_dict = raw_dict.clone();
        for key in [
            "FunctionType", "Domain", "Range", "Size", "BitsPerSample", "Encode", "Decode", "C0",
            "C1", "N", "Functions", "Bounds",
        ] {
            if let Some(v) = raw_dict.get(key) {
                if let Some(r) = v.as_ref() {
                    if let Some(cached_obj) = obj_cache.get(&r) {
                        owned_dict.insert(key.to_string(), cached_obj.clone());
                    } else if let Some((resolved, _)) = resolve(v) {
                        if obj_cache.len() < 1024 {
                            obj_cache.insert(r, resolved.clone());
                        }
                        owned_dict.insert(key.to_string(), resolved);
                    }
                }
            }
        }
        let dict = &owned_dict;
        let ftype = dict
            .get("FunctionType")
            .and_then(|o| o.as_int())
            .ok_or_else(|| PdfError::FunctionError("missing /FunctionType".to_string()))?;
        let domain = parse_pairs(dict, "Domain")
            .ok_or_else(|| PdfError::FunctionError("missing /Domain".to_string()))?;
        let range = parse_pairs(dict, "Range");

        match ftype {
            0 => {
                let range = range
                    .ok_or_else(|| PdfError::FunctionError("Type 0 missing /Range".to_string()))?;
                let size: Vec<usize> = dict
                    .get("Size")
                    .and_then(|o| o.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_int()).map(|v| v.max(1) as usize).collect())
                    .ok_or_else(|| PdfError::FunctionError("Type 0 missing /Size".to_string()))?;
                let bps = dict
                    .get("BitsPerSample")
                    .and_then(|o| o.as_int())
                    .unwrap_or(8) as usize;
                let encode = parse_pairs(dict, "Encode").unwrap_or_else(|| {
                    size.iter().map(|&s| (0.0, (s.saturating_sub(1)) as f64)).collect()
                });
                let decode = parse_pairs(dict, "Decode").unwrap_or_else(|| range.clone());
                let samples = stream_data
                    .ok_or_else(|| PdfError::FunctionError("Type 0 missing stream data".to_string()))?
                    .to_vec();
                Ok(PdfFunction::Type0Sampled {
                    domain,
                    range,
                    size,
                    bits_per_sample: bps,
                    encode,
                    decode,
                    samples,
                })
            }
            2 => {
                let c0 = parse_f64_vec(dict, "C0").unwrap_or_else(|| vec![0.0]);
                let c1 = parse_f64_vec(dict, "C1").unwrap_or_else(|| vec![1.0]);
                let n = dict.get("N").and_then(|o| o.as_f64()).unwrap_or(1.0);
                Ok(PdfFunction::Type2Exponential {
                    domain,
                    range,
                    c0,
                    c1,
                    n,
                })
            }
            3 => {
                let funcs_arr = dict
                    .get("Functions")
                    .and_then(|o| o.as_array())
                    .ok_or_else(|| PdfError::FunctionError("Type 3 missing /Functions".to_string()))?;
                if funcs_arr.len() > 20_000 {
                    return Err(PdfError::LimitExceeded("Type 3 function count"));
                }
                let mut functions = Vec::with_capacity(funcs_arr.len().min(4096));
                for f in funcs_arr {
                    if let Some(r) = f.as_ref() {
                        if let Some(cached) = cache.get(&r) {
                            *nodes += 1;
                            if *nodes > 25_000 {
                                return Err(PdfError::LimitExceeded("function graph node count"));
                            }
                            functions.push(Arc::clone(cached));
                            continue;
                        }
                    }
                    let parsed = if let Some((res_obj, res_data)) = resolve(f) {
                        Arc::new(PdfFunction::from_object_resolved_inner(
                            &res_obj,
                            res_data.as_deref(),
                            limits,
                            resolve,
                            cache,
                            obj_cache,
                            nodes,
                            depth + 1,
                        )?)
                    } else {
                        Arc::new(PdfFunction::from_object_resolved_inner(
                            f,
                            None,
                            limits,
                            resolve,
                            cache,
                            obj_cache,
                            nodes,
                            depth + 1,
                        )?)
                    };
                    if let Some(r) = f.as_ref() {
                        cache.insert(r, Arc::clone(&parsed));
                    }
                    functions.push(parsed);
                }
                let bounds = parse_f64_vec(dict, "Bounds").unwrap_or_default();
                let encode = parse_pairs(dict, "Encode").unwrap_or_default();
                Ok(PdfFunction::Type3Stitching {
                    domain,
                    range,
                    functions,
                    bounds,
                    encode,
                })
            }
            4 => {
                let range = range
                    .ok_or_else(|| PdfError::FunctionError("Type 4 missing /Range".to_string()))?;
                let code = stream_data
                    .ok_or_else(|| PdfError::FunctionError("Type 4 missing stream".to_string()))?;
                let ops = parse_ps_program(code, limits)?;
                let program = Arc::new(compile_ps(&ops, &domain));
                Ok(PdfFunction::Type4PostScript {
                    domain,
                    range,
                    program,
                })
            }
            other => Err(PdfError::FunctionError(format!(
                "unsupported FunctionType {other}"
            ))),
        }
    }

    pub fn input_arity(&self) -> usize {
        match self {
            PdfFunction::Type0Sampled { domain, .. }
            | PdfFunction::Type2Exponential { domain, .. }
            | PdfFunction::Type3Stitching { domain, .. }
            | PdfFunction::Type4PostScript { domain, .. } => domain.len(),
            PdfFunction::Array(fns) => fns.first().map_or(1, |f| f.input_arity()),
        }
    }

    pub fn eval(&self, input: &[f64]) -> Result<Vec<f64>> {
        self.eval_with_limits(input, &Limits::default())
    }

    pub fn eval_with_limits(&self, input: &[f64], limits: &Limits) -> Result<Vec<f64>> {
        match self {
            PdfFunction::Array(fns) => {
                let mut out = Vec::with_capacity(fns.len());
                for f in fns {
                    let v = f.eval_with_limits(input, limits)?;
                    out.extend_from_slice(&v);
                }
                Ok(out)
            }
            PdfFunction::Type2Exponential {
                domain,
                range,
                c0,
                c1,
                n,
            } => {
                let (d0, d1) = domain.first().copied().unwrap_or((0.0, 1.0));
                let x = safe_clamp(input.first().copied().unwrap_or(0.0), d0, d1);
                let xn = if *n == 1.0 { x } else { x.powf(*n) };
                let out_len = c0.len().max(c1.len());
                let mut out = Vec::with_capacity(out_len);
                for i in 0..out_len {
                    let a = c0.get(i).copied().unwrap_or(0.0);
                    let b = c1.get(i).copied().unwrap_or(1.0);
                    let mut v = a + xn * (b - a);
                    if let Some(r) = range.as_ref().and_then(|rv| rv.get(i)) {
                        v = safe_clamp(v, r.0, r.1);
                    }
                    out.push(v);
                }
                Ok(out)
            }
            PdfFunction::Type3Stitching {
                domain,
                range,
                functions,
                bounds,
                encode,
            } => {
                if functions.is_empty() {
                    return Ok(Vec::new());
                }
                let (d0, d1) = domain.first().copied().unwrap_or((0.0, 1.0));
                let x = safe_clamp(input.first().copied().unwrap_or(0.0), d0, d1);
                let mut idx = 0usize;
                while idx < bounds.len() && idx + 1 < functions.len() && x >= bounds[idx] {
                    idx += 1;
                }
                let sub_lo = if idx == 0 { d0 } else { bounds[idx - 1] };
                let sub_hi = if idx < bounds.len() { bounds[idx] } else { d1 };
                let (e0, e1) = encode.get(idx).copied().unwrap_or((0.0, 1.0));
                let denom = sub_hi - sub_lo;
                let u = if denom.abs() > 1e-18 {
                    e0 + (x - sub_lo) * (e1 - e0) / denom
                } else {
                    e0
                };
                let mut out = functions[idx].eval_with_limits(&[u], limits)?;
                if let Some(rv) = range {
                    for (v, &(r0, r1)) in out.iter_mut().zip(rv.iter()) {
                        *v = v.clamp(r0, r1);
                    }
                }
                Ok(out)
            }
            PdfFunction::Type0Sampled {
                domain,
                range,
                size,
                bits_per_sample,
                encode,
                decode,
                samples,
            } => {
                let m = domain.len().min(size.len());
                let n_out = range.len();
                if m == 0 || n_out == 0 {
                    return Ok(Vec::new());
                }
                let mut coords = Vec::with_capacity(m);
                for i in 0..m {
                    let (d0, d1) = domain[i];
                    let x = safe_clamp(input.get(i).copied().unwrap_or(d0), d0, d1);
                    let (e0, e1) = encode.get(i).copied().unwrap_or((0.0, (size[i] - 1) as f64));
                    let denom = d1 - d0;
                    let t = if denom.abs() > 1e-18 {
                        e0 + (x - d0) * (e1 - e0) / denom
                    } else {
                        e0
                    };
                    coords.push(safe_clamp(t, 0.0, (size[i].saturating_sub(1)) as f64));
                }

                // 1D linear interpolation fast path; multilinear for multi-D
                if m == 1 {
                    let s0 = size[0];
                    let i0 = (coords[0].floor() as usize).min(s0.saturating_sub(1));
                    let i1 = (i0 + 1).min(s0.saturating_sub(1));
                    let frac = coords[0] - i0 as f64;
                    let mut out = Vec::with_capacity(n_out);
                    for j in 0..n_out {
                        let v0 = read_sample(samples, i0 * n_out + j, *bits_per_sample);
                        let v1 = read_sample(samples, i1 * n_out + j, *bits_per_sample);
                        let max_val = ((1u64 << (*bits_per_sample).min(32)) - 1) as f64;
                        let v = (v0 * (1.0 - frac) + v1 * frac) / max_val.max(1.0);
                        let (dec0, dec1) = decode.get(j).copied().unwrap_or(range[j]);
                        let mapped = safe_clamp(dec0 + v * (dec1 - dec0), range[j].0, range[j].1);
                        out.push(mapped);
                    }
                    return Ok(out);
                }

                // Multilinear interpolation for multi-dimensional sampled functions (ISO 32000 §7.10.2).
                let mut stride = n_out;
                let mut base_offset = 0usize;
                let mut active: Vec<(usize, f64)> = Vec::new(); // (delta_offset, frac)
                for i in 0..m {
                    let s_max = size[i].saturating_sub(1);
                    let i0 = (coords[i].floor() as usize).min(s_max);
                    let i1 = (i0 + 1).min(s_max);
                    let frac = coords[i] - i0 as f64;
                    if i1 != i0 && frac > 1e-12 && frac < 1.0 - 1e-12 && active.len() < 8 {
                        base_offset = base_offset.saturating_add(i0.saturating_mul(stride));
                        active.push((stride, frac));
                    } else {
                        let idx = (coords[i].round() as usize).min(s_max);
                        base_offset = base_offset.saturating_add(idx.saturating_mul(stride));
                    }
                    stride = stride.saturating_mul(size[i]);
                }
                let max_val = ((1u64 << (*bits_per_sample).min(32)) - 1) as f64;
                let mut acc = vec![0.0f64; n_out];
                let n_corners = 1usize << active.len();
                for mask in 0..n_corners {
                    let mut off = base_offset;
                    let mut weight = 1.0f64;
                    for (bit, &(d_off, frac)) in active.iter().enumerate() {
                        if (mask & (1 << bit)) != 0 {
                            off = off.saturating_add(d_off);
                            weight *= frac;
                        } else {
                            weight *= 1.0 - frac;
                        }
                    }
                    for j in 0..n_out {
                        acc[j] += read_sample(samples, off + j, *bits_per_sample) * weight;
                    }
                }
                let mut out = Vec::with_capacity(n_out);
                for j in 0..n_out {
                    let v = acc[j] / max_val.max(1.0);
                    let (dec0, dec1) = decode.get(j).copied().unwrap_or(range[j]);
                    out.push(safe_clamp(dec0 + v * (dec1 - dec0), range[j].0, range[j].1));
                }
                Ok(out)
            }
            PdfFunction::Type4PostScript {
                domain,
                range,
                program,
            } => {
                let mut vm = PsVm::new();
                let mut out = vec![0.0; range.len()];
                program.eval_one(domain, range, input, &mut out, &mut vm, limits)?;
                Ok(out)
            }
        }
    }

    /// Evaluate a 2-input function on a batch of points simultaneously (SIMD-friendly batch path
    /// for Type 4 shadings; falls back to scalar evaluation for other function types).
    pub fn eval_batch_2d(
        &self,
        xs: &[f64],
        ys: &[f64],
        out: &mut [[f64; 4]],
        limits: &Limits,
    ) -> Result<usize> {
        let count = xs.len().min(ys.len()).min(out.len());
        if count == 0 {
            return Ok(0);
        }
        match self {
            PdfFunction::Type4PostScript {
                domain,
                range,
                program,
            } => {
                let n_out = range.len().min(4);
                if domain.len() == 2 && program.supports_batch {
                    program.eval_batch_general(domain, range, &xs[..count], &ys[..count], &mut out[..count], limits)?;
                    return Ok(n_out);
                }
                let mut vm = PsVm::new();
                let mut tmp = [0.0f64; 4];
                for lane in 0..count {
                    program.eval_one(
                        domain,
                        range,
                        &[xs[lane], ys[lane]],
                        &mut tmp[..n_out],
                        &mut vm,
                        limits,
                    )?;
                    out[lane] = tmp;
                }
                Ok(n_out)
            }
            _ => {
                let mut n_out = 0usize;
                for lane in 0..count {
                    let v = self.eval_with_limits(&[xs[lane], ys[lane]], limits)?;
                    n_out = v.len().min(4);
                    for j in 0..n_out {
                        out[lane][j] = v[j];
                    }
                }
                Ok(n_out)
            }
        }
    }
}

#[inline]
fn safe_clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if lo <= hi {
        v.clamp(lo, hi)
    } else {
        v.clamp(hi, lo)
    }
}

fn read_sample(samples: &[u8], idx: usize, bps: usize) -> f64 {
    match bps {
        8 => samples.get(idx).copied().unwrap_or(0) as f64,
        16 => {
            let b = idx * 2;
            if b + 1 < samples.len() {
                u16::from_be_bytes([samples[b], samples[b + 1]]) as f64
            } else {
                0.0
            }
        }
        24 => {
            let b = idx * 3;
            if b + 2 < samples.len() {
                (((samples[b] as u32) << 16) | ((samples[b + 1] as u32) << 8) | (samples[b + 2] as u32)) as f64
            } else {
                0.0
            }
        }
        32 => {
            let b = idx * 4;
            if b + 3 < samples.len() {
                u32::from_be_bytes([samples[b], samples[b + 1], samples[b + 2], samples[b + 3]]) as f64
            } else {
                0.0
            }
        }
        1 | 2 | 4 => {
            let bit_pos = idx * bps;
            let byte_idx = bit_pos / 8;
            let Some(&byte) = samples.get(byte_idx) else {
                return 0.0;
            };
            let shift = 8 - bps - (bit_pos % 8);
            let mask = (1u8 << bps) - 1;
            ((byte >> shift) & mask) as f64
        }
        12 => {
            let bit_pos = idx * 12;
            let byte_idx = bit_pos / 8;
            if byte_idx + 1 >= samples.len() {
                return 0.0;
            }
            let b0 = samples[byte_idx] as u32;
            let b1 = samples[byte_idx + 1] as u32;
            let val = if (bit_pos & 7) == 0 {
                (b0 << 4) | (b1 >> 4)
            } else {
                ((b0 & 0x0F) << 8) | b1
            };
            val as f64
        }
        n if n > 0 && n <= 32 => {
            let bit_pos = idx * n;
            let mut val = 0u64;
            for k in 0..n {
                let bp = bit_pos + k;
                let bi = bp / 8;
                let bit = samples.get(bi).map(|&b| (b >> (7 - (bp & 7))) & 1).unwrap_or(0);
                val = (val << 1) | bit as u64;
            }
            val as f64
        }
        _ => samples.get(idx).copied().unwrap_or(0) as f64,
    }
}

fn parse_pairs(dict: &Dict, key: &str) -> Option<Vec<(f64, f64)>> {
    let arr = dict.get(key)?.as_array()?;
    let mut out = Vec::with_capacity(arr.len() / 2);
    let mut i = 0;
    while i + 1 < arr.len() {
        let a = arr[i].as_f64()?;
        let b = arr[i + 1].as_f64()?;
        out.push((a, b));
        i += 2;
    }
    Some(out)
}

fn parse_f64_vec(dict: &Dict, key: &str) -> Option<Vec<f64>> {
    let arr = dict.get(key)?.as_array()?;
    Some(arr.iter().filter_map(|v| v.as_f64()).collect())
}

#[derive(Debug, Clone, Copy)]
enum PsVal {
    Num(f64),
    Bool(bool),
}

impl PsVal {
    fn as_f64(self) -> f64 {
        match self {
            PsVal::Num(n) => n,
            PsVal::Bool(b) => if b { 1.0 } else { 0.0 },
        }
    }
    fn as_bool(self) -> bool {
        match self {
            PsVal::Bool(b) => b,
            PsVal::Num(n) => n != 0.0,
        }
    }
}

fn parse_ps_program(code: &[u8], limits: &Limits) -> Result<Vec<PsOp>> {
    let mut pos = 0;
    while pos < code.len() && crate::lexer::is_whitespace(code[pos]) {
        pos += 1;
    }
    if code.get(pos) == Some(&b'{') {
        pos += 1;
    }
    let mut total_tokens = 0usize;
    let (ops, _) = parse_ps_block(code, pos, limits, 0, &mut total_tokens)?;
    Ok(ops)
}

#[inline]
fn parse_ps_number(bytes: &[u8]) -> Option<f64> {
    if bytes.is_empty() {
        return None;
    }
    let b0 = bytes[0];
    if !matches!(b0, b'0'..=b'9' | b'-' | b'+' | b'.') {
        return None;
    }
    // Fast integer path for common small integers (avoids std float parser overhead on huge streams).
    if bytes.len() <= 12 {
        let mut idx = 0;
        let neg = if b0 == b'-' {
            idx = 1;
            true
        } else if b0 == b'+' {
            idx = 1;
            false
        } else {
            false
        };
        if idx < bytes.len() && bytes[idx].is_ascii_digit() {
            let mut val: i64 = 0;
            let mut all_digits = true;
            for &ch in &bytes[idx..] {
                if ch.is_ascii_digit() {
                    val = val * 10 + (ch - b'0') as i64;
                } else {
                    all_digits = false;
                    break;
                }
            }
            if all_digits {
                return Some(if neg { -val as f64 } else { val as f64 });
            }
        }
    }
    std::str::from_utf8(bytes).ok()?.parse::<f64>().ok()
}

fn parse_ps_block(
    code: &[u8],
    mut pos: usize,
    limits: &Limits,
    depth: usize,
    total_tokens: &mut usize,
) -> Result<(Vec<PsOp>, usize)> {
    if depth > limits.max_recursion_depth {
        return Err(PdfError::LimitExceeded("PS function nesting depth"));
    }
    let mut ops = Vec::new();
    while pos < code.len() {
        let b = code[pos];
        if crate::lexer::is_whitespace(b) {
            pos += 1;
            continue;
        }
        if b == b'%' {
            while pos < code.len() && !matches!(code[pos], b'\n' | b'\r') {
                pos += 1;
            }
            continue;
        }
        if b == b'{' {
            let (inner, next) = parse_ps_block(code, pos + 1, limits, depth + 1, total_tokens)?;
            ops.push(PsOp::Proc(inner));
            pos = next;
            continue;
        }
        if b == b'}' {
            return Ok((ops, pos + 1));
        }
        *total_tokens += 1;
        if *total_tokens > limits.max_ps_ops {
            return Err(PdfError::LimitExceeded("PS function length"));
        }
        let start = pos;
        while pos < code.len()
            && !crate::lexer::is_whitespace(code[pos])
            && !matches!(code[pos], b'{' | b'}' | b'%')
        {
            pos += 1;
        }
        let raw = &code[start..pos];
        if let Some(v) = parse_ps_number(raw) {
            ops.push(PsOp::Push(v));
        } else {
            let op = match raw {
                b"true" => PsOp::PushBool(true),
                b"false" => PsOp::PushBool(false),
                b"abs" => PsOp::Abs,
                b"add" => PsOp::Add,
                b"and" => PsOp::And,
                b"atan" => PsOp::Atan,
                b"bitshift" => PsOp::Bitshift,
                b"ceiling" => PsOp::Ceiling,
                b"copy" => PsOp::Copy,
                b"cos" => PsOp::Cos,
                b"cvi" => PsOp::Cvi,
                b"cvr" => PsOp::Cvr,
                b"div" => PsOp::Div,
                b"dup" => PsOp::Dup,
                b"eq" => PsOp::Eq,
                b"exch" => PsOp::Exch,
                b"exp" => PsOp::Exp,
                b"floor" => PsOp::Floor,
                b"ge" => PsOp::Ge,
                b"gt" => PsOp::Gt,
                b"idiv" => PsOp::Idiv,
                b"if" => PsOp::If,
                b"ifelse" => PsOp::IfElse,
                b"index" => PsOp::Index,
                b"le" => PsOp::Le,
                b"ln" => PsOp::Ln,
                b"log" => PsOp::Log,
                b"lt" => PsOp::Lt,
                b"mod" => PsOp::Mod,
                b"mul" => PsOp::Mul,
                b"ne" => PsOp::Ne,
                b"neg" => PsOp::Neg,
                b"not" => PsOp::Not,
                b"or" => PsOp::Or,
                b"pop" => PsOp::Pop,
                b"roll" => PsOp::Roll,
                b"round" => PsOp::Round,
                b"sin" => PsOp::Sin,
                b"sqrt" => PsOp::Sqrt,
                b"sub" => PsOp::Sub,
                b"truncate" => PsOp::Truncate,
                b"xor" => PsOp::Xor,
                _ => continue,
            };
            ops.push(op);
        }
    }
    Ok((ops, pos))
}

/// Flat compiled Type 4 PostScript bytecode program.
#[derive(Debug, Clone)]
pub struct CompiledPs {
    code: Vec<BcOp>,
    int_rec_loops: Vec<IntRecLoop>,
    ssa_loops1: Vec<SsaLoop1>,
    ssa_loops2: Vec<SsaLoop2>,
    supports_batch: bool,
}

#[derive(Debug, Clone)]
struct IntRecLoop {
    steps: Vec<IntRecStep>,
    phases: Vec<IntRecPhase>,
    max_const: u32,
}

/// Homogeneous branchless phase of integer recurrence steps for ultra-fast L1/L2 execution.
#[derive(Debug, Clone)]
enum IntRecPhase {
    /// All steps are `Add` + `Mod(p)` with constant `p, inv`. Each step is `(c, k)` (4 bytes):
    /// `c == 0` means `y*y`, `c > 0` means `y*c`.
    ConstModAdd {
        p: u32,
        inv: u64,
        inv40: u64,
        ck: Vec<(u16, u16)>,
    },
    /// All steps are `(Add | Xor)` + `And(mask)` with constant `mask`.
    /// Each step is `(c, k_with_xor_bit)` (4 bytes): bit 15 of `k` = `is_xor`.
    ConstMask {
        mask: u32,
        ck: Vec<(u16, u16)>,
    },
    /// Fallback generic slice of steps.
    Generic(Vec<IntRecStep>),
}

/// Compact 12-byte fused integer recurrence step:
/// `(x, y) -> (y, op(f(y) + k, x) mod/and m)`.
/// `kind` bits: bit0 = mul_c (0: y*y, 1: y*c), bit1 = xor (0: add, 1: xor), bit2 = mask (0: mod, 1: and).
#[derive(Debug, Clone, Copy)]
struct IntRecStep {
    c: u16,
    k: u16,
    p: u16,
    kind: u8,
    inv: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SsaOp {
    Const(u8, f64),
    Add(u8, u8, u8),
    Sub(u8, u8, u8),
    Mul(u8, u8, u8),
    Div(u8, u8, u8),
    Sq(u8, u8),
    Abs(u8, u8),
    Neg(u8, u8),
    Sqrt(u8, u8),
    SinDeg(u8, u8),
    CosDeg(u8, u8),
    AddConst(u8, u8, f64),
    MulConst(u8, u8, f64),
    DivConst(u8, u8, f64),
}

#[derive(Debug, Clone, Copy)]
enum SsaCmp {
    LtConst(u8, f64),
    LeConst(u8, f64),
    GtConst(u8, f64),
    GeConst(u8, f64),
    Lt(u8, u8),
    Le(u8, u8),
    Gt(u8, u8),
    Ge(u8, u8),
    Eq(u8, u8),
    Ne(u8, u8),
}

#[derive(Debug, Clone)]
struct SsaUnit {
    guard_ops: Vec<SsaOp>,
    guard_cmp: SsaCmp,
    body_ops: Vec<SsaOp>,
    /// Pairs `(slot_idx, src_reg)` for modified window slots.
    writebacks: Vec<(u8, u8)>,
}

#[derive(Debug, Clone)]
struct SsaLoop1 {
    count: usize,
    window: usize,
    unit: SsaUnit,
    /// Pure integer affine counters `(slot, delta)` never read by guard/state.
    counters: Vec<(u8, f64)>,
    /// Non-counter modified window slots checked by Brent's cycle detector.
    state_regs: Vec<u8>,
}

#[derive(Debug, Clone)]
struct SsaLoop2 {
    count: usize,
    window: usize,
    u1: SsaUnit,
    u2: SsaUnit,
    counters: Vec<(u8, f64)>,
    state_regs: Vec<u8>,
    early_exit_on_g1_false: bool,
}

#[derive(Debug, Clone, Copy)]
enum BcOp {
    Push(f64),
    PushBool(bool),
    Jump(u32),
    JumpIfFalse(u32),
    // Compiled loop super-instructions
    IntRecLoop(u16),
    RepeatSsa1(u16),
    RepeatSsa2(u16),
    // Peephole-fused common operations
    AddConst(f64),
    MulConst(f64),
    DivConst(f64),
    ModConst(i64, u64), // (divisor > 0, floor(2^32 / divisor))
    AndConst(i64),
    LtConst(f64),
    GtConst(f64),
    LeConst(f64),
    GeConst(f64),
    Sq,
    DupSq,
    DupMulConst(f64),
    ExchSub,
    Copy2,
    CopyConst(u8),
    IndexConst(usize),
    Roll3Down,
    Roll3Up,
    Roll3DownAdd,
    Roll3DownXor,
    RollConst(u8, u8), // (n, normalized right-shift in 1..n)
    // Standard Type 4 PostScript operators
    Abs,
    Add,
    And,
    Atan,
    Bitshift,
    Ceiling,
    Copy,
    Cos,
    Cvi,
    Cvr,
    Div,
    Dup,
    Eq,
    Exch,
    Exp,
    Floor,
    Ge,
    Gt,
    Idiv,
    Index,
    Le,
    Ln,
    Log,
    Lt,
    Mod,
    Mul,
    Ne,
    Neg,
    Not,
    Or,
    Pop,
    Roll,
    Round,
    Sin,
    Sqrt,
    Sub,
    Truncate,
    Xor,
}

impl BcOp {
    #[inline]
    fn eq_exact(self, other: Self) -> bool {
        use BcOp::*;
        match (self, other) {
            (Push(a), Push(b))
            | (AddConst(a), AddConst(b))
            | (MulConst(a), MulConst(b))
            | (DivConst(a), DivConst(b))
            | (LtConst(a), LtConst(b))
            | (GtConst(a), GtConst(b))
            | (LeConst(a), LeConst(b))
            | (GeConst(a), GeConst(b))
            | (DupMulConst(a), DupMulConst(b)) => a.to_bits() == b.to_bits(),
            (PushBool(a), PushBool(b)) => a == b,
            (Jump(a), Jump(b)) | (JumpIfFalse(a), JumpIfFalse(b)) => a == b,
            (IntRecLoop(a), IntRecLoop(b))
            | (RepeatSsa1(a), RepeatSsa1(b))
            | (RepeatSsa2(a), RepeatSsa2(b)) => a == b,
            (ModConst(a, _), ModConst(b, _)) | (AndConst(a), AndConst(b)) => a == b,
            (IndexConst(a), IndexConst(b)) => a == b,
            (CopyConst(a), CopyConst(b)) => a == b,
            (RollConst(a1, a2), RollConst(b1, b2)) => a1 == b1 && a2 == b2,
            _ => std::mem::discriminant(&self) == std::mem::discriminant(&other),
        }
    }
}

struct PsVm {
    vals: Vec<PsVal>,
}

impl PsVm {
    fn new() -> Self {
        Self {
            vals: Vec::with_capacity(64),
        }
    }
}

fn compile_ps(ops: &[PsOp], _domain: &[(f64, f64)]) -> CompiledPs {
    let mut code: Vec<BcOp> = Vec::with_capacity(ops.len());
    emit_block(ops, &mut code);

    let mut int_rec_loops: Vec<IntRecLoop> = Vec::new();
    code = extract_int_rec_loops(code, &mut int_rec_loops);

    let mut ssa_loops1: Vec<SsaLoop1> = Vec::new();
    let mut ssa_loops2: Vec<SsaLoop2> = Vec::new();
    code = reroll_guarded_loops(code, &mut ssa_loops1, &mut ssa_loops2);

    optimize_guard_skips(&mut code);

    let supports_batch = !int_rec_loops.is_empty()
        || !ssa_loops1.is_empty()
        || !ssa_loops2.is_empty()
        || !code.iter().any(|op| {
            matches!(
                op,
                BcOp::Jump(_)
                    | BcOp::JumpIfFalse(_)
                    | BcOp::Copy
                    | BcOp::Index
                    | BcOp::Roll
                    | BcOp::PushBool(_)
            )
        });

    CompiledPs {
        code,
        int_rec_loops,
        ssa_loops1,
        ssa_loops2,
        supports_batch,
    }
}

/// Fixed-point peephole canonicalizer within the current basic block `code[block_start..]`.
/// Normalizes commutative, stack-manipulation, neutral, and negated-comparison idioms to
/// a canonical bytecode form so downstream loop/recurrence passes recognize equivalent code.
fn push_peephole(code: &mut Vec<BcOp>, block_start: usize, mut op: BcOp) {
    loop {
        // Strip neutral no-ops.
        match op {
            BcOp::Cvr => return,
            BcOp::AddConst(c) if c == 0.0 => return,
            BcOp::MulConst(c) if c == 1.0 => return,
            BcOp::DivConst(c) if c == 1.0 => return,
            BcOp::DupMulConst(c) if c == 1.0 => {
                op = BcOp::Dup;
                continue;
            }
            _ => {}
        }

        let n = code.len();
        if n <= block_start {
            code.push(op);
            return;
        }

        // 2-deep patterns before 1-deep patterns.
        if n >= block_start + 2 {
            match (code[n - 2], code[n - 1], op) {
                (BcOp::Push(cnt), BcOp::Push(j), BcOp::Roll)
                    if cnt.is_finite()
                        && j.is_finite()
                        && cnt.fract() == 0.0
                        && j.fract() == 0.0
                        && cnt >= 1.0
                        && cnt <= 32.0 =>
                {
                    let cn = cnt as isize;
                    let cj = j as isize;
                    let shift = (((cj % cn) + cn) % cn) as u8;
                    code.truncate(n - 2);
                    if shift == 0 {
                        return;
                    }
                    op = match (cn as u8, shift) {
                        (2, 1) => BcOp::Exch,
                        (3, 2) => BcOp::Roll3Down,
                        (3, 1) => BcOp::Roll3Up,
                        (m, s) => BcOp::RollConst(m, s),
                    };
                    continue;
                }
                (BcOp::Push(c), BcOp::Exch, BcOp::Lt) => {
                    code.truncate(n - 2);
                    op = BcOp::GtConst(c);
                    continue;
                }
                (BcOp::Push(c), BcOp::Exch, BcOp::Le) => {
                    code.truncate(n - 2);
                    op = BcOp::GeConst(c);
                    continue;
                }
                (BcOp::Push(c), BcOp::Exch, BcOp::Gt) => {
                    code.truncate(n - 2);
                    op = BcOp::LtConst(c);
                    continue;
                }
                (BcOp::Push(c), BcOp::Exch, BcOp::Ge) => {
                    code.truncate(n - 2);
                    op = BcOp::LeConst(c);
                    continue;
                }
                _ => {}
            }
        }

        // 1-deep patterns.
        match (code[n - 1], op) {
            (BcOp::Push(_), BcOp::Pop) | (BcOp::Dup, BcOp::Pop) => {
                code.pop();
                return;
            }
            (BcOp::Dup, BcOp::Exch) => {
                return;
            }
            (BcOp::Exch, BcOp::Exch) => {
                code.pop();
                return;
            }
            (
                BcOp::Exch,
                BcOp::Add | BcOp::Mul | BcOp::Eq | BcOp::Ne | BcOp::And | BcOp::Or | BcOp::Xor,
            ) => {
                code.pop();
                continue;
            }
            (BcOp::Exch, BcOp::Sub) => {
                code.pop();
                op = BcOp::ExchSub;
                continue;
            }
            (BcOp::Sub, BcOp::Neg) => {
                code.pop();
                op = BcOp::ExchSub;
                continue;
            }
            (BcOp::ExchSub, BcOp::Neg) => {
                code.pop();
                op = BcOp::Sub;
                continue;
            }
            (BcOp::Neg, BcOp::Neg) => {
                code.pop();
                return;
            }
            (BcOp::Dup, BcOp::Mul) => {
                code.pop();
                op = BcOp::Sq;
                continue;
            }
            (BcOp::Dup, BcOp::Sq) => {
                code.pop();
                op = BcOp::DupSq;
                continue;
            }
            (BcOp::Push(c), BcOp::Add) => {
                code.pop();
                op = BcOp::AddConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Sub) => {
                code.pop();
                op = BcOp::AddConst(-c);
                continue;
            }
            (BcOp::AddConst(a), BcOp::AddConst(b)) => {
                code.pop();
                op = BcOp::AddConst(a + b);
                continue;
            }
            (BcOp::Push(c), BcOp::Mul) => {
                code.pop();
                op = BcOp::MulConst(c);
                continue;
            }
            (BcOp::Dup, BcOp::MulConst(c)) => {
                code.pop();
                op = BcOp::DupMulConst(c);
                continue;
            }
            (BcOp::MulConst(a), BcOp::MulConst(b)) => {
                code.pop();
                op = BcOp::MulConst(a * b);
                continue;
            }
            (BcOp::Push(c), BcOp::Div) if c != 0.0 => {
                code.pop();
                op = BcOp::DivConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Mod)
                if c.is_finite() && c.fract() == 0.0 && c >= 1.0 && c < (i32::MAX as f64) =>
            {
                let p = c as i64;
                let inv = (1u64 << 32) / (p as u64);
                code.pop();
                op = BcOp::ModConst(p, inv);
                continue;
            }
            (BcOp::Push(c), BcOp::And) if c.is_finite() && c.fract() == 0.0 => {
                code.pop();
                op = BcOp::AndConst(c as i64);
                continue;
            }
            (BcOp::Push(c), BcOp::Lt) => {
                code.pop();
                op = BcOp::LtConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Gt) => {
                code.pop();
                op = BcOp::GtConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Le) => {
                code.pop();
                op = BcOp::LeConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Ge) => {
                code.pop();
                op = BcOp::GeConst(c);
                continue;
            }
            (BcOp::GeConst(c), BcOp::Not) => {
                code.pop();
                op = BcOp::LtConst(c);
                continue;
            }
            (BcOp::LtConst(c), BcOp::Not) => {
                code.pop();
                op = BcOp::GeConst(c);
                continue;
            }
            (BcOp::LeConst(c), BcOp::Not) => {
                code.pop();
                op = BcOp::GtConst(c);
                continue;
            }
            (BcOp::GtConst(c), BcOp::Not) => {
                code.pop();
                op = BcOp::LeConst(c);
                continue;
            }
            (BcOp::Push(c), BcOp::Copy)
                if c.is_finite() && c.fract() == 0.0 && c >= 0.0 && c <= 32.0 =>
            {
                code.pop();
                let k = c as u8;
                if k == 0 {
                    return;
                }
                op = match k {
                    1 => BcOp::Dup,
                    2 => BcOp::Copy2,
                    _ => BcOp::CopyConst(k),
                };
                continue;
            }
            (BcOp::Push(c), BcOp::Index)
                if c.is_finite() && c.fract() == 0.0 && c >= 0.0 && c <= 32.0 =>
            {
                code.pop();
                let idx = c as usize;
                op = if idx == 0 {
                    BcOp::Dup
                } else {
                    BcOp::IndexConst(idx)
                };
                continue;
            }
            (BcOp::Roll3Down, BcOp::Add) => {
                code.pop();
                op = BcOp::Roll3DownAdd;
                continue;
            }
            (BcOp::Roll3Down, BcOp::Xor) => {
                code.pop();
                op = BcOp::Roll3DownXor;
                continue;
            }
            _ => {
                code.push(op);
                return;
            }
        }
    }
}

fn emit_block(ops: &[PsOp], code: &mut Vec<BcOp>) {
    let mut pending_procs: Vec<&[PsOp]> = Vec::new();
    let mut block_start = code.len();
    for op in ops {
        match op {
            PsOp::Proc(p) => pending_procs.push(p.as_slice()),
            PsOp::If => {
                let proc = pending_procs.pop();
                let j_idx = code.len();
                code.push(BcOp::JumpIfFalse(0));
                if let Some(p) = proc {
                    emit_block(p, code);
                }
                let end_pc = code.len() as u32;
                code[j_idx] = BcOp::JumpIfFalse(end_pc);
                block_start = code.len();
            }
            PsOp::IfElse => {
                let p_false = pending_procs.pop();
                let p_true = pending_procs.pop();
                let j_false_idx = code.len();
                code.push(BcOp::JumpIfFalse(0));
                if let Some(p) = p_true {
                    emit_block(p, code);
                }
                let j_end_idx = code.len();
                code.push(BcOp::Jump(0));
                let else_pc = code.len() as u32;
                code[j_false_idx] = BcOp::JumpIfFalse(else_pc);
                if let Some(p) = p_false {
                    emit_block(p, code);
                }
                let end_pc = code.len() as u32;
                code[j_end_idx] = BcOp::Jump(end_pc);
                block_start = code.len();
            }
            PsOp::Push(v) => push_peephole(code, block_start, BcOp::Push(*v)),
            PsOp::PushBool(b) => push_peephole(code, block_start, BcOp::PushBool(*b)),
            PsOp::Abs => push_peephole(code, block_start, BcOp::Abs),
            PsOp::Add => push_peephole(code, block_start, BcOp::Add),
            PsOp::And => push_peephole(code, block_start, BcOp::And),
            PsOp::Atan => push_peephole(code, block_start, BcOp::Atan),
            PsOp::Bitshift => push_peephole(code, block_start, BcOp::Bitshift),
            PsOp::Ceiling => push_peephole(code, block_start, BcOp::Ceiling),
            PsOp::Copy => push_peephole(code, block_start, BcOp::Copy),
            PsOp::Cos => push_peephole(code, block_start, BcOp::Cos),
            PsOp::Cvi => push_peephole(code, block_start, BcOp::Cvi),
            PsOp::Cvr => push_peephole(code, block_start, BcOp::Cvr),
            PsOp::Div => push_peephole(code, block_start, BcOp::Div),
            PsOp::Dup => push_peephole(code, block_start, BcOp::Dup),
            PsOp::Eq => push_peephole(code, block_start, BcOp::Eq),
            PsOp::Exch => push_peephole(code, block_start, BcOp::Exch),
            PsOp::Exp => push_peephole(code, block_start, BcOp::Exp),
            PsOp::Floor => push_peephole(code, block_start, BcOp::Floor),
            PsOp::Ge => push_peephole(code, block_start, BcOp::Ge),
            PsOp::Gt => push_peephole(code, block_start, BcOp::Gt),
            PsOp::Idiv => push_peephole(code, block_start, BcOp::Idiv),
            PsOp::Index => push_peephole(code, block_start, BcOp::Index),
            PsOp::Le => push_peephole(code, block_start, BcOp::Le),
            PsOp::Ln => push_peephole(code, block_start, BcOp::Ln),
            PsOp::Log => push_peephole(code, block_start, BcOp::Log),
            PsOp::Lt => push_peephole(code, block_start, BcOp::Lt),
            PsOp::Mod => push_peephole(code, block_start, BcOp::Mod),
            PsOp::Mul => push_peephole(code, block_start, BcOp::Mul),
            PsOp::Ne => push_peephole(code, block_start, BcOp::Ne),
            PsOp::Neg => push_peephole(code, block_start, BcOp::Neg),
            PsOp::Not => push_peephole(code, block_start, BcOp::Not),
            PsOp::Or => push_peephole(code, block_start, BcOp::Or),
            PsOp::Pop => push_peephole(code, block_start, BcOp::Pop),
            PsOp::Roll => push_peephole(code, block_start, BcOp::Roll),
            PsOp::Round => push_peephole(code, block_start, BcOp::Round),
            PsOp::Sin => push_peephole(code, block_start, BcOp::Sin),
            PsOp::Sqrt => push_peephole(code, block_start, BcOp::Sqrt),
            PsOp::Sub => push_peephole(code, block_start, BcOp::Sub),
            PsOp::Truncate => push_peephole(code, block_start, BcOp::Truncate),
            PsOp::Xor => push_peephole(code, block_start, BcOp::Xor),
        }
    }
}

fn count_jump_targets(code: &[BcOp]) -> Vec<u32> {
    let mut counts = vec![0u32; code.len() + 1];
    for &op in code {
        match op {
            BcOp::Jump(t) | BcOp::JumpIfFalse(t) => {
                if (t as usize) <= code.len() {
                    counts[t as usize] = counts[t as usize].saturating_add(1);
                }
            }
            _ => {}
        }
    }
    counts
}

fn remap_jumps(code: &mut [BcOp], old_to_new: &[usize]) {
    for op in code.iter_mut() {
        match op {
            BcOp::Jump(t) => {
                if let Some(&nt) = old_to_new.get(*t as usize) {
                    *t = nt as u32;
                }
            }
            BcOp::JumpIfFalse(t) => {
                if let Some(&nt) = old_to_new.get(*t as usize) {
                    *t = nt as u32;
                }
            }
            _ => {}
        }
    }
}

#[inline]
fn match_int_rec_step(code: &[BcOp], i: usize) -> Option<(IntRecStep, usize)> {
    let mut pos = i;
    let (is_mul, c) = match *code.get(pos)? {
        BcOp::DupSq => {
            pos += 1;
            (false, 0u32)
        }
        BcOp::DupMulConst(cv)
            if cv.is_finite() && cv.fract() == 0.0 && cv >= 0.0 && cv <= 65535.0 =>
        {
            pos += 1;
            (true, cv as u32)
        }
        _ => return None,
    };
    let k = match code.get(pos).copied() {
        Some(BcOp::AddConst(kv))
            if kv.is_finite() && kv.fract() == 0.0 && kv >= 0.0 && kv <= 65535.0 =>
        {
            pos += 1;
            kv as u32
        }
        _ => 0u32,
    };
    let is_xor = match *code.get(pos)? {
        BcOp::Roll3DownAdd => {
            pos += 1;
            false
        }
        BcOp::Roll3DownXor => {
            pos += 1;
            true
        }
        _ => return None,
    };
    let (is_mask, p, inv) = match *code.get(pos)? {
        BcOp::ModConst(pv, inv) if pv >= 2 && pv <= 65535 => {
            pos += 1;
            if (pv & (pv - 1)) == 0 {
                // For non-negative integers, `v mod 2^k == v & (2^k - 1)`.
                (true, (pv - 1) as u16, inv as u32)
            } else {
                (false, pv as u16, inv as u32)
            }
        }
        BcOp::AndConst(m) if m >= 0 && m <= 65535 => {
            pos += 1;
            (true, m as u16, 0u32)
        }
        _ => return None,
    };
    let kind = (is_mul as u8) | ((is_xor as u8) << 1) | ((is_mask as u8) << 2);
    Some((
        IntRecStep {
            c: c as u16,
            k: k as u16,
            p,
            kind,
            inv,
        },
        pos,
    ))
}

/// Peephole compiler pass: fuses long runs of 3-to-2 integer recurrence steps into a single
/// compact `BcOp::IntRecLoop` executed by a tiled vectorizable kernel.
fn extract_int_rec_loops(code: Vec<BcOp>, loops: &mut Vec<IntRecLoop>) -> Vec<BcOp> {
    let n = code.len();
    if n < 16 {
        return code;
    }
    let target_counts = count_jump_targets(&code);
    let mut out = Vec::with_capacity(n);
    let mut old_to_new = vec![0usize; n + 1];
    let mut i = 0usize;
    let mut changed = false;

    while i < n {
        old_to_new[i] = out.len();
        if loops.len() < (u16::MAX as usize) {
            if let Some((first_step, mut next_pos)) = match_int_rec_step(&code, i) {
                let mut steps = vec![first_step];
                let mut max_const = (first_step.c as u32)
                    .max(first_step.k as u32)
                    .max(first_step.p as u32);
                while next_pos < n && target_counts[next_pos] == 0 {
                    if let Some((st, np)) = match_int_rec_step(&code, next_pos) {
                        if (next_pos + 1..np).any(|p| target_counts[p] != 0) {
                            break;
                        }
                        max_const = max_const
                            .max(st.c as u32)
                            .max(st.k as u32)
                            .max(st.p as u32);
                        steps.push(st);
                        next_pos = np;
                    } else {
                        break;
                    }
                }
                if steps.len() >= 4 {
                    let phases = build_int_rec_phases(&steps);
                    let loop_id = loops.len() as u16;
                    loops.push(IntRecLoop {
                        steps,
                        phases,
                        max_const,
                    });
                    let new_pc = out.len();
                    for k in i..next_pos {
                        old_to_new[k] = new_pc;
                    }
                    out.push(BcOp::IntRecLoop(loop_id));
                    i = next_pos;
                    changed = true;
                    continue;
                }
            }
        }
        out.push(code[i]);
        i += 1;
    }
    old_to_new[n] = out.len();
    if changed {
        remap_jumps(&mut out, &old_to_new);
    }
    out
}

/// Check if `slice` is a pure guard that leaves all existing stack entries untouched
/// and pushes exactly +1 value onto the stack.
fn is_pure_guard(slice: &[BcOp]) -> bool {
    if slice.is_empty() || slice.len() > 24 {
        return false;
    }
    let mut delta: isize = 0;
    for &op in slice {
        let (pop, push, reads_only_above) = match op {
            BcOp::Copy2 => (0, 2, true),
            BcOp::Dup | BcOp::DupSq | BcOp::DupMulConst(_) | BcOp::IndexConst(_) => (0, 1, true),
            BcOp::Push(_) | BcOp::PushBool(_) => (0, 1, true),
            BcOp::Sq
            | BcOp::Abs
            | BcOp::Neg
            | BcOp::Not
            | BcOp::Sqrt
            | BcOp::Sin
            | BcOp::Cos
            | BcOp::AddConst(_)
            | BcOp::MulConst(_)
            | BcOp::DivConst(_)
            | BcOp::LtConst(_)
            | BcOp::GtConst(_)
            | BcOp::LeConst(_)
            | BcOp::GeConst(_) => (1, 1, false),
            BcOp::Exch => (2, 2, false),
            BcOp::Add
            | BcOp::Sub
            | BcOp::ExchSub
            | BcOp::Mul
            | BcOp::Div
            | BcOp::Lt
            | BcOp::Gt
            | BcOp::Le
            | BcOp::Ge
            | BcOp::Eq
            | BcOp::Ne
            | BcOp::And
            | BcOp::Or => (2, 1, false),
            _ => return false,
        };
        if !reads_only_above && delta < pop {
            return false;
        }
        delta = delta - pop + push;
    }
    delta == 1
}

fn match_guarded_block(code: &[BcOp], target_counts: &[u32], start: usize) -> Option<(usize, usize)> {
    let n = code.len();
    let max_jif = (start + 24).min(n);
    for jif in (start + 1)..max_jif {
        if target_counts[jif] != 0 {
            return None;
        }
        match code[jif] {
            BcOp::Jump(_) => return None,
            BcOp::JumpIfFalse(end_u32) => {
                let end = end_u32 as usize;
                if end <= jif + 1 || end > n || end - jif > 64 {
                    return None;
                }
                if !is_pure_guard(&code[start..jif]) {
                    return None;
                }
                for p in (jif + 1)..end {
                    if target_counts[p] != 0
                        || matches!(
                            code[p],
                            BcOp::Jump(_)
                                | BcOp::JumpIfFalse(_)
                                | BcOp::IntRecLoop(_)
                                | BcOp::RepeatSsa1(_)
                                | BcOp::RepeatSsa2(_)
                        )
                    {
                        return None;
                    }
                }
                return Some((jif, end));
            }
            _ => {}
        }
    }
    None
}

fn slices_equal(a: &[BcOp], b: &[BcOp]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(&x, &y)| x.eq_exact(y))
}

fn blocks_equal(code: &[BcOp], a: (usize, usize, usize), b: (usize, usize, usize)) -> bool {
    slices_equal(&code[a.0..a.1], &code[b.0..b.1])
        && slices_equal(&code[a.1 + 1..a.2], &code[b.1 + 1..b.2])
}

/// Measure the required stack window depth for a sequence of bytecode ops, and verify
/// net stack delta matches `expected_delta`.
fn measure_window(slices: &[(&[BcOp], isize)]) -> Option<usize> {
    const BASE: usize = 16;
    let mut min_touched = BASE;
    for &(slice, expected_delta) in slices {
        let mut sp = BASE;
        for &op in slice {
            match op {
                BcOp::Push(_) => sp += 1,
                BcOp::Dup | BcOp::DupSq | BcOp::DupMulConst(_) => {
                    if sp == 0 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 1);
                    sp += 1;
                }
                BcOp::Pop => {
                    if sp == 0 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 1);
                    sp -= 1;
                }
                BcOp::Exch => {
                    if sp < 2 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 2);
                }
                BcOp::Copy2 => {
                    if sp < 2 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 2);
                    sp += 2;
                }
                BcOp::CopyConst(k) => {
                    let ku = k as usize;
                    if sp < ku {
                        return None;
                    }
                    min_touched = min_touched.min(sp - ku);
                    sp += ku;
                }
                BcOp::IndexConst(idx) => {
                    if sp <= idx {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 1 - idx);
                    sp += 1;
                }
                BcOp::Roll3Down | BcOp::Roll3Up => {
                    if sp < 3 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 3);
                }
                BcOp::Roll3DownAdd => {
                    if sp < 3 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 3);
                    sp -= 1;
                }
                BcOp::RollConst(cnt, _) => {
                    let cu = cnt as usize;
                    if sp < cu {
                        return None;
                    }
                    min_touched = min_touched.min(sp - cu);
                }
                BcOp::Sq
                | BcOp::Abs
                | BcOp::Neg
                | BcOp::Sqrt
                | BcOp::Sin
                | BcOp::Cos
                | BcOp::AddConst(_)
                | BcOp::MulConst(_)
                | BcOp::DivConst(_)
                | BcOp::LtConst(_)
                | BcOp::LeConst(_)
                | BcOp::GtConst(_)
                | BcOp::GeConst(_) => {
                    if sp == 0 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 1);
                }
                BcOp::Add
                | BcOp::Sub
                | BcOp::ExchSub
                | BcOp::Mul
                | BcOp::Div
                | BcOp::Lt
                | BcOp::Le
                | BcOp::Gt
                | BcOp::Ge
                | BcOp::Eq
                | BcOp::Ne => {
                    if sp < 2 {
                        return None;
                    }
                    min_touched = min_touched.min(sp - 2);
                    sp -= 1;
                }
                _ => return None,
            }
        }
        if (sp as isize) - (BASE as isize) != expected_delta {
            return None;
        }
    }
    let window = BASE - min_touched;
    if window == 0 || window > 16 {
        return None;
    }
    Some(window)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CseKey {
    Const(u64),
    Add(u8, u8),
    Sub(u8, u8),
    Mul(u8, u8),
    Div(u8, u8),
    Sq(u8),
    Abs(u8),
    Neg(u8),
    Sqrt(u8),
    SinDeg(u8),
    CosDeg(u8),
    AddConst(u8, u64),
    MulConst(u8, u64),
    DivConst(u8, u64),
}

struct SsaBuilder {
    next_reg: u8,
    cse: HashMap<CseKey, u8>,
}

impl SsaBuilder {
    fn new(window: usize) -> Self {
        Self {
            next_reg: window as u8,
            cse: HashMap::new(),
        }
    }

    fn emit(&mut self, ops: &mut Vec<SsaOp>, key: CseKey, make: impl FnOnce(u8) -> SsaOp) -> Option<u8> {
        if let Some(&r) = self.cse.get(&key) {
            return Some(r);
        }
        if self.next_reg >= 32 {
            return None;
        }
        let d = self.next_reg;
        self.next_reg += 1;
        ops.push(make(d));
        self.cse.insert(key, d);
        Some(d)
    }

    fn lower_ops(
        &mut self,
        bc: &[BcOp],
        sym: &mut Vec<u8>,
        ops: &mut Vec<SsaOp>,
        allow_final_cmp: bool,
    ) -> Option<Option<SsaCmp>> {
        let mut final_cmp: Option<SsaCmp> = None;
        for (idx, &op) in bc.iter().enumerate() {
            let is_last = idx + 1 == bc.len();
            match op {
                BcOp::Push(c) => {
                    let r = self.emit(ops, CseKey::Const(c.to_bits()), |d| SsaOp::Const(d, c))?;
                    sym.push(r);
                }
                BcOp::Dup => {
                    let top = *sym.last()?;
                    sym.push(top);
                }
                BcOp::Pop => {
                    sym.pop()?;
                }
                BcOp::Exch => {
                    let n = sym.len();
                    if n < 2 {
                        return None;
                    }
                    sym.swap(n - 1, n - 2);
                }
                BcOp::Copy2 => {
                    let n = sym.len();
                    if n < 2 {
                        return None;
                    }
                    let a = sym[n - 2];
                    let b = sym[n - 1];
                    sym.push(a);
                    sym.push(b);
                }
                BcOp::CopyConst(k) => {
                    let ku = k as usize;
                    let n = sym.len();
                    if n < ku {
                        return None;
                    }
                    for j in (n - ku)..n {
                        let v = sym[j];
                        sym.push(v);
                    }
                }
                BcOp::IndexConst(k) => {
                    let n = sym.len();
                    if k >= n {
                        return None;
                    }
                    let v = sym[n - 1 - k];
                    sym.push(v);
                }
                BcOp::Roll3Down => {
                    let n = sym.len();
                    if n < 3 {
                        return None;
                    }
                    let a = sym[n - 3];
                    sym[n - 3] = sym[n - 2];
                    sym[n - 2] = sym[n - 1];
                    sym[n - 1] = a;
                }
                BcOp::Roll3Up => {
                    let n = sym.len();
                    if n < 3 {
                        return None;
                    }
                    let c = sym[n - 1];
                    sym[n - 1] = sym[n - 2];
                    sym[n - 2] = sym[n - 3];
                    sym[n - 3] = c;
                }
                BcOp::Roll3DownAdd => {
                    let n = sym.len();
                    if n < 3 {
                        return None;
                    }
                    let a = sym[n - 3];
                    let b = sym[n - 2];
                    let c = sym[n - 1];
                    sym[n - 3] = b;
                    let (lo, hi) = if c <= a { (c, a) } else { (a, c) };
                    let r = self.emit(ops, CseKey::Add(lo, hi), |d| SsaOp::Add(d, c, a))?;
                    sym[n - 2] = r;
                    sym.pop();
                }
                BcOp::RollConst(cnt, shift) => {
                    let cu = cnt as usize;
                    let n = sym.len();
                    if n < cu {
                        return None;
                    }
                    sym[n - cu..].rotate_right(shift as usize);
                }
                BcOp::Sq => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Sq(a), |d| SsaOp::Sq(d, a))?;
                    sym.push(r);
                }
                BcOp::DupSq => {
                    let a = *sym.last()?;
                    let r = self.emit(ops, CseKey::Sq(a), |d| SsaOp::Sq(d, a))?;
                    sym.push(r);
                }
                BcOp::DupMulConst(c) => {
                    let a = *sym.last()?;
                    let r = self.emit(ops, CseKey::MulConst(a, c.to_bits()), |d| SsaOp::MulConst(d, a, c))?;
                    sym.push(r);
                }
                BcOp::Abs => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Abs(a), |d| SsaOp::Abs(d, a))?;
                    sym.push(r);
                }
                BcOp::Neg => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Neg(a), |d| SsaOp::Neg(d, a))?;
                    sym.push(r);
                }
                BcOp::Sqrt => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Sqrt(a), |d| SsaOp::Sqrt(d, a))?;
                    sym.push(r);
                }
                BcOp::Sin => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::SinDeg(a), |d| SsaOp::SinDeg(d, a))?;
                    sym.push(r);
                }
                BcOp::Cos => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::CosDeg(a), |d| SsaOp::CosDeg(d, a))?;
                    sym.push(r);
                }
                BcOp::AddConst(c) => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::AddConst(a, c.to_bits()), |d| SsaOp::AddConst(d, a, c))?;
                    sym.push(r);
                }
                BcOp::MulConst(c) => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::MulConst(a, c.to_bits()), |d| SsaOp::MulConst(d, a, c))?;
                    sym.push(r);
                }
                BcOp::DivConst(c) => {
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::DivConst(a, c.to_bits()), |d| SsaOp::DivConst(d, a, c))?;
                    sym.push(r);
                }
                BcOp::Add => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    let r = self.emit(ops, CseKey::Add(lo, hi), |d| SsaOp::Add(d, a, b))?;
                    sym.push(r);
                }
                BcOp::Sub => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Sub(a, b), |d| SsaOp::Sub(d, a, b))?;
                    sym.push(r);
                }
                BcOp::ExchSub => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Sub(b, a), |d| SsaOp::Sub(d, b, a))?;
                    sym.push(r);
                }
                BcOp::Mul => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    let r = self.emit(ops, CseKey::Mul(lo, hi), |d| SsaOp::Mul(d, a, b))?;
                    sym.push(r);
                }
                BcOp::Div => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    let r = self.emit(ops, CseKey::Div(a, b), |d| SsaOp::Div(d, a, b))?;
                    sym.push(r);
                }
                BcOp::LtConst(c) if allow_final_cmp && is_last => {
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::LtConst(a, c));
                }
                BcOp::LeConst(c) if allow_final_cmp && is_last => {
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::LeConst(a, c));
                }
                BcOp::GtConst(c) if allow_final_cmp && is_last => {
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::GtConst(a, c));
                }
                BcOp::GeConst(c) if allow_final_cmp && is_last => {
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::GeConst(a, c));
                }
                BcOp::Lt if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Lt(a, b));
                }
                BcOp::Le if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Le(a, b));
                }
                BcOp::Gt if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Gt(a, b));
                }
                BcOp::Ge if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Ge(a, b));
                }
                BcOp::Eq if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Eq(a, b));
                }
                BcOp::Ne if allow_final_cmp && is_last => {
                    let b = sym.pop()?;
                    let a = sym.pop()?;
                    final_cmp = Some(SsaCmp::Ne(a, b));
                }
                _ => return None,
            }
        }
        Some(final_cmp)
    }
}

fn compile_ssa_unit(window: usize, guard: &[BcOp], body: &[BcOp]) -> Option<SsaUnit> {
    let mut b = SsaBuilder::new(window);
    let mut sym: Vec<u8> = (0..window as u8).collect();
    let mut guard_ops = Vec::new();
    let guard_cmp = b.lower_ops(guard, &mut sym, &mut guard_ops, true)??;
    if sym.len() != window {
        return None;
    }
    // Verify guard did not alter the underlying window slots.
    for s in 0..window {
        if sym[s] != s as u8 {
            return None;
        }
    }
    let mut body_ops = Vec::new();
    b.lower_ops(body, &mut sym, &mut body_ops, false)?;
    if sym.len() != window {
        return None;
    }
    let mut writebacks = Vec::new();
    for s in 0..window {
        if sym[s] != s as u8 {
            writebacks.push((s as u8, sym[s]));
        }
    }
    Some(SsaUnit {
        guard_ops,
        guard_cmp,
        body_ops,
        writebacks,
    })
}

fn op_reads_reg(op: SsaOp, reg: u8) -> bool {
    match op {
        SsaOp::Const(_, _) => false,
        SsaOp::Add(_, a, b) | SsaOp::Sub(_, a, b) | SsaOp::Mul(_, a, b) | SsaOp::Div(_, a, b) => {
            a == reg || b == reg
        }
        SsaOp::Sq(_, a)
        | SsaOp::Abs(_, a)
        | SsaOp::Neg(_, a)
        | SsaOp::Sqrt(_, a)
        | SsaOp::SinDeg(_, a)
        | SsaOp::CosDeg(_, a)
        | SsaOp::AddConst(_, a, _)
        | SsaOp::MulConst(_, a, _)
        | SsaOp::DivConst(_, a, _) => a == reg,
    }
}

fn cmp_reads_reg(cmp: SsaCmp, reg: u8) -> bool {
    match cmp {
        SsaCmp::LtConst(a, _)
        | SsaCmp::LeConst(a, _)
        | SsaCmp::GtConst(a, _)
        | SsaCmp::GeConst(a, _) => a == reg,
        SsaCmp::Lt(a, b)
        | SsaCmp::Le(a, b)
        | SsaCmp::Gt(a, b)
        | SsaCmp::Ge(a, b)
        | SsaCmp::Eq(a, b)
        | SsaCmp::Ne(a, b) => a == reg || b == reg,
    }
}

/// Partition modified window slots into pure affine integer counters and recurrent state registers.
fn analyze_loop_slots(u1: &SsaUnit, u2: Option<&SsaUnit>) -> (Vec<(u8, f64)>, Vec<u8>) {
    let mut counters = Vec::new();
    let mut state_regs = Vec::new();
    let mut written: Vec<u8> = u1.writebacks.iter().map(|&(s, _)| s).collect();
    if let Some(u2) = u2 {
        for &(s, _) in &u2.writebacks {
            if !written.contains(&s) {
                written.push(s);
            }
        }
    }

    for &slot in &written {
        // Check if `slot` is written ONLY in u1 by a single `AddConst(src, slot, delta)` with integer delta,
        // NOT written in u2, and NEVER read anywhere else.
        let mut is_counter_delta: Option<f64> = None;
        if let Some(&(_, dst_reg)) = u1.writebacks.iter().find(|&&(s, _)| s == slot) {
            let not_in_u2 = u2.map_or(true, |u| !u.writebacks.iter().any(|&(s, _)| s == slot));
            if not_in_u2 {
                let mut found_delta = None;
                let mut other_reads = cmp_reads_reg(u1.guard_cmp, slot)
                    || u1.guard_ops.iter().any(|&op| op_reads_reg(op, slot));
                if let Some(u2) = u2 {
                    other_reads |= cmp_reads_reg(u2.guard_cmp, slot)
                        || u2.guard_ops.iter().any(|&op| op_reads_reg(op, slot))
                        || u2.body_ops.iter().any(|&op| op_reads_reg(op, slot))
                        || u2.writebacks.iter().any(|&(s, r)| s != slot && r == slot);
                }
                for &op in &u1.body_ops {
                    if let SsaOp::AddConst(d, a, delta) = op {
                        if d == dst_reg && a == slot && delta.is_finite() && delta.fract() == 0.0 && delta.abs() <= 1e6 {
                            found_delta = Some(delta);
                            continue;
                        }
                    }
                    if op_reads_reg(op, slot) || op_reads_reg(op, dst_reg) {
                        other_reads = true;
                    }
                }
                if u1.writebacks.iter().any(|&(s, r)| s != slot && (r == slot || r == dst_reg)) {
                    other_reads = true;
                }
                if !other_reads {
                    is_counter_delta = found_delta;
                }
            }
        }
        if let Some(delta) = is_counter_delta {
            counters.push((slot, delta));
        } else {
            state_regs.push(slot);
        }
    }
    (counters, state_regs)
}

/// Check monotone dead-after-escape condition for a 2-unit repeated loop:
/// G1 is `a^2 + b^2 < C` (`C > 0`, `{a, b}` = top 2 stack slots), U2 only writes `{a, b}`
/// with at least one constant `K` where `K^2 >= C`, and the top 2 stack slots are dead
/// immediately after the loop (`pop pop`).
fn check_early_exit_u2(window: usize, u1: &SsaUnit, u2: &SsaUnit, after_slice: &[BcOp]) -> bool {
    if window < 2 {
        return false;
    }
    let top_a = (window - 2) as u8;
    let top_b = (window - 1) as u8;
    // Check top 2 slots are dead immediately after loop.
    let dead_top2 = matches!(after_slice, [BcOp::Pop, BcOp::Pop, ..])
        || matches!(after_slice, [BcOp::Exch, BcOp::Pop, BcOp::Pop, ..]);
    if !dead_top2 {
        return false;
    }
    // Check G1 is `Sq(top_a) + Sq(top_b) < C` with C > 0.
    let SsaCmp::LtConst(sum_reg, thresh) = u1.guard_cmp else {
        return false;
    };
    if !(thresh.is_finite() && thresh > 0.0) {
        return false;
    }
    let Some(SsaOp::Add(_, lhs, rhs)) = u1.guard_ops.iter().copied().find(|op| matches!(*op, SsaOp::Add(d, _, _) if d == sum_reg)) else {
        return false;
    };
    let find_sq = |r: u8| -> Option<u8> {
        u1.guard_ops.iter().copied().find_map(|op| match op {
            SsaOp::Sq(d, src) if d == r => Some(src),
            _ => None,
        })
    };
    let (Some(sa), Some(sb)) = (find_sq(lhs), find_sq(rhs)) else {
        return false;
    };
    if !((sa == top_a && sb == top_b) || (sa == top_b && sb == top_a)) {
        return false;
    }
    // Check U2 only writes to `{top_a, top_b}` and sets at least one to a constant K with K^2 >= thresh.
    if u2.writebacks.is_empty() {
        return false;
    }
    let mut sets_escaped_const = false;
    for &(slot, src_reg) in &u2.writebacks {
        if slot != top_a && slot != top_b {
            return false;
        }
        if let Some(SsaOp::Const(_, k)) = u2.body_ops.iter().copied().find(|op| matches!(*op, SsaOp::Const(d, _) if d == src_reg)) {
            if k.is_finite() && k * k >= thresh {
                sets_escaped_const = true;
            }
        }
    }
    sets_escaped_const
}

/// Compiler pass: re-rolls consecutive identical guarded blocks `(G, B)` or pairs `(G1, B1), (G2, B2)`
/// into compact SSA register-machine loop instructions (`RepeatSsa1` / `RepeatSsa2`).
fn reroll_guarded_loops(
    code: Vec<BcOp>,
    loops1: &mut Vec<SsaLoop1>,
    loops2: &mut Vec<SsaLoop2>,
) -> Vec<BcOp> {
    let n = code.len();
    if n < 32 {
        return code;
    }
    let target_counts = count_jump_targets(&code);
    let mut out = Vec::with_capacity(n);
    let mut old_to_new = vec![0usize; n + 1];
    let mut i = 0usize;
    let mut changed = false;

    while i < n {
        old_to_new[i] = out.len();
        if let Some((jif_a, end_a)) = match_guarded_block(&code, &target_counts, i) {
            let blk_a = (i, jif_a, end_a);

            // `end_a` is targeted by `jif_a` itself, so `target_counts[end_a] == 1` means
            // no external branch jumps into the middle of the loop.
            if loops1.len() < (u16::MAX as usize) && end_a < n && target_counts[end_a] == 1 {
                if let Some((jif_b, end_b)) = match_guarded_block(&code, &target_counts, end_a) {
                    if blocks_equal(&code, blk_a, (end_a, jif_b, end_b)) {
                        let mut count = 2usize;
                        let mut prev_cur = end_a;
                        let mut cur = end_b;
                        while cur < n && target_counts[cur] == 1 {
                            if let Some((j, e)) = match_guarded_block(&code, &target_counts, cur) {
                                if blocks_equal(&code, blk_a, (cur, j, e)) {
                                    count += 1;
                                    prev_cur = cur;
                                    cur = e;
                                    continue;
                                }
                            }
                            break;
                        }
                        // If greedy matching stole the leading `A` of a repeating `(A, B)` pair
                        // (so `cur` now sits on `B` followed by `A, B`), back up by one `A` so the
                        // downstream 2-unit matcher gets properly aligned `(A, B)` pairs.
                        if count >= 5 && cur < n && target_counts[cur] == 1 {
                            if let Some((jb, eb)) = match_guarded_block(&code, &target_counts, cur) {
                                if eb < n && target_counts[eb] == 1 {
                                    if let Some((ja2, ea2)) =
                                        match_guarded_block(&code, &target_counts, eb)
                                    {
                                        if blocks_equal(&code, blk_a, (eb, ja2, ea2))
                                            && ea2 < n
                                            && target_counts[ea2] == 1
                                        {
                                            if let Some((jb2, eb2)) =
                                                match_guarded_block(&code, &target_counts, ea2)
                                            {
                                                if blocks_equal(
                                                    &code,
                                                    (cur, jb, eb),
                                                    (ea2, jb2, eb2),
                                                ) {
                                                    count -= 1;
                                                    cur = prev_cur;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if count >= 4 {
                            let ga = &code[i..jif_a];
                            let ba = &code[jif_a + 1..end_a];
                            if let Some(window) = measure_window(&[(ga, 1), (ba, 0)]) {
                                if let Some(unit) = compile_ssa_unit(window, ga, ba) {
                                    let (counters, state_regs) = analyze_loop_slots(&unit, None);
                                    let id = loops1.len() as u16;
                                    loops1.push(SsaLoop1 {
                                        count,
                                        window,
                                        unit,
                                        counters,
                                        state_regs,
                                    });
                                    let new_pc = out.len();
                                    for k in i..cur {
                                        old_to_new[k] = new_pc;
                                    }
                                    out.push(BcOp::RepeatSsa1(id));
                                    i = cur;
                                    changed = true;
                                    continue;
                                }
                            }
                        }
                    } else if loops2.len() < (u16::MAX as usize)
                        && end_b < n
                        && target_counts[end_b] == 1
                    {
                        // Case 2: consecutive identical 2-unit pairs `((G_a, B_a), (G_b, B_b)) * count`.
                        let blk_b = (end_a, jif_b, end_b);
                        let mut count = 1usize;
                        let mut cur = end_b;
                        while cur < n && target_counts[cur] == 1 {
                            let Some((j1, e1)) = match_guarded_block(&code, &target_counts, cur)
                            else {
                                break;
                            };
                            if !blocks_equal(&code, blk_a, (cur, j1, e1))
                                || e1 >= n
                                || target_counts[e1] != 1
                            {
                                break;
                            }
                            let Some((j2, e2)) = match_guarded_block(&code, &target_counts, e1)
                            else {
                                break;
                            };
                            if !blocks_equal(&code, blk_b, (e1, j2, e2)) {
                                break;
                            }
                            count += 1;
                            cur = e2;
                        }
                        if count >= 4 {
                            let ga = &code[i..jif_a];
                            let ba = &code[jif_a + 1..end_a];
                            let gb = &code[end_a..jif_b];
                            let bb = &code[jif_b + 1..end_b];
                            if let Some(window) =
                                measure_window(&[(ga, 1), (ba, 0), (gb, 1), (bb, 0)])
                            {
                                if let (Some(u1), Some(u2)) = (
                                    compile_ssa_unit(window, ga, ba),
                                    compile_ssa_unit(window, gb, bb),
                                ) {
                                    let (counters, state_regs) = analyze_loop_slots(&u1, Some(&u2));
                                    let early_exit_on_g1_false =
                                        check_early_exit_u2(window, &u1, &u2, &code[cur..]);
                                    let id = loops2.len() as u16;
                                    loops2.push(SsaLoop2 {
                                        count,
                                        window,
                                        u1,
                                        u2,
                                        counters,
                                        state_regs,
                                        early_exit_on_g1_false,
                                    });
                                    let new_pc = out.len();
                                    for k in i..cur {
                                        old_to_new[k] = new_pc;
                                    }
                                    out.push(BcOp::RepeatSsa2(id));
                                    i = cur;
                                    changed = true;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        out.push(code[i]);
        i += 1;
    }
    old_to_new[n] = out.len();
    if changed {
        remap_jumps(&mut out, &old_to_new);
    }
    out
}

/// Exact compiler optimization: when a pure guard `G` followed by `JumpIfFalse(target)`
/// lands on an identical pure guard `G` followed by `JumpIfFalse(next_target)`, a `false`
/// result leaves the stack unmodified so `G` must evaluate to `false` again. Collapse
/// the jump directly to the end of the identical-guard chain.
fn optimize_guard_skips(code: &mut [BcOp]) {
    let n = code.len();
    if n < 8 {
        return;
    }
    let mut entries: Vec<(usize, usize, usize)> = Vec::new();
    let mut pc = 0usize;
    while pc < n {
        if let BcOp::JumpIfFalse(t) = code[pc] {
            let target = t as usize;
            let max_len = pc.min(16);
            let mut found_start = None;
            for len in 2..=max_len {
                let s = pc - len;
                if matches!(code[s], BcOp::Jump(_) | BcOp::JumpIfFalse(_)) {
                    break;
                }
                if is_pure_guard(&code[s..pc]) {
                    found_start = Some(s);
                    break;
                }
            }
            if let Some(gs) = found_start {
                entries.push((gs, pc, target));
            }
        }
        pc += 1;
    }
    if entries.is_empty() {
        return;
    }
    let mut start_map: HashMap<usize, usize> = HashMap::with_capacity(entries.len());
    for (idx, &(gs, _, _)) in entries.iter().enumerate() {
        start_map.insert(gs, idx);
    }
    let mut collapsed: Vec<usize> = entries.iter().map(|&(_, _, t)| t).collect();
    for i in (0..entries.len()).rev() {
        let (gs, jpc, t) = entries[i];
        let glen = jpc - gs;
        if let Some(&next_idx) = start_map.get(&t) {
            let (ngs, njpc, _) = entries[next_idx];
            if njpc - ngs == glen
                && code[gs..jpc]
                    .iter()
                    .zip(code[ngs..njpc].iter())
                    .all(|(&a, &b)| a.eq_exact(b))
            {
                collapsed[i] = collapsed[next_idx];
            }
        }
    }
    for (i, &(_, jpc, _)) in entries.iter().enumerate() {
        code[jpc] = BcOp::JumpIfFalse(collapsed[i] as u32);
    }
}

#[inline]
fn fast_mod_i64(v: i64, p: i64, inv: u64) -> i64 {
    if (p & (p - 1)) == 0 && v >= 0 {
        return v & (p - 1);
    }
    if v >= 0 && (v as u64) < (1u64 << 32) {
        let q = ((v as u64).wrapping_mul(inv) >> 32) as i64;
        let mut r = v - q * p;
        if r >= p {
            r -= p;
        }
        return r;
    }
    v % p
}

#[inline]
fn eval_ssa_ops_scalar(ops: &[SsaOp], r: &mut [f64; 32]) {
    for &op in ops {
        match op {
            SsaOp::Const(d, c) => r[d as usize] = c,
            SsaOp::Add(d, a, b) => r[d as usize] = r[a as usize] + r[b as usize],
            SsaOp::Sub(d, a, b) => r[d as usize] = r[a as usize] - r[b as usize],
            SsaOp::Mul(d, a, b) => r[d as usize] = r[a as usize] * r[b as usize],
            SsaOp::Div(d, a, b) => {
                let bv = r[b as usize];
                r[d as usize] = if bv != 0.0 { r[a as usize] / bv } else { 0.0 };
            }
            SsaOp::Sq(d, a) => {
                let v = r[a as usize];
                r[d as usize] = v * v;
            }
            SsaOp::Abs(d, a) => r[d as usize] = r[a as usize].abs(),
            SsaOp::Neg(d, a) => r[d as usize] = -r[a as usize],
            SsaOp::Sqrt(d, a) => r[d as usize] = r[a as usize].max(0.0).sqrt(),
            SsaOp::SinDeg(d, a) => r[d as usize] = r[a as usize].to_radians().sin(),
            SsaOp::CosDeg(d, a) => r[d as usize] = r[a as usize].to_radians().cos(),
            SsaOp::AddConst(d, a, c) => r[d as usize] = r[a as usize] + c,
            SsaOp::MulConst(d, a, c) => r[d as usize] = r[a as usize] * c,
            SsaOp::DivConst(d, a, c) => r[d as usize] = r[a as usize] / c,
        }
    }
}

#[inline]
fn eval_ssa_cmp_scalar(cmp: SsaCmp, r: &[f64; 32]) -> bool {
    match cmp {
        SsaCmp::LtConst(a, c) => r[a as usize] < c,
        SsaCmp::LeConst(a, c) => r[a as usize] <= c,
        SsaCmp::GtConst(a, c) => r[a as usize] > c,
        SsaCmp::GeConst(a, c) => r[a as usize] >= c,
        SsaCmp::Lt(a, b) => r[a as usize] < r[b as usize],
        SsaCmp::Le(a, b) => r[a as usize] <= r[b as usize],
        SsaCmp::Gt(a, b) => r[a as usize] > r[b as usize],
        SsaCmp::Ge(a, b) => r[a as usize] >= r[b as usize],
        SsaCmp::Eq(a, b) => r[a as usize] == r[b as usize],
        SsaCmp::Ne(a, b) => r[a as usize] != r[b as usize],
    }
}

#[inline]
fn eval_ssa_ops_8(ops: &[SsaOp], r: &mut [[f64; 8]; 32]) {
    for &op in ops {
        match op {
            SsaOp::Const(d, c) => r[d as usize] = [c; 8],
            SsaOp::Add(d, a, b) => {
                let va = r[a as usize];
                let vb = r[b as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] + vb[l];
                }
            }
            SsaOp::Sub(d, a, b) => {
                let va = r[a as usize];
                let vb = r[b as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] - vb[l];
                }
            }
            SsaOp::Mul(d, a, b) => {
                let va = r[a as usize];
                let vb = r[b as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] * vb[l];
                }
            }
            SsaOp::Div(d, a, b) => {
                let va = r[a as usize];
                let vb = r[b as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = if vb[l] != 0.0 { va[l] / vb[l] } else { 0.0 };
                }
            }
            SsaOp::Sq(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] * va[l];
                }
            }
            SsaOp::Abs(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l].abs();
                }
            }
            SsaOp::Neg(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = -va[l];
                }
            }
            SsaOp::Sqrt(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l].max(0.0).sqrt();
                }
            }
            SsaOp::SinDeg(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l].to_radians().sin();
                }
            }
            SsaOp::CosDeg(d, a) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l].to_radians().cos();
                }
            }
            SsaOp::AddConst(d, a, c) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] + c;
                }
            }
            SsaOp::MulConst(d, a, c) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] * c;
                }
            }
            SsaOp::DivConst(d, a, c) => {
                let va = r[a as usize];
                let dst = &mut r[d as usize];
                for l in 0..8 {
                    dst[l] = va[l] / c;
                }
            }
        }
    }
}

#[inline]
fn eval_ssa_cmp_mask8(cmp: SsaCmp, r: &[[f64; 8]; 32]) -> u8 {
    let mut mask = 0u8;
    match cmp {
        SsaCmp::LtConst(a, c) => {
            let va = r[a as usize];
            for l in 0..8 {
                if va[l] < c {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::LeConst(a, c) => {
            let va = r[a as usize];
            for l in 0..8 {
                if va[l] <= c {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::GtConst(a, c) => {
            let va = r[a as usize];
            for l in 0..8 {
                if va[l] > c {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::GeConst(a, c) => {
            let va = r[a as usize];
            for l in 0..8 {
                if va[l] >= c {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Lt(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] < vb[l] {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Le(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] <= vb[l] {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Gt(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] > vb[l] {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Ge(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] >= vb[l] {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Eq(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] == vb[l] {
                    mask |= 1 << l;
                }
            }
        }
        SsaCmp::Ne(a, b) => {
            let (va, vb) = (r[a as usize], r[b as usize]);
            for l in 0..8 {
                if va[l] != vb[l] {
                    mask |= 1 << l;
                }
            }
        }
    }
    mask
}

/// Scalar execution of `SsaLoop1` starting at iteration `start_iter` with exact Brent's
/// bit-for-bit cycle detection for deterministic finite-state loops.
#[inline]
fn exec_ssa_loop1_scalar(lp: &SsaLoop1, r: &mut [f64; 32], start_iter: usize) {
    let mut brent_power = 1usize;
    let mut brent_lam = 0usize;
    let mut saved = [0u64; 16];
    for (idx, &s) in lp.state_regs.iter().enumerate() {
        saved[idx] = r[s as usize].to_bits();
    }

    let mut iter = start_iter;
    while iter < lp.count {
        eval_ssa_ops_scalar(&lp.unit.guard_ops, r);
        if !eval_ssa_cmp_scalar(lp.unit.guard_cmp, r) {
            break;
        }
        eval_ssa_ops_scalar(&lp.unit.body_ops, r);
        let mut next_vals = [0.0f64; 16];
        for (k, &(_, src)) in lp.unit.writebacks.iter().enumerate() {
            next_vals[k] = r[src as usize];
        }
        for (k, &(slot, _)) in lp.unit.writebacks.iter().enumerate() {
            r[slot as usize] = next_vals[k];
        }

        brent_lam += 1;
        let mut all_match = true;
        for (idx, &s) in lp.state_regs.iter().enumerate() {
            let v = r[s as usize];
            if !v.is_finite() || v.to_bits() != saved[idx] {
                all_match = false;
                break;
            }
        }
        if all_match {
            let rem = lp.count - 1 - iter;
            let full_cycles = rem / brent_lam;
            if full_cycles > 0 {
                let skip = full_cycles * brent_lam;
                let exact = lp.counters.iter().all(|&(c, delta)| {
                    let v = r[c as usize];
                    v.is_finite()
                        && v.fract() == 0.0
                        && v.abs() + (skip as f64) * delta.abs() < 4.5e15
                });
                if exact {
                    for &(c, delta) in &lp.counters {
                        r[c as usize] += (skip as f64) * delta;
                    }
                    iter += skip;
                    brent_lam = 0;
                }
            }
        } else if brent_lam == brent_power {
            for (idx, &s) in lp.state_regs.iter().enumerate() {
                saved[idx] = r[s as usize].to_bits();
            }
            brent_power = (brent_power * 2).min(2048);
            brent_lam = 0;
        }
        iter += 1;
    }
}

/// Scalar execution of `SsaLoop2` starting at iteration `start_iter` with exact Brent's
/// bit-for-bit cycle detection and proven dead-after-escape early exit.
#[inline]
fn exec_ssa_loop2_scalar(lp: &SsaLoop2, r: &mut [f64; 32], start_iter: usize) {
    let mut brent_power = 1usize;
    let mut brent_lam = 0usize;
    let mut saved = [0u64; 16];
    for (idx, &s) in lp.state_regs.iter().enumerate() {
        saved[idx] = r[s as usize].to_bits();
    }

    let mut iter = start_iter;
    while iter < lp.count {
        eval_ssa_ops_scalar(&lp.u1.guard_ops, r);
        let g1 = eval_ssa_cmp_scalar(lp.u1.guard_cmp, r);
        if g1 {
            eval_ssa_ops_scalar(&lp.u1.body_ops, r);
            let mut next_vals = [0.0f64; 16];
            for (k, &(_, src)) in lp.u1.writebacks.iter().enumerate() {
                next_vals[k] = r[src as usize];
            }
            for (k, &(slot, _)) in lp.u1.writebacks.iter().enumerate() {
                r[slot as usize] = next_vals[k];
            }
        } else if lp.early_exit_on_g1_false {
            break;
        }

        eval_ssa_ops_scalar(&lp.u2.guard_ops, r);
        if eval_ssa_cmp_scalar(lp.u2.guard_cmp, r) {
            eval_ssa_ops_scalar(&lp.u2.body_ops, r);
            let mut next_vals = [0.0f64; 16];
            for (k, &(_, src)) in lp.u2.writebacks.iter().enumerate() {
                next_vals[k] = r[src as usize];
            }
            for (k, &(slot, _)) in lp.u2.writebacks.iter().enumerate() {
                r[slot as usize] = next_vals[k];
            }
        }

        if g1 {
            brent_lam += 1;
            let mut all_match = true;
            for (idx, &s) in lp.state_regs.iter().enumerate() {
                let v = r[s as usize];
                if !v.is_finite() || v.to_bits() != saved[idx] {
                    all_match = false;
                    break;
                }
            }
            if all_match {
                let rem = lp.count - 1 - iter;
                let full_cycles = rem / brent_lam;
                if full_cycles > 0 {
                    let skip = full_cycles * brent_lam;
                    let exact = lp.counters.iter().all(|&(c, delta)| {
                        let v = r[c as usize];
                        v.is_finite()
                            && v.fract() == 0.0
                            && v.abs() + (skip as f64) * delta.abs() < 4.5e15
                    });
                    if exact {
                        for &(c, delta) in &lp.counters {
                            r[c as usize] += (skip as f64) * delta;
                        }
                        iter += skip;
                        brent_lam = 0;
                    }
                }
            } else if brent_lam == brent_power {
                for (idx, &s) in lp.state_regs.iter().enumerate() {
                    saved[idx] = r[s as usize].to_bits();
                }
                brent_power = (brent_power * 2).min(2048);
                brent_lam = 0;
            }
        } else {
            brent_lam = 0;
            for (idx, &s) in lp.state_regs.iter().enumerate() {
                saved[idx] = r[s as usize].to_bits();
            }
        }
        iter += 1;
    }
}

/// Vectorized 8-lane execution of `SsaLoop1`: stays in unmasked `[f64; 8]` SIMD all the way
/// to `lp.count` while all 8 lanes are active (with periodic Brent cycle check), switching
/// cleanly to per-lane scalar registers only when lanes diverge or hit a bit-exact cycle.
fn exec_ssa_loop1_8(lp: &SsaLoop1, r: &mut [[f64; 8]; 32]) {
    let mut brent_power = 32usize;
    let mut brent_lam = 0usize;
    let mut saved = [[0u64; 8]; 16];
    let mut has_saved = false;

    let mut iter = 0usize;
    while iter < lp.count {
        eval_ssa_ops_8(&lp.unit.guard_ops, r);
        let mask = eval_ssa_cmp_mask8(lp.unit.guard_cmp, r);
        if mask == 0 {
            return;
        }
        if mask != 0xFF {
            // Diverged: finish only active lanes independently in scalar registers with Brent.
            for l in 0..8 {
                if (mask & (1 << l)) != 0 {
                    let mut sr = [0.0f64; 32];
                    for s in 0..lp.window {
                        sr[s] = r[s][l];
                    }
                    exec_ssa_loop1_scalar(lp, &mut sr, iter);
                    for s in 0..lp.window {
                        r[s][l] = sr[s];
                    }
                }
            }
            return;
        }
        eval_ssa_ops_8(&lp.unit.body_ops, r);
        let mut next_vals = [[0.0f64; 8]; 16];
        for (k, &(_, src)) in lp.unit.writebacks.iter().enumerate() {
            next_vals[k] = r[src as usize];
        }
        for (k, &(slot, _)) in lp.unit.writebacks.iter().enumerate() {
            r[slot as usize] = next_vals[k];
        }

        // Periodic bit-exact cycle check: if ANY lane closes a cycle, fast-forward all 8 lanes
        // via scalar Brent (which skips remaining iterations in O(1) for every cyclic lane).
        if iter >= 32 {
            if !has_saved {
                for (idx, &s) in lp.state_regs.iter().enumerate() {
                    for l in 0..8 {
                        saved[idx][l] = r[s as usize][l].to_bits();
                    }
                }
                has_saved = true;
                brent_lam = 0;
            } else {
                brent_lam += 1;
                let mut cyc_mask = 0u8;
                for l in 0..8 {
                    let mut all_match = true;
                    for (idx, &s) in lp.state_regs.iter().enumerate() {
                        let v = r[s as usize][l];
                        if !v.is_finite() || v.to_bits() != saved[idx][l] {
                            all_match = false;
                            break;
                        }
                    }
                    if all_match {
                        cyc_mask |= 1 << l;
                    }
                }
                if cyc_mask != 0 {
                    let rem = lp.count - 1 - iter;
                    let full_cycles = rem / brent_lam;
                    let skip = full_cycles * brent_lam;
                    for l in 0..8 {
                        let mut sr = [0.0f64; 32];
                        for s in 0..lp.window {
                            sr[s] = r[s][l];
                        }
                        let mut lane_start = iter + 1;
                        if (cyc_mask & (1 << l)) != 0 && skip > 0 {
                            let exact = lp.counters.iter().all(|&(c, delta)| {
                                let v = sr[c as usize];
                                v.is_finite()
                                    && v.fract() == 0.0
                                    && v.abs() + (skip as f64) * delta.abs() < 4.5e15
                            });
                            if exact {
                                for &(c, delta) in &lp.counters {
                                    sr[c as usize] += (skip as f64) * delta;
                                }
                                lane_start += skip;
                            }
                        }
                        if lane_start < lp.count {
                            exec_ssa_loop1_scalar(lp, &mut sr, lane_start);
                        }
                        for s in 0..lp.window {
                            r[s][l] = sr[s];
                        }
                    }
                    return;
                }
                if brent_lam == brent_power {
                    for (idx, &s) in lp.state_regs.iter().enumerate() {
                        for l in 0..8 {
                            saved[idx][l] = r[s as usize][l].to_bits();
                        }
                    }
                    brent_power = (brent_power * 2).min(2048);
                    brent_lam = 0;
                }
            }
        }
        iter += 1;
    }
}

/// Partition `IntRecStep` slices into compact 4-byte-per-step branchless phases.
fn build_int_rec_phases(steps: &[IntRecStep]) -> Vec<IntRecPhase> {
    let mut phases = Vec::new();
    let n = steps.len();
    let mut i = 0usize;
    while i < n {
        let st = steps[i];
        // Check run of `Add + Mod(p)` with constant `p` (kind 0 or 1).
        if (st.kind & 6) == 0 && st.p >= 2 {
            let p = st.p;
            let inv = st.inv;
            let mut j = i;
            while j < n && (steps[j].kind & 6) == 0 && steps[j].p == p {
                j += 1;
            }
            if j - i >= 8 {
                let mut ck = Vec::with_capacity(j - i);
                for s in &steps[i..j] {
                    // `c == 0` encodes `y*y` (kind 0); `c > 0` encodes `y*c` (kind 1).
                    // If kind==1 had c==0 literally, fall back to Generic below.
                    if (s.kind & 1) != 0 && s.c == 0 {
                        ck.clear();
                        break;
                    }
                    let c = if (s.kind & 1) == 0 { 0 } else { s.c };
                    ck.push((c, s.k));
                }
                if !ck.is_empty() {
                    phases.push(IntRecPhase::ConstModAdd {
                        p: p as u32,
                        inv: inv as u64,
                        inv40: ((1u64 << 40) / (p as u64)) + 1,
                        ck,
                    });
                    i = j;
                    continue;
                }
            }
        }
        // Check run of `(Add | Xor) + Mask(m)` with constant `m` (kind 4..7) and `k < 32768`.
        if (st.kind & 4) != 0 && st.k < 32768 {
            let m = st.p;
            let mut j = i;
            while j < n && (steps[j].kind & 4) != 0 && steps[j].p == m && steps[j].k < 32768 {
                j += 1;
            }
            if j - i >= 8 {
                let mut ck = Vec::with_capacity(j - i);
                for s in &steps[i..j] {
                    if (s.kind & 1) != 0 && s.c == 0 {
                        ck.clear();
                        break;
                    }
                    let c = if (s.kind & 1) == 0 { 0 } else { s.c };
                    let k_xor = s.k | if (s.kind & 2) != 0 { 0x8000 } else { 0 };
                    ck.push((c, k_xor));
                }
                if !ck.is_empty() {
                    phases.push(IntRecPhase::ConstMask {
                        mask: m as u32,
                        ck,
                    });
                    i = j;
                    continue;
                }
            }
        }
        // Generic fallback chunk
        let mut gen = vec![st];
        i += 1;
        while i < n && gen.len() < 16 {
            let s = steps[i];
            if ((s.kind & 6) == 0 && s.p >= 2) || ((s.kind & 4) != 0 && s.k < 32768) {
                break;
            }
            gen.push(s);
            i += 1;
        }
        phases.push(IntRecPhase::Generic(gen));
    }
    phases
}

/// Vectorized 8-lane execution of `SsaLoop2` with early-exit & Brent cycle detection.
/// Stays in 8-lane SIMD while all 8 lanes satisfy guard 1 (handling partial guard 2 via
/// masked lane writebacks), dropping to scalar only when guard 1 diverges or a lane cycles.
fn exec_ssa_loop2_8(lp: &SsaLoop2, r: &mut [[f64; 8]; 32]) {
    if lp.count == 0 {
        return;
    }
    let mut brent_power = 32usize;
    let mut brent_lam = 0usize;
    let mut saved = [[0u64; 8]; 16];
    let mut has_saved = false;

    let mut iter = 0usize;
    while iter < lp.count {
        eval_ssa_ops_8(&lp.u1.guard_ops, r);
        let m1 = eval_ssa_cmp_mask8(lp.u1.guard_cmp, r);
        if m1 == 0 && lp.early_exit_on_g1_false {
            return;
        }
        if m1 != 0xFF {
            for l in 0..8 {
                if !lp.early_exit_on_g1_false || (m1 & (1 << l)) != 0 {
                    let mut sr = [0.0f64; 32];
                    for s in 0..lp.window {
                        sr[s] = r[s][l];
                    }
                    exec_ssa_loop2_scalar(lp, &mut sr, iter);
                    for s in 0..lp.window {
                        r[s][l] = sr[s];
                    }
                }
            }
            return;
        }

        eval_ssa_ops_8(&lp.u1.body_ops, r);
        let mut next1 = [[0.0f64; 8]; 16];
        for (k, &(_, src)) in lp.u1.writebacks.iter().enumerate() {
            next1[k] = r[src as usize];
        }
        for (k, &(slot, _)) in lp.u1.writebacks.iter().enumerate() {
            r[slot as usize] = next1[k];
        }

        eval_ssa_ops_8(&lp.u2.guard_ops, r);
        let m2 = eval_ssa_cmp_mask8(lp.u2.guard_cmp, r);
        if m2 != 0 {
            eval_ssa_ops_8(&lp.u2.body_ops, r);
            let mut next2 = [[0.0f64; 8]; 16];
            for (k, &(_, src)) in lp.u2.writebacks.iter().enumerate() {
                next2[k] = r[src as usize];
            }
            if m2 == 0xFF {
                for (k, &(slot, _)) in lp.u2.writebacks.iter().enumerate() {
                    r[slot as usize] = next2[k];
                }
            } else {
                for (k, &(slot, _)) in lp.u2.writebacks.iter().enumerate() {
                    for l in 0..8 {
                        if (m2 & (1 << l)) != 0 {
                            r[slot as usize][l] = next2[k][l];
                        }
                    }
                }
            }
        }

        if iter >= 32 {
            if !has_saved {
                for (idx, &s) in lp.state_regs.iter().enumerate() {
                    for l in 0..8 {
                        saved[idx][l] = r[s as usize][l].to_bits();
                    }
                }
                has_saved = true;
                brent_lam = 0;
            } else {
                brent_lam += 1;
                let mut cyc_mask = 0u8;
                for l in 0..8 {
                    let mut all_match = true;
                    for (idx, &s) in lp.state_regs.iter().enumerate() {
                        let v = r[s as usize][l];
                        if !v.is_finite() || v.to_bits() != saved[idx][l] {
                            all_match = false;
                            break;
                        }
                    }
                    if all_match {
                        cyc_mask |= 1 << l;
                    }
                }
                if cyc_mask != 0 {
                    let rem = lp.count - 1 - iter;
                    let full_cycles = rem / brent_lam;
                    let skip = full_cycles * brent_lam;
                    for l in 0..8 {
                        let mut sr = [0.0f64; 32];
                        for s in 0..lp.window {
                            sr[s] = r[s][l];
                        }
                        let mut lane_start = iter + 1;
                        if (cyc_mask & (1 << l)) != 0 && skip > 0 {
                            let exact = lp.counters.iter().all(|&(c, delta)| {
                                let v = sr[c as usize];
                                v.is_finite()
                                    && v.fract() == 0.0
                                    && v.abs() + (skip as f64) * delta.abs() < 4.5e15
                            });
                            if exact {
                                for &(c, delta) in &lp.counters {
                                    sr[c as usize] += (skip as f64) * delta;
                                }
                                lane_start += skip;
                            }
                        }
                        if lane_start < lp.count {
                            exec_ssa_loop2_scalar(lp, &mut sr, lane_start);
                        }
                        for s in 0..lp.window {
                            r[s][l] = sr[s];
                        }
                    }
                    return;
                }
                if brent_lam == brent_power {
                    for (idx, &s) in lp.state_regs.iter().enumerate() {
                        for l in 0..8 {
                            saved[idx][l] = r[s as usize][l].to_bits();
                        }
                    }
                    brent_power = (brent_power * 2).min(2048);
                    brent_lam = 0;
                }
            }
        }
        iter += 1;
    }
}

#[inline(always)]
fn barrett_mod_u32(t: u32, p: u32, inv: u64) -> u32 {
    let q = ((t as u64).wrapping_mul(inv) >> 32) as u32;
    let r = t.wrapping_sub(q.wrapping_mul(p));
    let d = r.wrapping_sub(p);
    let mask = ((d as i32) >> 31) as u32;
    d.wrapping_add(p & mask)
}

/// L1-tiled vectorizable kernel for fused integer recurrence loops (`IntRecLoop`).
/// Processes up to an entire scanline (e.g. 1000 px = 8 KB of `x`/`y`, L1-resident) per pass
/// over `lp.steps`, using branchless SSE2/NEON/AVX2-vectorizable `u32` Barrett reduction when
/// inputs & constants are provably overflow-free (`<= 32768`), falling back to exact `i64`.
#[inline(never)]
fn exec_int_rec_batch(lp: &IntRecLoop, xs: &mut [f64], ys: &mut [f64]) {
    let n = xs.len().min(ys.len());
    if n == 0 {
        return;
    }
    let u32_safe = lp.max_const <= 32768
        && xs[..n].iter().all(|&v| v >= 0.0 && v <= 32768.0)
        && ys[..n].iter().all(|&v| v >= 0.0 && v <= 32768.0);

    if u32_safe {
        // Exact 40-bit reciprocal modulo requires t_max * p < 2^40 and t_max * inv40 < 2^64,
        // both guaranteed with >16x margin whenever all inputs and constants are <= 4096.
        let fast40_safe = lp.max_const <= 4096
            && xs[..n].iter().all(|&v| v <= 4096.0)
            && ys[..n].iter().all(|&v| v <= 4096.0);

        // Process in L1-resident 64-pixel tiles (512 bytes for x+y) with hoisted step dispatch
        // outside the 64-lane vectorizable inner loop (8x fewer step loads than 8-lane tiles).
        let mut off = 0usize;
        while off < n {
            let cnt = (n - off).min(64);
            let mut x = [0u32; 64];
            let mut y = [0u32; 64];
            for l in 0..cnt {
                x[l] = xs[off + l] as i64 as u32;
                y[l] = ys[off + l] as i64 as u32;
            }
            for phase in &lp.phases {
                match phase {
                    IntRecPhase::ConstModAdd { p, inv, inv40, ck } => {
                        let p = *p;
                        if fast40_safe {
                            let inv40 = *inv40;
                            for &(c16, k16) in ck {
                                let k = k16 as u32;
                                if c16 == 0 {
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(yv).wrapping_add(k).wrapping_add(x[l]);
                                        let q = ((t as u64).wrapping_mul(inv40) >> 40) as u32;
                                        x[l] = yv;
                                        y[l] = t.wrapping_sub(q.wrapping_mul(p));
                                    }
                                } else {
                                    let c = c16 as u32;
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(c).wrapping_add(k).wrapping_add(x[l]);
                                        let q = ((t as u64).wrapping_mul(inv40) >> 40) as u32;
                                        x[l] = yv;
                                        y[l] = t.wrapping_sub(q.wrapping_mul(p));
                                    }
                                }
                            }
                        } else {
                            let inv = *inv;
                            for &(c16, k16) in ck {
                                let k = k16 as u32;
                                if c16 == 0 {
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(yv).wrapping_add(k).wrapping_add(x[l]);
                                        x[l] = yv;
                                        y[l] = barrett_mod_u32(t, p, inv);
                                    }
                                } else {
                                    let c = c16 as u32;
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(c).wrapping_add(k).wrapping_add(x[l]);
                                        x[l] = yv;
                                        y[l] = barrett_mod_u32(t, p, inv);
                                    }
                                }
                            }
                        }
                    }
                    IntRecPhase::ConstMask { mask, ck } => {
                        let mask = *mask;
                        for &(c16, k_xor) in ck {
                            let k = (k_xor & 0x7FFF) as u32;
                            let is_xor = (k_xor & 0x8000) != 0;
                            match (c16 == 0, is_xor) {
                                (true, false) => {
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(yv).wrapping_add(k).wrapping_add(x[l]) & mask;
                                        x[l] = yv;
                                        y[l] = t;
                                    }
                                }
                                (false, false) => {
                                    let c = c16 as u32;
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = yv.wrapping_mul(c).wrapping_add(k).wrapping_add(x[l]) & mask;
                                        x[l] = yv;
                                        y[l] = t;
                                    }
                                }
                                (true, true) => {
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = (yv.wrapping_mul(yv).wrapping_add(k) ^ x[l]) & mask;
                                        x[l] = yv;
                                        y[l] = t;
                                    }
                                }
                                (false, true) => {
                                    let c = c16 as u32;
                                    for l in 0..64 {
                                        let yv = y[l];
                                        let t = (yv.wrapping_mul(c).wrapping_add(k) ^ x[l]) & mask;
                                        x[l] = yv;
                                        y[l] = t;
                                    }
                                }
                            }
                        }
                    }
                    IntRecPhase::Generic(steps) => {
                        for st in steps {
                            let c = st.c as u32;
                            let k = st.k as u32;
                            let p = st.p as u32;
                            let inv = st.inv as u64;
                            for l in 0..cnt {
                                let yv = y[l];
                                let f = if (st.kind & 1) == 0 {
                                    yv.wrapping_mul(yv)
                                } else {
                                    yv.wrapping_mul(c)
                                };
                                let t1 = f.wrapping_add(k);
                                let t2 = if (st.kind & 2) == 0 {
                                    t1.wrapping_add(x[l])
                                } else {
                                    t1 ^ x[l]
                                };
                                x[l] = yv;
                                y[l] = if (st.kind & 4) != 0 {
                                    t2 & p
                                } else {
                                    barrett_mod_u32(t2, p, inv)
                                };
                            }
                        }
                    }
                }
            }
            for l in 0..cnt {
                xs[off + l] = x[l] as f64;
                ys[off + l] = y[l] as f64;
            }
            off += cnt;
        }
        return;
    }

    // Exact i64 fallback for arbitrary ranges.
    for l in 0..n {
        let mut xv = xs[l] as i64;
        let mut yv = ys[l] as i64;
        for st in &lp.steps {
            let f = if (st.kind & 1) == 0 {
                yv.wrapping_mul(yv)
            } else {
                yv.wrapping_mul(st.c as i64)
            };
            let t1 = f.wrapping_add(st.k as i64);
            let t2 = if (st.kind & 2) == 0 {
                t1.wrapping_add(xv)
            } else {
                t1 ^ xv
            };
            let t3 = if (st.kind & 4) != 0 {
                let p = st.p as i64;
                if t2 >= 0 || st.inv == 0 {
                    t2 & p
                } else {
                    t2 % (p + 1)
                }
            } else {
                fast_mod_i64(t2, st.p as i64, st.inv as u64)
            };
            xv = yv;
            yv = t3;
        }
        xs[l] = xv as f64;
        ys[l] = yv as f64;
    }
}

impl CompiledPs {
    fn eval_one(
        &self,
        domain: &[(f64, f64)],
        range: &[(f64, f64)],
        input: &[f64],
        out: &mut [f64],
        vm: &mut PsVm,
        limits: &Limits,
    ) -> Result<()> {
        vm.vals.clear();
        for (i, &(d0, d1)) in domain.iter().enumerate() {
            let x = safe_clamp(input.get(i).copied().unwrap_or(d0), d0, d1);
            vm.vals.push(PsVal::Num(x));
        }
        self.eval_from_pc(0, range, out, vm, limits)
    }

    fn eval_from_pc(
        &self,
        start_pc: usize,
        range: &[(f64, f64)],
        out: &mut [f64],
        vm: &mut PsVm,
        limits: &Limits,
    ) -> Result<()> {
        let stack = &mut vm.vals;
        let code = &self.code;
        let len = code.len();
        let max_stack = limits.max_ps_stack;
        let mut pc = start_pc;

        while pc < len {
            if stack.len() > max_stack {
                return Err(PdfError::LimitExceeded("PS stack overflow"));
            }
            match code[pc] {
                BcOp::Push(v) => stack.push(PsVal::Num(v)),
                BcOp::PushBool(b) => stack.push(PsVal::Bool(b)),
                BcOp::Jump(t) => {
                    pc = t as usize;
                    continue;
                }
                BcOp::JumpIfFalse(t) => {
                    let cond = stack.pop().map(PsVal::as_bool).unwrap_or(false);
                    if !cond {
                        pc = t as usize;
                        continue;
                    }
                }
                BcOp::IntRecLoop(id) => {
                    let n = stack.len();
                    if n >= 2 {
                        let mut x = [stack[n - 2].as_f64()];
                        let mut y = [stack[n - 1].as_f64()];
                        exec_int_rec_batch(&self.int_rec_loops[id as usize], &mut x, &mut y);
                        stack[n - 2] = PsVal::Num(x[0]);
                        stack[n - 1] = PsVal::Num(y[0]);
                    }
                }
                BcOp::RepeatSsa1(id) => {
                    let lp = &self.ssa_loops1[id as usize];
                    if stack.len() >= lp.window {
                        let base = stack.len() - lp.window;
                        let mut r = [0.0f64; 32];
                        for s in 0..lp.window {
                            r[s] = stack[base + s].as_f64();
                        }
                        exec_ssa_loop1_scalar(lp, &mut r, 0);
                        for s in 0..lp.window {
                            stack[base + s] = PsVal::Num(r[s]);
                        }
                    }
                }
                BcOp::RepeatSsa2(id) => {
                    let lp = &self.ssa_loops2[id as usize];
                    if stack.len() >= lp.window {
                        let base = stack.len() - lp.window;
                        let mut r = [0.0f64; 32];
                        for s in 0..lp.window {
                            r[s] = stack[base + s].as_f64();
                        }
                        exec_ssa_loop2_scalar(lp, &mut r, 0);
                        for s in 0..lp.window {
                            stack[base + s] = PsVal::Num(r[s]);
                        }
                    }
                }
                BcOp::AddConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        let v = top.as_f64() + c;
                        *top = PsVal::Num(if v.is_finite() { v } else { 0.0 });
                    }
                }
                BcOp::MulConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        let v = top.as_f64() * c;
                        *top = PsVal::Num(if v.is_finite() { v } else { 0.0 });
                    }
                }
                BcOp::DivConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        let v = top.as_f64() / c;
                        *top = PsVal::Num(if v.is_finite() { v } else { 0.0 });
                    }
                }
                BcOp::ModConst(p, inv) => {
                    if let Some(top) = stack.last_mut() {
                        let iv = top.as_f64() as i64;
                        *top = PsVal::Num(fast_mod_i64(iv, p, inv) as f64);
                    }
                }
                BcOp::AndConst(m) => {
                    if let Some(top) = stack.last_mut() {
                        *top = PsVal::Num(((top.as_f64() as i64) & m) as f64);
                    }
                }
                BcOp::LtConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        *top = PsVal::Bool(top.as_f64() < c);
                    }
                }
                BcOp::GtConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        *top = PsVal::Bool(top.as_f64() > c);
                    }
                }
                BcOp::LeConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        *top = PsVal::Bool(top.as_f64() <= c);
                    }
                }
                BcOp::GeConst(c) => {
                    if let Some(top) = stack.last_mut() {
                        *top = PsVal::Bool(top.as_f64() >= c);
                    }
                }
                BcOp::Sq => {
                    if let Some(top) = stack.last_mut() {
                        let a = top.as_f64();
                        let v = a * a;
                        *top = PsVal::Num(if v.is_finite() { v } else { 0.0 });
                    }
                }
                BcOp::DupSq => {
                    if let Some(&top) = stack.last() {
                        let a = top.as_f64();
                        let v = a * a;
                        stack.push(PsVal::Num(if v.is_finite() { v } else { 0.0 }));
                    }
                }
                BcOp::DupMulConst(c) => {
                    if let Some(&top) = stack.last() {
                        let v = top.as_f64() * c;
                        stack.push(PsVal::Num(if v.is_finite() { v } else { 0.0 }));
                    }
                }
                BcOp::ExchSub => bin(stack, |a, b| b - a),
                BcOp::Copy2 => {
                    let n = stack.len();
                    if n >= 2 {
                        let a = stack[n - 2];
                        let b = stack[n - 1];
                        stack.push(a);
                        stack.push(b);
                    }
                }
                BcOp::CopyConst(k) => {
                    let ku = k as usize;
                    if ku <= stack.len() && stack.len() + ku <= max_stack {
                        let start = stack.len() - ku;
                        for j in 0..ku {
                            let v = stack[start + j];
                            stack.push(v);
                        }
                    }
                }
                BcOp::IndexConst(idx) => {
                    let n = stack.len();
                    if idx < n {
                        let v = stack[n - 1 - idx];
                        stack.push(v);
                    }
                }
                BcOp::Roll3Down => {
                    let n = stack.len();
                    if n >= 3 {
                        let a = stack[n - 3];
                        stack[n - 3] = stack[n - 2];
                        stack[n - 2] = stack[n - 1];
                        stack[n - 1] = a;
                    }
                }
                BcOp::Roll3Up => {
                    let n = stack.len();
                    if n >= 3 {
                        let c = stack[n - 1];
                        stack[n - 1] = stack[n - 2];
                        stack[n - 2] = stack[n - 3];
                        stack[n - 3] = c;
                    }
                }
                BcOp::Roll3DownAdd => {
                    let n = stack.len();
                    if n >= 3 {
                        let a = stack[n - 3].as_f64();
                        let b = stack[n - 2];
                        let c = stack[n - 1].as_f64();
                        stack[n - 3] = b;
                        let v = c + a;
                        stack[n - 2] = PsVal::Num(if v.is_finite() { v } else { 0.0 });
                        stack.pop();
                    }
                }
                BcOp::Roll3DownXor => {
                    let n = stack.len();
                    if n >= 3 {
                        let a = stack[n - 3].as_f64() as i64;
                        let b = stack[n - 2];
                        let c = stack[n - 1].as_f64() as i64;
                        stack[n - 3] = b;
                        stack[n - 2] = PsVal::Num((c ^ a) as f64);
                        stack.pop();
                    }
                }
                BcOp::RollConst(cnt, shift) => {
                    let cu = cnt as usize;
                    if cu > 0 && cu <= stack.len() {
                        let start = stack.len() - cu;
                        stack[start..].rotate_right(shift as usize);
                    }
                }
                BcOp::Dup => {
                    if let Some(&top) = stack.last() {
                        stack.push(top);
                    }
                }
                BcOp::Pop => {
                    stack.pop();
                }
                BcOp::Exch => {
                    let n = stack.len();
                    if n >= 2 {
                        stack.swap(n - 1, n - 2);
                    }
                }
                BcOp::Copy => {
                    let k = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                    if k <= stack.len() && stack.len() + k <= max_stack {
                        let start = stack.len() - k;
                        for j in 0..k {
                            let v = stack[start + j];
                            stack.push(v);
                        }
                    }
                }
                BcOp::Index => {
                    let idx = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                    if idx < stack.len() {
                        let val = stack[stack.len() - 1 - idx];
                        stack.push(val);
                    }
                }
                BcOp::Roll => {
                    let j = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0);
                    let n = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                    if n > 0 && n <= stack.len() {
                        let shift = ((j % n as isize) + n as isize) as usize % n;
                        let start = stack.len() - n;
                        stack[start..].rotate_right(shift);
                    }
                }
                BcOp::Add => bin(stack, |a, b| a + b),
                BcOp::Sub => bin(stack, |a, b| a - b),
                BcOp::Mul => bin(stack, |a, b| a * b),
                BcOp::Div => bin(stack, |a, b| if b != 0.0 { a / b } else { 0.0 }),
                BcOp::Idiv => bin(stack, |a, b| {
                    let ib = b as i64;
                    if ib != 0 { (a as i64).wrapping_div(ib) as f64 } else { 0.0 }
                }),
                BcOp::Mod => bin(stack, |a, b| {
                    let ib = b as i64;
                    if ib != 0 { (a as i64).wrapping_rem(ib) as f64 } else { 0.0 }
                }),
                BcOp::Exp => bin(stack, |a, b| a.powf(b)),
                BcOp::Abs => unary(stack, |a| a.abs()),
                BcOp::Neg => unary(stack, |a| -a),
                BcOp::Ceiling => unary(stack, |a| a.ceil()),
                BcOp::Floor => unary(stack, |a| a.floor()),
                BcOp::Round => unary(stack, |a| a.round()),
                BcOp::Truncate => unary(stack, |a| a.trunc()),
                BcOp::Cvi => unary(stack, |a| a.trunc()),
                BcOp::Cvr => unary(stack, |a| a),
                BcOp::Sqrt => unary(stack, |a| a.max(0.0).sqrt()),
                BcOp::Ln => unary(stack, |a| a.max(1e-30).ln()),
                BcOp::Log => unary(stack, |a| a.max(1e-30).log10()),
                BcOp::Sin => unary(stack, |a| a.to_radians().sin()),
                BcOp::Cos => unary(stack, |a| a.to_radians().cos()),
                BcOp::Atan => bin(stack, |num, den| {
                    let deg = num.atan2(den).to_degrees();
                    if deg < 0.0 { deg + 360.0 } else { deg }
                }),
                BcOp::Eq => cmp(stack, |a, b| a == b),
                BcOp::Ne => cmp(stack, |a, b| a != b),
                BcOp::Gt => cmp(stack, |a, b| a > b),
                BcOp::Ge => cmp(stack, |a, b| a >= b),
                BcOp::Lt => cmp(stack, |a, b| a < b),
                BcOp::Le => cmp(stack, |a, b| a <= b),
                BcOp::And => {
                    if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                        match (a, b) {
                            (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x && y)),
                            _ => stack.push(PsVal::Num(((a.as_f64() as i64) & (b.as_f64() as i64)) as f64)),
                        }
                    }
                }
                BcOp::Or => {
                    if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                        match (a, b) {
                            (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x || y)),
                            _ => stack.push(PsVal::Num(((a.as_f64() as i64) | (b.as_f64() as i64)) as f64)),
                        }
                    }
                }
                BcOp::Xor => {
                    if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                        match (a, b) {
                            (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x ^ y)),
                            _ => stack.push(PsVal::Num(((a.as_f64() as i64) ^ (b.as_f64() as i64)) as f64)),
                        }
                    }
                }
                BcOp::Not => {
                    if let Some(a) = stack.pop() {
                        match a {
                            PsVal::Bool(x) => stack.push(PsVal::Bool(!x)),
                            PsVal::Num(n) => stack.push(PsVal::Num((!(n as i64)) as f64)),
                        }
                    }
                }
                BcOp::Bitshift => bin(stack, |a, b| {
                    let ia = a as i64 as u32;
                    let shift = b as i32;
                    if shift >= 32 || shift <= -32 {
                        0.0
                    } else if shift >= 0 {
                        ia.wrapping_shl(shift as u32) as f64
                    } else {
                        ia.wrapping_shr((-shift) as u32) as f64
                    }
                }),
            }
            pc += 1;
        }

        let n_out = out.len().min(range.len());
        for i in (0..n_out).rev() {
            let (r0, r1) = range[i];
            let v = match stack.pop() {
                Some(PsVal::Num(n)) => n,
                Some(PsVal::Bool(b)) => if b { 1.0 } else { 0.0 },
                None => 0.0,
            };
            out[i] = safe_clamp(v, r0, r1);
        }
        Ok(())
    }

    /// General batched evaluator. Uses large row-sized chunks (up to 1024 px) when `IntRecLoop`
    /// is present so the step table is streamed once per row instead of once per 64 px, and
    /// 64-pixel stack chunks otherwise (running `RepeatSsa1`/`RepeatSsa2` in 8-lane SIMD + Brent
    /// cycle detection), seamlessly falling back to `eval_from_pc` on any remaining branch epilogue.
    fn eval_batch_general(
        &self,
        domain: &[(f64, f64)],
        range: &[(f64, f64)],
        xs: &[f64],
        ys: &[f64],
        out: &mut [[f64; 4]],
        limits: &Limits,
    ) -> Result<()> {
        const MAX_S: usize = 32;
        let total = xs.len().min(ys.len()).min(out.len());
        let max_b = if !self.int_rec_loops.is_empty() {
            total.clamp(1, 1024)
        } else {
            total.clamp(1, 64)
        };
        let (dx0, dx1) = domain[0];
        let (dy0, dy1) = domain[1];
        let n_out = range.len().min(4);
        let mut vm = PsVm::new();
        let mut fstack: Vec<Vec<f64>> = (0..MAX_S).map(|_| vec![0.0f64; max_b]).collect();

        let mut offset = 0usize;
        while offset < total {
            let n = (total - offset).min(max_b);
            let mut sp = 2usize;
            for l in 0..n {
                fstack[0][l] = safe_clamp(xs[offset + l], dx0, dx1);
                fstack[1][l] = safe_clamp(ys[offset + l], dy0, dy1);
            }

            let code = &self.code;
            let mut pc = 0usize;
            let mut fell_back = false;

            while pc < code.len() {
                match code[pc] {
                    BcOp::IntRecLoop(id) => {
                        if sp >= 2 {
                            let (lo, hi) = fstack.split_at_mut(sp - 1);
                            exec_int_rec_batch(
                                &self.int_rec_loops[id as usize],
                                &mut lo[sp - 2][..n],
                                &mut hi[0][..n],
                            );
                        }
                    }
                    BcOp::RepeatSsa1(id) => {
                        let lp = &self.ssa_loops1[id as usize];
                        if sp >= lp.window {
                            let base = sp - lp.window;
                            let mut l = 0usize;
                            while l + 8 <= n {
                                let mut r8 = [[0.0f64; 8]; 32];
                                for s in 0..lp.window {
                                    r8[s].copy_from_slice(&fstack[base + s][l..l + 8]);
                                }
                                exec_ssa_loop1_8(lp, &mut r8);
                                for s in 0..lp.window {
                                    fstack[base + s][l..l + 8].copy_from_slice(&r8[s]);
                                }
                                l += 8;
                            }
                            while l < n {
                                let mut sr = [0.0f64; 32];
                                for s in 0..lp.window {
                                    sr[s] = fstack[base + s][l];
                                }
                                exec_ssa_loop1_scalar(lp, &mut sr, 0);
                                for s in 0..lp.window {
                                    fstack[base + s][l] = sr[s];
                                }
                                l += 1;
                            }
                        }
                    }
                    BcOp::RepeatSsa2(id) => {
                        let lp = &self.ssa_loops2[id as usize];
                        if sp >= lp.window {
                            let base = sp - lp.window;
                            let mut l = 0usize;
                            while l + 8 <= n {
                                let mut r8 = [[0.0f64; 8]; 32];
                                for s in 0..lp.window {
                                    r8[s].copy_from_slice(&fstack[base + s][l..l + 8]);
                                }
                                exec_ssa_loop2_8(lp, &mut r8);
                                for s in 0..lp.window {
                                    fstack[base + s][l..l + 8].copy_from_slice(&r8[s]);
                                }
                                l += 8;
                            }
                            while l < n {
                                let mut sr = [0.0f64; 32];
                                for s in 0..lp.window {
                                    sr[s] = fstack[base + s][l];
                                }
                                exec_ssa_loop2_scalar(lp, &mut sr, 0);
                                for s in 0..lp.window {
                                    fstack[base + s][l] = sr[s];
                                }
                                l += 1;
                            }
                        }
                    }
                    BcOp::Push(v) => {
                        if sp < MAX_S {
                            fstack[sp][..n].fill(v);
                            sp += 1;
                        }
                    }
                    BcOp::Dup => {
                        if sp > 0 && sp < MAX_S {
                            let (lo, hi) = fstack.split_at_mut(sp);
                            hi[0][..n].copy_from_slice(&lo[sp - 1][..n]);
                            sp += 1;
                        }
                    }
                    BcOp::Pop => {
                        sp = sp.saturating_sub(1);
                    }
                    BcOp::Exch => {
                        if sp >= 2 {
                            fstack.swap(sp - 1, sp - 2);
                        }
                    }
                    BcOp::Copy2 => {
                        if sp >= 2 && sp + 2 <= MAX_S {
                            let (lo, hi) = fstack.split_at_mut(sp);
                            hi[0][..n].copy_from_slice(&lo[sp - 2][..n]);
                            hi[1][..n].copy_from_slice(&lo[sp - 1][..n]);
                            sp += 2;
                        }
                    }
                    BcOp::CopyConst(k) => {
                        let ku = k as usize;
                        if sp >= ku && sp + ku <= MAX_S {
                            for j in 0..ku {
                                let src = sp - ku + j;
                                let dst = sp + j;
                                for l in 0..n {
                                    fstack[dst][l] = fstack[src][l];
                                }
                            }
                            sp += ku;
                        }
                    }
                    BcOp::IndexConst(idx) => {
                        if idx < sp && sp < MAX_S {
                            let src = sp - 1 - idx;
                            for l in 0..n {
                                fstack[sp][l] = fstack[src][l];
                            }
                            sp += 1;
                        }
                    }
                    BcOp::Roll3Down => {
                        if sp >= 3 {
                            fstack[sp - 3..sp].rotate_left(1);
                        }
                    }
                    BcOp::Roll3Up => {
                        if sp >= 3 {
                            fstack[sp - 3..sp].rotate_right(1);
                        }
                    }
                    BcOp::Roll3DownAdd => {
                        if sp >= 3 {
                            fstack[sp - 3..sp].rotate_left(1);
                            let (lo, hi) = fstack.split_at_mut(sp - 1);
                            for l in 0..n {
                                lo[sp - 2][l] += hi[0][l];
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Roll3DownXor => {
                        if sp >= 3 {
                            fstack[sp - 3..sp].rotate_left(1);
                            let (lo, hi) = fstack.split_at_mut(sp - 1);
                            for l in 0..n {
                                lo[sp - 2][l] = ((lo[sp - 2][l] as i64) ^ (hi[0][l] as i64)) as f64;
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::RollConst(cnt, shift) => {
                        let cu = cnt as usize;
                        if cu > 0 && cu <= sp {
                            fstack[sp - cu..sp].rotate_right(shift as usize);
                        }
                    }
                    BcOp::AddConst(c) => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] += c;
                            }
                        }
                    }
                    BcOp::MulConst(c) => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] *= c;
                            }
                        }
                    }
                    BcOp::DivConst(c) => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] /= c;
                            }
                        }
                    }
                    BcOp::ModConst(p, inv) => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] =
                                    fast_mod_i64(fstack[sp - 1][l] as i64, p, inv) as f64;
                            }
                        }
                    }
                    BcOp::AndConst(m) => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = ((fstack[sp - 1][l] as i64) & m) as f64;
                            }
                        }
                    }
                    BcOp::Sq => {
                        if sp > 0 {
                            for l in 0..n {
                                let v = fstack[sp - 1][l];
                                fstack[sp - 1][l] = v * v;
                            }
                        }
                    }
                    BcOp::DupSq => {
                        if sp > 0 && sp < MAX_S {
                            for l in 0..n {
                                let v = fstack[sp - 1][l];
                                fstack[sp][l] = v * v;
                            }
                            sp += 1;
                        }
                    }
                    BcOp::DupMulConst(c) => {
                        if sp > 0 && sp < MAX_S {
                            for l in 0..n {
                                fstack[sp][l] = fstack[sp - 1][l] * c;
                            }
                            sp += 1;
                        }
                    }
                    BcOp::Add => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] += fstack[sp - 1][l];
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Sub => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] -= fstack[sp - 1][l];
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::ExchSub => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] = fstack[sp - 1][l] - fstack[sp - 2][l];
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Mul => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] *= fstack[sp - 1][l];
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Div => {
                        if sp >= 2 {
                            for l in 0..n {
                                let b = fstack[sp - 1][l];
                                fstack[sp - 2][l] =
                                    if b != 0.0 { fstack[sp - 2][l] / b } else { 0.0 };
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Cvi | BcOp::Truncate => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].trunc();
                            }
                        }
                    }
                    BcOp::Cvr => {}
                    BcOp::Abs => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].abs();
                            }
                        }
                    }
                    BcOp::Neg => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = -fstack[sp - 1][l];
                            }
                        }
                    }
                    BcOp::Floor => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].floor();
                            }
                        }
                    }
                    BcOp::Ceiling => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].ceil();
                            }
                        }
                    }
                    BcOp::Round => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].round();
                            }
                        }
                    }
                    BcOp::Sqrt => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].max(0.0).sqrt();
                            }
                        }
                    }
                    BcOp::Sin => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].to_radians().sin();
                            }
                        }
                    }
                    BcOp::Cos => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].to_radians().cos();
                            }
                        }
                    }
                    BcOp::Xor => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] =
                                    ((fstack[sp - 2][l] as i64) ^ (fstack[sp - 1][l] as i64)) as f64;
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::And => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] =
                                    ((fstack[sp - 2][l] as i64) & (fstack[sp - 1][l] as i64)) as f64;
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Or => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] =
                                    ((fstack[sp - 2][l] as i64) | (fstack[sp - 1][l] as i64)) as f64;
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Mod => {
                        if sp >= 2 {
                            for l in 0..n {
                                let ib = fstack[sp - 1][l] as i64;
                                fstack[sp - 2][l] = if ib != 0 {
                                    ((fstack[sp - 2][l] as i64).wrapping_rem(ib)) as f64
                                } else {
                                    0.0
                                };
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Idiv => {
                        if sp >= 2 {
                            for l in 0..n {
                                let ib = fstack[sp - 1][l] as i64;
                                fstack[sp - 2][l] = if ib != 0 {
                                    ((fstack[sp - 2][l] as i64).wrapping_div(ib)) as f64
                                } else {
                                    0.0
                                };
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Exp => {
                        if sp >= 2 {
                            for l in 0..n {
                                fstack[sp - 2][l] = fstack[sp - 2][l].powf(fstack[sp - 1][l]);
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Ln => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].max(1e-30).ln();
                            }
                        }
                    }
                    BcOp::Log => {
                        if sp > 0 {
                            for l in 0..n {
                                fstack[sp - 1][l] = fstack[sp - 1][l].max(1e-30).log10();
                            }
                        }
                    }
                    BcOp::Atan => {
                        if sp >= 2 {
                            for l in 0..n {
                                let deg = fstack[sp - 2][l].atan2(fstack[sp - 1][l]).to_degrees();
                                fstack[sp - 2][l] = if deg < 0.0 { deg + 360.0 } else { deg };
                            }
                            sp -= 1;
                        }
                    }
                    BcOp::Bitshift => {
                        if sp >= 2 {
                            for l in 0..n {
                                let ia = fstack[sp - 2][l] as i64 as u32;
                                let shift = fstack[sp - 1][l] as i32;
                                fstack[sp - 2][l] = if shift >= 32 || shift <= -32 {
                                    0.0
                                } else if shift >= 0 {
                                    ia.wrapping_shl(shift as u32) as f64
                                } else {
                                    ia.wrapping_shr((-shift) as u32) as f64
                                };
                            }
                            sp -= 1;
                        }
                    }
                    // Remaining branches or dynamic stack ops: finish the tail scalar per lane.
                    _ => {
                        for l in 0..n {
                            vm.vals.clear();
                            for s in 0..sp {
                                vm.vals.push(PsVal::Num(fstack[s][l]));
                            }
                            let mut tmp = [0.0f64; 4];
                            self.eval_from_pc(pc, range, &mut tmp[..n_out], &mut vm, limits)?;
                            out[offset + l] = tmp;
                        }
                        fell_back = true;
                        break;
                    }
                }
                pc += 1;
            }

            if !fell_back {
                for i in (0..n_out).rev() {
                    let (r0, r1) = range[i];
                    if sp > 0 {
                        sp -= 1;
                        for l in 0..n {
                            let v = fstack[sp][l];
                            out[offset + l][i] = if v.is_finite() { safe_clamp(v, r0, r1) } else { r0 };
                        }
                    } else {
                        for l in 0..n {
                            out[offset + l][i] = r0;
                        }
                    }
                }
            }
            offset += n;
        }
        Ok(())
    }
}

fn unary(stack: &mut Vec<PsVal>, f: impl FnOnce(f64) -> f64) {
    if let Some(a) = stack.pop() {
        let v = f(a.as_f64());
        stack.push(PsVal::Num(if v.is_finite() { v } else { 0.0 }));
    }
}

fn bin(stack: &mut Vec<PsVal>, f: impl FnOnce(f64, f64) -> f64) {
    if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
        let v = f(a.as_f64(), b.as_f64());
        stack.push(PsVal::Num(if v.is_finite() { v } else { 0.0 }));
    }
}

fn cmp(stack: &mut Vec<PsVal>, f: impl FnOnce(f64, f64) -> bool) {
    if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
        stack.push(PsVal::Bool(f(a.as_f64(), b.as_f64())));
    }
}
