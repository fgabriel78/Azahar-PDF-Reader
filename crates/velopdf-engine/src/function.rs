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
        ops: Vec<PsOp>,
    },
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
        if depth > limits.max_recursion_depth {
            return Err(PdfError::LimitExceeded("function nesting depth"));
        }
        *nodes += 1;
        if *nodes > 4_000 {
            return Err(PdfError::LimitExceeded("function graph node count"));
        }
        let raw_dict = obj
            .as_dict()
            .ok_or_else(|| PdfError::FunctionError("function is not a dict/stream".to_string()))?;
        // Resolve indirect references in function entries (e.g. `/Bounds 25 0 R`, `/Encode 26 0 R`).
        let mut owned_dict = raw_dict.clone();
        for key in [
            "FunctionType", "Domain", "Range", "Size", "BitsPerSample", "Encode", "Decode", "C0",
            "C1", "N", "Functions", "Bounds",
        ] {
            if let Some(v) = raw_dict.get(key) {
                if v.as_ref().is_some() {
                    if let Some((resolved, _)) = resolve(v) {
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
                            functions.push(Arc::clone(cached));
                            continue;
                        }
                    }
                    let parsed = if let Some((res_obj, res_data)) = resolve(f) {
                        Arc::new(PdfFunction::from_object_resolved(
                            &res_obj,
                            res_data.as_deref(),
                            limits,
                            resolve,
                            cache,
                            nodes,
                            depth + 1,
                        )?)
                    } else {
                        Arc::new(PdfFunction::from_object_resolved(
                            f,
                            None,
                            limits,
                            resolve,
                            cache,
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
                Ok(PdfFunction::Type4PostScript { domain, range, ops })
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
        }
    }

    pub fn eval(&self, input: &[f64]) -> Result<Vec<f64>> {
        self.eval_with_limits(input, &Limits::default())
    }

    pub fn eval_with_limits(&self, input: &[f64], limits: &Limits) -> Result<Vec<f64>> {
        match self {
            PdfFunction::Type2Exponential {
                domain,
                range,
                c0,
                c1,
                n,
            } => {
                let (d0, d1) = domain.first().copied().unwrap_or((0.0, 1.0));
                let x = input.first().copied().unwrap_or(0.0).clamp(d0, d1);
                let xn = if *n == 1.0 { x } else { x.powf(*n) };
                let out_len = c0.len().max(c1.len());
                let mut out = Vec::with_capacity(out_len);
                for i in 0..out_len {
                    let a = c0.get(i).copied().unwrap_or(0.0);
                    let b = c1.get(i).copied().unwrap_or(1.0);
                    let mut v = a + xn * (b - a);
                    if let Some(r) = range.as_ref().and_then(|rv| rv.get(i)) {
                        v = v.clamp(r.0, r.1);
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
                let x = input.first().copied().unwrap_or(0.0).clamp(d0, d1);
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
                    let x = input.get(i).copied().unwrap_or(d0).clamp(d0, d1);
                    let (e0, e1) = encode.get(i).copied().unwrap_or((0.0, (size[i] - 1) as f64));
                    let denom = d1 - d0;
                    let t = if denom.abs() > 1e-18 {
                        e0 + (x - d0) * (e1 - e0) / denom
                    } else {
                        e0
                    };
                    coords.push(t.clamp(0.0, (size[i].saturating_sub(1)) as f64));
                }

                // 1D linear interpolation fast path; nearest-neighbor for multi-D fallback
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
                        let mapped = (dec0 + v * (dec1 - dec0)).clamp(range[j].0, range[j].1);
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
                    out.push((dec0 + v * (dec1 - dec0)).clamp(range[j].0, range[j].1));
                }
                Ok(out)
            }
            PdfFunction::Type4PostScript { domain, range, ops } => {
                let mut stack: Vec<PsVal> = Vec::with_capacity(32);
                for (i, &(d0, d1)) in domain.iter().enumerate() {
                    let x = input.get(i).copied().unwrap_or(d0).clamp(d0, d1);
                    stack.push(PsVal::Num(x));
                }
                let mut op_count = 0usize;
                exec_ps(ops, &mut stack, &mut op_count, limits, 0)?;
                let mut out = vec![0.0; range.len()];
                for (i, &(r0, r1)) in range.iter().enumerate().rev() {
                    let v = match stack.pop() {
                        Some(PsVal::Num(n)) => n,
                        Some(PsVal::Bool(b)) => if b { 1.0 } else { 0.0 },
                        None => 0.0,
                    };
                    out[i] = v.clamp(r0, r1);
                }
                Ok(out)
            }
        }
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
    let (ops, _) = parse_ps_block(code, pos, limits, 0)?;
    Ok(ops)
}

fn parse_ps_block(
    code: &[u8],
    mut pos: usize,
    limits: &Limits,
    depth: usize,
) -> Result<(Vec<PsOp>, usize)> {
    if depth > limits.max_recursion_depth {
        return Err(PdfError::LimitExceeded("PS function nesting depth"));
    }
    let mut ops = Vec::new();
    let mut total_tokens = 0usize;
    while pos < code.len() {
        total_tokens += 1;
        if total_tokens > limits.max_ps_ops {
            return Err(PdfError::LimitExceeded("PS function length"));
        }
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
            let (inner, next) = parse_ps_block(code, pos + 1, limits, depth + 1)?;
            ops.push(PsOp::Proc(inner));
            pos = next;
            continue;
        }
        if b == b'}' {
            return Ok((ops, pos + 1));
        }
        let start = pos;
        while pos < code.len()
            && !crate::lexer::is_whitespace(code[pos])
            && !matches!(code[pos], b'{' | b'}' | b'%')
        {
            pos += 1;
        }
        let tok = std::str::from_utf8(&code[start..pos]).unwrap_or("");
        if let Ok(v) = tok.parse::<f64>() {
            ops.push(PsOp::Push(v));
        } else {
            let op = match tok {
                "true" => PsOp::PushBool(true),
                "false" => PsOp::PushBool(false),
                "abs" => PsOp::Abs,
                "add" => PsOp::Add,
                "and" => PsOp::And,
                "atan" => PsOp::Atan,
                "bitshift" => PsOp::Bitshift,
                "ceiling" => PsOp::Ceiling,
                "copy" => PsOp::Copy,
                "cos" => PsOp::Cos,
                "cvi" => PsOp::Cvi,
                "cvr" => PsOp::Cvr,
                "div" => PsOp::Div,
                "dup" => PsOp::Dup,
                "eq" => PsOp::Eq,
                "exch" => PsOp::Exch,
                "exp" => PsOp::Exp,
                "floor" => PsOp::Floor,
                "ge" => PsOp::Ge,
                "gt" => PsOp::Gt,
                "idiv" => PsOp::Idiv,
                "if" => PsOp::If,
                "ifelse" => PsOp::IfElse,
                "index" => PsOp::Index,
                "le" => PsOp::Le,
                "ln" => PsOp::Ln,
                "log" => PsOp::Log,
                "lt" => PsOp::Lt,
                "mod" => PsOp::Mod,
                "mul" => PsOp::Mul,
                "ne" => PsOp::Ne,
                "neg" => PsOp::Neg,
                "not" => PsOp::Not,
                "or" => PsOp::Or,
                "pop" => PsOp::Pop,
                "roll" => PsOp::Roll,
                "round" => PsOp::Round,
                "sin" => PsOp::Sin,
                "sqrt" => PsOp::Sqrt,
                "sub" => PsOp::Sub,
                "truncate" => PsOp::Truncate,
                "xor" => PsOp::Xor,
                _ => continue,
            };
            ops.push(op);
        }
    }
    Ok((ops, pos))
}

fn exec_ps(
    ops: &[PsOp],
    stack: &mut Vec<PsVal>,
    op_count: &mut usize,
    limits: &Limits,
    depth: usize,
) -> Result<()> {
    if depth > limits.max_recursion_depth {
        return Err(PdfError::LimitExceeded("PS execution depth"));
    }
    let mut pending_procs: Vec<&[PsOp]> = Vec::new();
    for op in ops {
        *op_count += 1;
        if *op_count > limits.max_ps_ops {
            return Err(PdfError::LimitExceeded("PS operation count"));
        }
        if stack.len() > limits.max_ps_stack {
            return Err(PdfError::LimitExceeded("PS stack overflow"));
        }
        match op {
            PsOp::Push(v) => stack.push(PsVal::Num(*v)),
            PsOp::PushBool(b) => stack.push(PsVal::Bool(*b)),
            PsOp::Proc(p) => pending_procs.push(p.as_slice()),
            PsOp::If => {
                let proc = pending_procs.pop();
                let cond = stack.pop().map(PsVal::as_bool).unwrap_or(false);
                if cond {
                    if let Some(p) = proc {
                        exec_ps(p, stack, op_count, limits, depth + 1)?;
                    }
                }
            }
            PsOp::IfElse => {
                let p_false = pending_procs.pop();
                let p_true = pending_procs.pop();
                let cond = stack.pop().map(PsVal::as_bool).unwrap_or(false);
                if cond {
                    if let Some(p) = p_true {
                        exec_ps(p, stack, op_count, limits, depth + 1)?;
                    }
                } else if let Some(p) = p_false {
                    exec_ps(p, stack, op_count, limits, depth + 1)?;
                }
            }
            PsOp::Dup => {
                if let Some(&top) = stack.last() {
                    stack.push(top);
                }
            }
            PsOp::Pop => {
                stack.pop();
            }
            PsOp::Exch => {
                let n = stack.len();
                if n >= 2 {
                    stack.swap(n - 1, n - 2);
                }
            }
            PsOp::Copy => {
                let k = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                if k <= stack.len() && stack.len() + k <= limits.max_ps_stack {
                    let start = stack.len() - k;
                    let slice: Vec<PsVal> = stack[start..].to_vec();
                    stack.extend(slice);
                }
            }
            PsOp::Index => {
                let idx = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                if idx < stack.len() {
                    let val = stack[stack.len() - 1 - idx];
                    stack.push(val);
                }
            }
            PsOp::Roll => {
                let j = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0);
                let n = stack.pop().map(|v| v.as_f64() as isize).unwrap_or(0).max(0) as usize;
                if n > 0 && n <= stack.len() {
                    let shift = ((j % n as isize) + n as isize) as usize % n;
                    let start = stack.len() - n;
                    stack[start..].rotate_right(shift);
                }
            }
            PsOp::Add => bin(stack, |a, b| a + b),
            PsOp::Sub => bin(stack, |a, b| a - b),
            PsOp::Mul => bin(stack, |a, b| a * b),
            PsOp::Div => bin(stack, |a, b| if b != 0.0 { a / b } else { 0.0 }),
            PsOp::Idiv => bin(stack, |a, b| {
                let ib = b as i64;
                if ib != 0 { (a as i64).wrapping_div(ib) as f64 } else { 0.0 }
            }),
            PsOp::Mod => bin(stack, |a, b| {
                let ib = b as i64;
                if ib != 0 { (a as i64).wrapping_rem(ib) as f64 } else { 0.0 }
            }),
            PsOp::Exp => bin(stack, |a, b| a.powf(b)),
            PsOp::Abs => unary(stack, |a| a.abs()),
            PsOp::Neg => unary(stack, |a| -a),
            PsOp::Ceiling => unary(stack, |a| a.ceil()),
            PsOp::Floor => unary(stack, |a| a.floor()),
            PsOp::Round => unary(stack, |a| a.round()),
            PsOp::Truncate => unary(stack, |a| a.trunc()),
            PsOp::Cvi => unary(stack, |a| a.trunc()),
            PsOp::Cvr => unary(stack, |a| a),
            PsOp::Sqrt => unary(stack, |a| a.max(0.0).sqrt()),
            PsOp::Ln => unary(stack, |a| a.max(1e-30).ln()),
            PsOp::Log => unary(stack, |a| a.max(1e-30).log10()),
            PsOp::Sin => unary(stack, |a| a.to_radians().sin()),
            PsOp::Cos => unary(stack, |a| a.to_radians().cos()),
            PsOp::Atan => bin(stack, |num, den| {
                let deg = num.atan2(den).to_degrees();
                if deg < 0.0 { deg + 360.0 } else { deg }
            }),
            PsOp::Eq => cmp(stack, |a, b| a == b),
            PsOp::Ne => cmp(stack, |a, b| a != b),
            PsOp::Gt => cmp(stack, |a, b| a > b),
            PsOp::Ge => cmp(stack, |a, b| a >= b),
            PsOp::Lt => cmp(stack, |a, b| a < b),
            PsOp::Le => cmp(stack, |a, b| a <= b),
            PsOp::And => {
                if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                    match (a, b) {
                        (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x && y)),
                        _ => stack.push(PsVal::Num(((a.as_f64() as i64) & (b.as_f64() as i64)) as f64)),
                    }
                }
            }
            PsOp::Or => {
                if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                    match (a, b) {
                        (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x || y)),
                        _ => stack.push(PsVal::Num(((a.as_f64() as i64) | (b.as_f64() as i64)) as f64)),
                    }
                }
            }
            PsOp::Xor => {
                if let (Some(b), Some(a)) = (stack.pop(), stack.pop()) {
                    match (a, b) {
                        (PsVal::Bool(x), PsVal::Bool(y)) => stack.push(PsVal::Bool(x ^ y)),
                        _ => stack.push(PsVal::Num(((a.as_f64() as i64) ^ (b.as_f64() as i64)) as f64)),
                    }
                }
            }
            PsOp::Not => {
                if let Some(a) = stack.pop() {
                    match a {
                        PsVal::Bool(x) => stack.push(PsVal::Bool(!x)),
                        PsVal::Num(n) => stack.push(PsVal::Num((!(n as i64)) as f64)),
                    }
                }
            }
            PsOp::Bitshift => bin(stack, |a, b| {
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
    }
    Ok(())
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
