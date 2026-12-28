use std::collections::HashMap;
use std::sync::Arc;

use crate::color::{lum, BlendMode, ColorSpace};
use crate::document::{Document, PageEntry};
use crate::filter::{decode_jpeg, extract_filters};
use crate::font::{parse_cid_cmap, parse_tounicode_cmap, LoadedFont};
use crate::function::PdfFunction;
use crate::lexer::{Lexer, Token};
use crate::limits::{Limits, PdfError, Result};
use crate::object::{
    mat_invert, mat_mul, mat_transform_point, parse_matrix, parse_rect, Dict, ObjRef, PdfObject,
    PdfStream, IDENTITY_MAT,
};
use crate::path::{stroke_to_path, FillRule, LineCap, LineJoin, Path, StrokeStyle};
use crate::raster::{ClipMask, Pixmap};
use crate::shading::{parse_patch_mesh, parse_type4_mesh, parse_type5_mesh, Shading};

const MAX_FORM_CALLS: usize = 50_000;
const MAX_FORM_DEPTH: usize = 16;
const MAX_PATTERN_DEPTH: usize = 8;
const MAX_SMASK_CALLS: usize = 64;
const MAX_GLYPH_DRAWS: usize = 100_000;

struct CachedForm {
    data: Vec<u8>,
    bbox: Option<[f64; 4]>,
    matrix: [f64; 6],
    resources: Option<Arc<Dict>>,
    group: Option<Dict>,
}

#[derive(Clone)]
struct GraphicsState {
    ctm: [f64; 6],
    clip: Option<ClipMask>,
    smask: Option<Vec<u8>>, // Per-pixel soft mask alpha (same size as pixmap), replaces previous
    stroke_cs: ColorSpace,
    fill_cs: ColorSpace,
    stroke_color: Vec<f64>,
    fill_color: Vec<f64>,
    stroke_pattern: Option<String>,
    fill_pattern: Option<String>,
    stroke_alpha: f32,
    fill_alpha: f32,
    blend_mode: BlendMode,
    stroke: StrokeStyle,
    font_name: Option<String>,
    font_size: f64,
    char_space: f64,
    word_space: f64,
    horiz_scale: f64,
    leading: f64,
    text_render_mode: i64,
    text_rise: f64,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: IDENTITY_MAT,
            clip: None,
            smask: None,
            stroke_cs: ColorSpace::DeviceGray,
            fill_cs: ColorSpace::DeviceGray,
            stroke_color: vec![0.0],
            fill_color: vec![0.0],
            stroke_pattern: None,
            fill_pattern: None,
            stroke_alpha: 1.0,
            fill_alpha: 1.0,
            blend_mode: BlendMode::Normal,
            stroke: StrokeStyle::default(),
            font_name: None,
            font_size: 12.0,
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale: 100.0,
            leading: 0.0,
            text_render_mode: 0,
            text_rise: 0.0,
        }
    }
}

pub fn render_page_internal(
    doc: &Document,
    page: &PageEntry,
    width: u32,
    height: u32,
    extra_rotate_deg: i32,
) -> Result<Pixmap> {
    // Per ISO 32000 §11.4.7, a page is an isolated transparent group; white paper is
    // composited only at the very end (in `to_rgb_bytes`).
    let mut pixmap = Pixmap::new_transparent(width, height)
        .ok_or(PdfError::LimitExceeded("pixmap allocation"))?;

    let vb = page.view_box();
    let vw = (vb[2] - vb[0]).abs().max(1e-6);
    let vh = (vb[3] - vb[1]).abs().max(1e-6);
    let total_rot = ((page.rotate + extra_rotate_deg) % 360 + 360) % 360;
    let base_ctm = build_page_ctm(vb, vw, vh, width as f64, height as f64, total_rot);

    let contents_bytes = collect_page_contents(doc, &page.dict)?;
    let mut font_cache: HashMap<String, LoadedFont> = HashMap::new();
    let mut form_cache: HashMap<ObjRef, CachedForm> = HashMap::new();

    if !contents_bytes.is_empty() {
        let mut interp = Interpreter {
            doc,
            pixmap: &mut pixmap,
            initial_ctm: base_ctm,
            gstate: GraphicsState {
                ctm: base_ctm,
                ..Default::default()
            },
            gstate_stack: Vec::new(),
            current_path: Path::new(),
            pending_clip: None,
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache: &mut font_cache,
            form_cache: &mut form_cache,
            limits: &doc.limits,
            op_count: 0,
            form_calls: 0,
            smask_calls: 0,
            glyph_draws: 0,
            text_steps: 0,
            image_pixels_decoded: 0,
            depth: 0,
            pattern_depth: 0,
            in_compat: false,
            text_clip_path: Path::new(),
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            knockout: false,
            active_forms: Vec::new(),
            active_patterns: Vec::new(),
            active_type3: Vec::new(),
        };
        let _ = interp.execute_stream(&contents_bytes, &page.resources);
    }

    render_annotations(doc, page, base_ctm, &mut pixmap, &mut font_cache, &mut form_cache);
    Ok(pixmap)
}

fn build_page_ctm(vb: [f64; 4], vw: f64, vh: f64, pw: f64, ph: f64, rot: i32) -> [f64; 6] {
    let t_origin = [1.0, 0.0, 0.0, 1.0, -vb[0], -vb[1]];
    let (r_mat, rw, rh) = match rot {
        90 => ([0.0, -1.0, 1.0, 0.0, 0.0, vw], vh, vw),
        180 => ([-1.0, 0.0, 0.0, -1.0, vw, vh], vw, vh),
        270 => ([0.0, 1.0, -1.0, 0.0, vh, 0.0], vh, vw),
        _ => (IDENTITY_MAT, vw, vh),
    };
    let sx = pw / rw.max(1e-6);
    let sy = ph / rh.max(1e-6);
    let scale_flip = [sx, 0.0, 0.0, -sy, 0.0, ph];
    mat_mul(mat_mul(t_origin, r_mat), scale_flip)
}

fn collect_page_contents(doc: &Document, page_dict: &Dict) -> Result<Vec<u8>> {
    let Some(contents) = page_dict.get("Contents") else {
        return Ok(Vec::new());
    };
    let resolved = doc.resolve(contents)?;
    match resolved {
        PdfObject::Stream(stm) => doc.decode_stream(&stm, contents.as_ref()),
        PdfObject::Array(arr) => {
            let mut combined = Vec::new();
            for item in arr {
                let r = item.as_ref();
                if let Ok(PdfObject::Stream(stm)) = doc.resolve(&item) {
                    if let Ok(decoded) = doc.decode_stream(&stm, r) {
                        if combined.len().saturating_add(decoded.len())
                            > doc.limits.max_stream_decode_bytes
                        {
                            return Err(PdfError::LimitExceeded("combined page contents"));
                        }
                        combined.extend_from_slice(&decoded);
                        combined.push(b'\n');
                    }
                }
            }
            Ok(combined)
        }
        _ => Ok(Vec::new()),
    }
}

fn render_annotations(
    doc: &Document,
    page: &PageEntry,
    base_ctm: [f64; 6],
    pixmap: &mut Pixmap,
    font_cache: &mut HashMap<String, LoadedFont>,
    form_cache: &mut HashMap<ObjRef, CachedForm>,
) {
    let Some(annots_obj) = page.dict.get("Annots") else {
        return;
    };
    let Ok(PdfObject::Array(annots)) = doc.resolve(annots_obj) else {
        return;
    };
    for annot_ref in annots {
        let Ok(annot) = doc.resolve(&annot_ref) else {
            continue;
        };
        let Some(adict) = annot.as_dict() else {
            continue;
        };
        let flags = adict.get("F").and_then(|o| o.as_int()).unwrap_or(0);
        if (flags & 0x02) != 0 || (flags & 0x20) != 0 {
            continue;
        }
        let Some(rect) = adict
            .get("Rect")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o))
        else {
            continue;
        };
        if (rect[2] - rect[0]).abs() < 0.5 || (rect[3] - rect[1]).abs() < 0.5 {
            continue;
        }
        let Some(n_obj) = adict
            .get("AP")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|ap| ap.dict_get("N").cloned())
        else {
            continue;
        };
        let form_ref = n_obj.as_ref();
        let Ok(PdfObject::Stream(form_stm)) = doc.resolve(&n_obj) else {
            continue;
        };
        let bbox = form_stm
            .dict
            .get("BBox")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o))
            .unwrap_or([0.0, 0.0, rect[2] - rect[0], rect[3] - rect[1]]);
        let bw = (bbox[2] - bbox[0]).abs().max(1e-6);
        let bh = (bbox[3] - bbox[1]).abs().max(1e-6);
        let form_mat = form_stm
            .dict
            .get("Matrix")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or(IDENTITY_MAT);
        let place_mat = [
            (rect[2] - rect[0]) / bw,
            0.0,
            0.0,
            (rect[3] - rect[1]) / bh,
            rect[0] - bbox[0] * (rect[2] - rect[0]) / bw,
            rect[1] - bbox[1] * (rect[3] - rect[1]) / bh,
        ];
        let ctm = mat_mul(mat_mul(form_mat, place_mat), base_ctm);
        let res = form_stm
            .dict
            .get("Resources")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_else(|| page.resources.clone());
        let Ok(bytes) = doc.decode_stream(&form_stm, form_ref) else {
            continue;
        };
        let mut interp = Interpreter {
            doc,
            pixmap,
            initial_ctm: ctm,
            gstate: GraphicsState {
                ctm,
                ..Default::default()
            },
            gstate_stack: Vec::new(),
            current_path: Path::new(),
            pending_clip: None,
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache,
            form_cache,
            limits: &doc.limits,
            op_count: 0,
            form_calls: 0,
            smask_calls: 0,
            glyph_draws: 0,
            text_steps: 0,
            image_pixels_decoded: 0,
            depth: 1,
            pattern_depth: 0,
            in_compat: false,
            text_clip_path: Path::new(),
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            knockout: false,
            active_forms: Vec::new(),
            active_patterns: Vec::new(),
            active_type3: Vec::new(),
        };
        let _ = interp.execute_stream(&bytes, &res);
    }
}

struct Interpreter<'a> {
    doc: &'a Document,
    pixmap: &'a mut Pixmap,
    initial_ctm: [f64; 6],
    gstate: GraphicsState,
    gstate_stack: Vec<GraphicsState>,
    current_path: Path,
    pending_clip: Option<FillRule>,
    text_matrix: [f64; 6],
    text_line_matrix: [f64; 6],
    font_cache: &'a mut HashMap<String, LoadedFont>,
    form_cache: &'a mut HashMap<ObjRef, CachedForm>,
    limits: &'a Limits,
    op_count: usize,
    form_calls: usize,
    smask_calls: usize,
    glyph_draws: usize,
    text_steps: usize,
    image_pixels_decoded: u64,
    depth: usize,
    pattern_depth: usize,
    in_compat: bool,
    text_clip_path: Path,
    oc_stack: Vec<bool>,
    type3_d0_mode: bool,
    type3_saw_d0: bool,
    knockout: bool,
    active_forms: Vec<ObjRef>,
    active_patterns: Vec<ObjRef>,
    active_type3: Vec<String>,
}

impl<'a> Interpreter<'a> {
    fn is_hidden(&self) -> bool {
        self.oc_stack.iter().any(|&v| !v)
    }

    fn effective_clip(&self) -> Option<ClipMask> {
        match (&self.gstate.clip, &self.gstate.smask) {
            (None, None) => None,
            (Some(c), None) => Some(c.clone()),
            (None, Some(sm)) => Some(ClipMask {
                width: self.pixmap.width,
                height: self.pixmap.height,
                alpha: sm.clone(),
            }),
            (Some(c), Some(sm)) => {
                let mut m = c.clone();
                m.intersect_mask(sm);
                Some(m)
            }
        }
    }

    fn execute_stream(&mut self, data: &[u8], resources: &Dict) -> Result<()> {
        if self.depth > self.limits.max_recursion_depth {
            return Err(PdfError::LimitExceeded("content stream recursion depth"));
        }
        let mut lex = Lexer::new(data, 0, self.limits);
        let mut operands: Vec<PdfObject> = Vec::with_capacity(16);

        while let Some(tok) = lex.read_token()? {
            match tok {
                Token::Keyword(op) => {
                    self.op_count += 1;
                    if self.op_count > self.limits.max_content_ops {
                        return Err(PdfError::LimitExceeded("content stream operator count"));
                    }
                    if op == "BI" {
                        self.handle_inline_image(&mut lex, resources)?;
                        operands.clear();
                        continue;
                    }
                    self.exec_op(&op, &operands, resources)?;
                    operands.clear();
                }
                other => {
                    if let Ok(obj) = lex.parse_object_from_token(other, 0) {
                        operands.push(obj);
                    }
                    if operands.len() > 4096 {
                        operands.drain(..2048);
                    }
                }
            }
        }
        Ok(())
    }

    fn exec_op(&mut self, op: &str, args: &[PdfObject], resources: &Dict) -> Result<()> {
        match op {
            // Marked content / Optional Content Layers (OCG / OCMD)
            "BMC" => {
                self.oc_stack.push(true);
            }
            "BDC" => {
                let mut visible = true;
                if args.len() >= 2 && args[0].as_name() == Some("OC") {
                    if let Some(prop_name) = args[1].as_name() {
                        if let Some(props) = resources
                            .get("Properties")
                            .and_then(|o| self.doc.resolve(o).ok())
                        {
                            if let Some(oc_obj) = props.dict_get(prop_name) {
                                visible = self.doc.is_oc_visible(oc_obj);
                            }
                        }
                    } else if args[1].as_dict().is_some() {
                        visible = self.doc.is_oc_visible(&args[1]);
                    }
                }
                self.oc_stack.push(visible);
            }
            "EMC" => {
                self.oc_stack.pop();
            }

            // Type 3 glyph metrics operators
            "d0" => {
                self.type3_saw_d0 = true;
            }
            "d1" => {
                self.type3_saw_d0 = true;
                self.type3_d0_mode = true;
            }

            // Graphics state
            "q" => {
                if self.gstate_stack.len() >= self.limits.max_gstate_depth {
                    return Err(PdfError::LimitExceeded("graphics state stack depth"));
                }
                self.gstate_stack.push(self.gstate.clone());
            }
            "Q" => {
                if let Some(prev) = self.gstate_stack.pop() {
                    self.gstate = prev;
                }
            }
            "cm" => {
                if args.len() >= 6 {
                    let m = [
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                        num(args, 4),
                        num(args, 5),
                    ];
                    if m.iter().all(|v| v.is_finite()) {
                        self.gstate.ctm = mat_mul(m, self.gstate.ctm);
                    }
                }
            }
            "w" => {
                if let Some(w) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.stroke.width = w.max(0.0);
                }
            }
            "J" => {
                if let Some(c) = args.last().and_then(|o| o.as_int()) {
                    self.gstate.stroke.cap = match c {
                        1 => LineCap::Round,
                        2 => LineCap::Square,
                        _ => LineCap::Butt,
                    };
                }
            }
            "j" => {
                if let Some(j) = args.last().and_then(|o| o.as_int()) {
                    self.gstate.stroke.join = match j {
                        1 => LineJoin::Round,
                        2 => LineJoin::Bevel,
                        _ => LineJoin::Miter,
                    };
                }
            }
            "M" => {
                if let Some(ml) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.stroke.miter_limit = ml.max(1.0);
                }
            }
            "d" => {
                if args.len() >= 2 {
                    if let Some(arr) = args[0].as_array() {
                        self.gstate.stroke.dash_array =
                            arr.iter().filter_map(|o| o.as_f64()).collect();
                    }
                    if let Some(phase) = args[1].as_f64() {
                        self.gstate.stroke.dash_phase = phase;
                    }
                }
            }
            "gs" => {
                if let Some(name) = args.last().and_then(|o| o.as_name()) {
                    self.apply_ext_gstate(name, resources);
                }
            }
            "BX" => self.in_compat = true,
            "EX" => self.in_compat = false,

            // Path construction
            "m" => {
                if args.len() >= 2 {
                    self.current_path.move_to(num(args, 0), num(args, 1));
                }
            }
            "l" => {
                if args.len() >= 2 {
                    self.current_path
                        .line_to(num(args, 0), num(args, 1), self.limits)?;
                }
            }
            "c" => {
                if args.len() >= 6 {
                    let tol = self.curve_tolerance();
                    self.current_path.cubic_to(
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                        num(args, 4),
                        num(args, 5),
                        tol,
                        self.limits,
                    )?;
                }
            }
            "v" => {
                if args.len() >= 4 {
                    if let Some((cx, cy)) = self.current_path.current_point() {
                        let tol = self.curve_tolerance();
                        self.current_path.cubic_to(
                            cx,
                            cy,
                            num(args, 0),
                            num(args, 1),
                            num(args, 2),
                            num(args, 3),
                            tol,
                            self.limits,
                        )?;
                    }
                }
            }
            "y" => {
                if args.len() >= 4 {
                    let tol = self.curve_tolerance();
                    let x3 = num(args, 2);
                    let y3 = num(args, 3);
                    self.current_path.cubic_to(
                        num(args, 0),
                        num(args, 1),
                        x3,
                        y3,
                        x3,
                        y3,
                        tol,
                        self.limits,
                    )?;
                }
            }
            "h" => self.current_path.close(),
            "re" => {
                if args.len() >= 4 {
                    self.current_path.rect(
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                        self.limits,
                    )?;
                }
            }

            // Clipping
            "W" => self.pending_clip = Some(FillRule::NonZero),
            "W*" => self.pending_clip = Some(FillRule::EvenOdd),

            // Path painting
            "S" => self.paint_path(false, true, FillRule::NonZero, resources)?,
            "s" => {
                self.current_path.close();
                self.paint_path(false, true, FillRule::NonZero, resources)?;
            }
            "f" | "F" => self.paint_path(true, false, FillRule::NonZero, resources)?,
            "f*" => self.paint_path(true, false, FillRule::EvenOdd, resources)?,
            "B" => self.paint_path(true, true, FillRule::NonZero, resources)?,
            "B*" => self.paint_path(true, true, FillRule::EvenOdd, resources)?,
            "b" => {
                self.current_path.close();
                self.paint_path(true, true, FillRule::NonZero, resources)?;
            }
            "b*" => {
                self.current_path.close();
                self.paint_path(true, true, FillRule::EvenOdd, resources)?;
            }
            "n" => self.paint_path(false, false, FillRule::NonZero, resources)?,

            // Colors
            "G" => {
                if !self.type3_d0_mode {
                    if let Some(g) = args.last().and_then(|o| o.as_f64()) {
                        self.gstate.stroke_cs = ColorSpace::DeviceGray;
                        self.gstate.stroke_color = vec![g];
                        self.gstate.stroke_pattern = None;
                    }
                }
            }
            "g" => {
                if !self.type3_d0_mode {
                    if let Some(g) = args.last().and_then(|o| o.as_f64()) {
                        self.gstate.fill_cs = ColorSpace::DeviceGray;
                        self.gstate.fill_color = vec![g];
                        self.gstate.fill_pattern = None;
                    }
                }
            }
            "RG" => {
                if !self.type3_d0_mode && args.len() >= 3 {
                    self.gstate.stroke_cs = ColorSpace::DeviceRGB;
                    self.gstate.stroke_color = vec![num(args, 0), num(args, 1), num(args, 2)];
                    self.gstate.stroke_pattern = None;
                }
            }
            "rg" => {
                if !self.type3_d0_mode && args.len() >= 3 {
                    self.gstate.fill_cs = ColorSpace::DeviceRGB;
                    self.gstate.fill_color = vec![num(args, 0), num(args, 1), num(args, 2)];
                    self.gstate.fill_pattern = None;
                }
            }
            "K" => {
                if !self.type3_d0_mode && args.len() >= 4 {
                    self.gstate.stroke_cs = ColorSpace::DeviceCMYK;
                    self.gstate.stroke_color =
                        vec![num(args, 0), num(args, 1), num(args, 2), num(args, 3)];
                    self.gstate.stroke_pattern = None;
                }
            }
            "k" => {
                if !self.type3_d0_mode && args.len() >= 4 {
                    self.gstate.fill_cs = ColorSpace::DeviceCMYK;
                    self.gstate.fill_color =
                        vec![num(args, 0), num(args, 1), num(args, 2), num(args, 3)];
                    self.gstate.fill_pattern = None;
                }
            }
            "CS" => {
                if !self.type3_d0_mode {
                    if let Some(cs_obj) = args.last() {
                        if cs_obj.as_name() == Some("Pattern") {
                            self.gstate.stroke_pattern = None;
                        } else {
                            let cs = self.resolve_colorspace(cs_obj, resources, 0);
                            self.gstate.stroke_color = cs.default_color();
                            self.gstate.stroke_cs = cs;
                            self.gstate.stroke_pattern = None;
                        }
                    }
                }
            }
            "cs" => {
                if !self.type3_d0_mode {
                    if let Some(cs_obj) = args.last() {
                        if cs_obj.as_name() == Some("Pattern") {
                            self.gstate.fill_pattern = None;
                        } else if let Some(arr) = cs_obj.as_array() {
                            if arr.first().and_then(|o| o.as_name()) == Some("Pattern") {
                                if let Some(base) = arr.get(1) {
                                    self.gstate.fill_cs =
                                        self.resolve_colorspace(base, resources, 0);
                                    self.gstate.fill_color = self.gstate.fill_cs.default_color();
                                }
                                self.gstate.fill_pattern = None;
                            } else {
                                let cs = self.resolve_colorspace(cs_obj, resources, 0);
                                self.gstate.fill_color = cs.default_color();
                                self.gstate.fill_cs = cs;
                                self.gstate.fill_pattern = None;
                            }
                        } else {
                            let cs = self.resolve_colorspace(cs_obj, resources, 0);
                            self.gstate.fill_color = cs.default_color();
                            self.gstate.fill_cs = cs;
                            self.gstate.fill_pattern = None;
                        }
                    }
                }
            }
            "SC" | "SCN" => {
                if !self.type3_d0_mode {
                    let vals: Vec<f64> = args.iter().filter_map(|o| o.as_f64()).collect();
                    if !vals.is_empty() {
                        self.gstate.stroke_color = vals;
                    }
                    if let Some(pat) = args.last().and_then(|o| o.as_name()) {
                        self.gstate.stroke_pattern = Some(pat.to_owned());
                    } else {
                        self.gstate.stroke_pattern = None;
                    }
                }
            }
            "sc" | "scn" => {
                if !self.type3_d0_mode {
                    let vals: Vec<f64> = args.iter().filter_map(|o| o.as_f64()).collect();
                    if !vals.is_empty() {
                        self.gstate.fill_color = vals;
                    }
                    if let Some(pat) = args.last().and_then(|o| o.as_name()) {
                        self.gstate.fill_pattern = Some(pat.to_owned());
                    } else {
                        self.gstate.fill_pattern = None;
                    }
                }
            }

            // Text state & positioning
            "BT" => {
                self.text_matrix = IDENTITY_MAT;
                self.text_line_matrix = IDENTITY_MAT;
                self.text_clip_path.clear();
            }
            "ET" => {
                if !self.text_clip_path.is_empty() {
                    let cp = std::mem::take(&mut self.text_clip_path);
                    self.apply_clip_path(&cp, FillRule::NonZero);
                }
            }
            "Tc" => {
                if let Some(v) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.char_space = v;
                }
            }
            "Tw" => {
                if let Some(v) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.word_space = v;
                }
            }
            "Tz" => {
                if let Some(v) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.horiz_scale = v;
                }
            }
            "TL" => {
                if let Some(v) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.leading = v;
                }
            }
            "Tf" => {
                if args.len() >= 2 {
                    self.gstate.font_name = args[0].as_name().map(|s| s.to_owned());
                    self.gstate.font_size = num(args, 1);
                }
            }
            "Tr" => {
                if let Some(v) = args.last().and_then(|o| o.as_int()) {
                    self.gstate.text_render_mode = v;
                }
            }
            "Ts" => {
                if let Some(v) = args.last().and_then(|o| o.as_f64()) {
                    self.gstate.text_rise = v;
                }
            }
            "Td" => {
                if args.len() >= 2 {
                    let t = [1.0, 0.0, 0.0, 1.0, num(args, 0), num(args, 1)];
                    self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                    self.text_matrix = self.text_line_matrix;
                }
            }
            "TD" => {
                if args.len() >= 2 {
                    let ty = num(args, 1);
                    self.gstate.leading = -ty;
                    let t = [1.0, 0.0, 0.0, 1.0, num(args, 0), ty];
                    self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                    self.text_matrix = self.text_line_matrix;
                }
            }
            "Tm" => {
                if args.len() >= 6 {
                    let m = [
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                        num(args, 4),
                        num(args, 5),
                    ];
                    self.text_matrix = m;
                    self.text_line_matrix = m;
                }
            }
            "T*" => {
                let t = [1.0, 0.0, 0.0, 1.0, 0.0, -self.gstate.leading];
                self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                self.text_matrix = self.text_line_matrix;
            }
            "Tj" => {
                if let Some(s) = args.last().and_then(|o| o.as_bytes()) {
                    self.draw_text_bytes(s, resources)?;
                }
            }
            "'" => {
                let t = [1.0, 0.0, 0.0, 1.0, 0.0, -self.gstate.leading];
                self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                self.text_matrix = self.text_line_matrix;
                if let Some(s) = args.last().and_then(|o| o.as_bytes()) {
                    self.draw_text_bytes(s, resources)?;
                }
            }
            "\"" => {
                if args.len() >= 3 {
                    self.gstate.word_space = num(args, 0);
                    self.gstate.char_space = num(args, 1);
                    let t = [1.0, 0.0, 0.0, 1.0, 0.0, -self.gstate.leading];
                    self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                    self.text_matrix = self.text_line_matrix;
                    if let Some(s) = args[2].as_bytes() {
                        self.draw_text_bytes(s, resources)?;
                    }
                }
            }
            "TJ" => {
                if let Some(PdfObject::Array(arr)) = args.last() {
                    let is_vert = self
                        .gstate
                        .font_name
                        .as_deref()
                        .and_then(|n| self.font_cache.get(n))
                        .map(|f| f.is_vertical)
                        .unwrap_or_else(|| {
                            self.gstate
                                .font_name
                                .as_deref()
                                .and_then(|n| self.get_font_dict(n, resources))
                                .and_then(|d| {
                                    d.get("Encoding")
                                        .and_then(|o| o.as_name())
                                        .map(|s| s.ends_with("-V"))
                                })
                                .unwrap_or(false)
                        });
                    for item in arr {
                        match item {
                            PdfObject::Str(s) => self.draw_text_bytes(s, resources)?,
                            PdfObject::Int(n) => {
                                let shift = -(*n as f64) / 1000.0 * self.gstate.font_size;
                                let t = if is_vert {
                                    [1.0, 0.0, 0.0, 1.0, 0.0, shift]
                                } else {
                                    [1.0, 0.0, 0.0, 1.0, shift * (self.gstate.horiz_scale / 100.0), 0.0]
                                };
                                self.text_matrix = mat_mul(t, self.text_matrix);
                            }
                            PdfObject::Real(n) => {
                                let shift = -(*n) / 1000.0 * self.gstate.font_size;
                                let t = if is_vert {
                                    [1.0, 0.0, 0.0, 1.0, 0.0, shift]
                                } else {
                                    [1.0, 0.0, 0.0, 1.0, shift * (self.gstate.horiz_scale / 100.0), 0.0]
                                };
                                self.text_matrix = mat_mul(t, self.text_matrix);
                            }
                            _ => {}
                        }
                    }
                }
            }

            // Shading
            "sh" => {
                if !self.is_hidden() {
                    if let Some(name) = args.last().and_then(|o| o.as_name()) {
                        self.draw_shading(name, resources);
                    }
                }
            }

            // XObjects (Form / Image)
            "Do" => {
                if let Some(name) = args.last().and_then(|o| o.as_name()) {
                    self.draw_xobject(name, resources)?;
                }
            }

            _ => {
                let _ = self.in_compat;
            }
        }
        Ok(())
    }

    fn curve_tolerance(&self) -> f64 {
        let sx = self.gstate.ctm[0].hypot(self.gstate.ctm[1]);
        let sy = self.gstate.ctm[2].hypot(self.gstate.ctm[3]);
        let scale = (sx * sy).sqrt().max(1e-6);
        (0.35 / scale).clamp(1e-4, 2.0)
    }

    fn paint_path(
        &mut self,
        do_fill: bool,
        do_stroke: bool,
        rule: FillRule,
        resources: &Dict,
    ) -> Result<()> {
        if self.current_path.is_empty() {
            self.pending_clip = None;
            return Ok(());
        }
        let dev_path = self.current_path.transform(self.gstate.ctm);
        let hidden = self.is_hidden();

        if !hidden && (do_fill || do_stroke) {
            let eff_clip = self.effective_clip();
            // Fill + stroke (`B`/`B*`/`b`/`b*`) with alpha < 1 or non-Normal blend mode is
            // rendered as a single knockout object per ISO 32000 §11.7.4.4 (`relleno_trazo`).
            if do_fill
                && do_stroke
                && (self.gstate.fill_alpha < 0.999
                    || self.gstate.stroke_alpha < 0.999
                    || self.gstate.blend_mode != BlendMode::Normal)
            {
                if let Some(mut ko) =
                    Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
                {
                    let fill_rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                    ko.fill_path_knockout(
                        &dev_path,
                        rule,
                        fill_rgb,
                        self.gstate.fill_alpha,
                        BlendMode::Normal,
                        None,
                        true,
                    );
                    if let Ok((outline, dash_alpha)) = stroke_to_path(
                        &self.current_path,
                        self.gstate.ctm,
                        &self.gstate.stroke,
                        self.limits,
                    ) {
                        let stroke_rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        ko.fill_path_knockout(
                            &outline,
                            FillRule::NonZero,
                            stroke_rgb,
                            self.gstate.stroke_alpha * dash_alpha,
                            BlendMode::Normal,
                            None,
                            true,
                        );
                    }
                    self.pixmap.composite_over(
                        &ko,
                        1.0,
                        self.gstate.blend_mode,
                        eff_clip.as_ref(),
                    );
                }
            } else {
                if do_fill {
                    if let Some(pat_name) = self.gstate.fill_pattern.clone() {
                        let mut pat_clip = eff_clip
                            .clone()
                            .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                        if let Some(ref mut cm) = pat_clip {
                            cm.intersect_path(&dev_path, rule);
                            self.paint_pattern(&pat_name, resources, cm);
                        }
                    } else {
                        let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                        self.pixmap.fill_path_knockout(
                            &dev_path,
                            rule,
                            rgb,
                            self.gstate.fill_alpha,
                            self.gstate.blend_mode,
                            eff_clip.as_ref(),
                            self.knockout,
                        );
                    }
                }
                if do_stroke {
                    let (outline, dash_alpha) = stroke_to_path(
                        &self.current_path,
                        self.gstate.ctm,
                        &self.gstate.stroke,
                        self.limits,
                    )?;
                    if let Some(pat_name) = self.gstate.stroke_pattern.clone() {
                        let mut pat_clip = eff_clip
                            .clone()
                            .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                        if let Some(ref mut cm) = pat_clip {
                            cm.intersect_path(&outline, FillRule::NonZero);
                            self.paint_pattern(&pat_name, resources, cm);
                        }
                    } else {
                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        self.pixmap.fill_path_knockout(
                            &outline,
                            FillRule::NonZero,
                            rgb,
                            self.gstate.stroke_alpha * dash_alpha,
                            self.gstate.blend_mode,
                            eff_clip.as_ref(),
                            self.knockout,
                        );
                    }
                }
            }
        }

        if let Some(clip_rule) = self.pending_clip.take() {
            self.apply_clip_path(&dev_path, clip_rule);
        }
        self.current_path.clear();
        Ok(())
    }

    fn apply_clip_path(&mut self, dev_path: &Path, rule: FillRule) {
        if let Some(ref mut mask) = self.gstate.clip {
            mask.intersect_path(dev_path, rule);
        } else if let Some(mut mask) = ClipMask::full(self.pixmap.width, self.pixmap.height) {
            mask.intersect_path(dev_path, rule);
            self.gstate.clip = Some(mask);
        }
    }

    fn apply_ext_gstate(&mut self, name: &str, resources: &Dict) {
        let Some(entry) = resources
            .get("ExtGState")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned())
            .and_then(|o| self.doc.resolve(&o).ok())
        else {
            return;
        };
        let Some(d) = entry.as_dict() else {
            return;
        };
        if let Some(ca) = d.get("ca").and_then(|o| o.as_f64()) {
            self.gstate.fill_alpha = ca.clamp(0.0, 1.0) as f32;
        }
        if let Some(ca) = d.get("CA").and_then(|o| o.as_f64()) {
            self.gstate.stroke_alpha = ca.clamp(0.0, 1.0) as f32;
        }
        if let Some(bm) = d.get("BM") {
            match bm {
                PdfObject::Name(n) => {
                    self.gstate.blend_mode = BlendMode::from_name(n);
                }
                PdfObject::Array(arr) => {
                    let mut chosen = BlendMode::Normal;
                    for item in arr {
                        if let Some(n) = item.as_name() {
                            if let Some(m) = BlendMode::try_from_name(n) {
                                chosen = m;
                                break;
                            }
                        }
                    }
                    self.gstate.blend_mode = chosen;
                }
                _ => {}
            }
        }
        if let Some(lw) = d.get("LW").and_then(|o| o.as_f64()) {
            self.gstate.stroke.width = lw.max(0.0);
        }
        if let Some(lc) = d.get("LC").and_then(|o| o.as_int()) {
            self.gstate.stroke.cap = match lc {
                1 => LineCap::Round,
                2 => LineCap::Square,
                _ => LineCap::Butt,
            };
        }
        if let Some(lj) = d.get("LJ").and_then(|o| o.as_int()) {
            self.gstate.stroke.join = match lj {
                1 => LineJoin::Round,
                2 => LineJoin::Bevel,
                _ => LineJoin::Miter,
            };
        }
        if let Some(ml) = d.get("ML").and_then(|o| o.as_f64()) {
            self.gstate.stroke.miter_limit = ml.max(1.0);
        }
        if let Some(PdfObject::Array(dash)) = d.get("D") {
            if dash.len() >= 2 {
                if let Some(arr) = dash[0].as_array() {
                    self.gstate.stroke.dash_array =
                        arr.iter().filter_map(|o| o.as_f64()).collect();
                }
                if let Some(phase) = dash[1].as_f64() {
                    self.gstate.stroke.dash_phase = phase;
                }
            }
        }
        if let Some(smask_obj) = d.get("SMask") {
            let resolved = self.doc.resolve(smask_obj).unwrap_or(PdfObject::Null);
            if resolved.as_name() == Some("None") || resolved.is_null() {
                self.gstate.smask = None;
            } else if let Some(sm_dict) = resolved.as_dict() {
                self.gstate.smask = self.render_soft_mask(sm_dict, resources);
            }
        }
    }

    fn render_soft_mask(&mut self, sm_dict: &Dict, parent_res: &Dict) -> Option<Vec<u8>> {
        if self.depth >= MAX_FORM_DEPTH || self.smask_calls >= MAX_SMASK_CALLS {
            return None;
        }
        self.smask_calls += 1;
        let subtype = sm_dict.get("S").and_then(|o| o.as_name()).unwrap_or("Alpha");
        let is_lum = subtype == "Luminosity";
        let g_obj = sm_dict.get("G")?;
        let g_ref = g_obj.as_ref();
        let PdfObject::Stream(g_stm) = self.doc.resolve(g_obj).ok()? else {
            return None;
        };
        let g_data = self.doc.decode_stream(&g_stm, g_ref).ok()?;
        let g_res = g_stm
            .dict
            .get("Resources")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_else(|| parent_res.clone());
        let g_mat = g_stm
            .dict
            .get("Matrix")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or(IDENTITY_MAT);

        let w = self.pixmap.width;
        let h = self.pixmap.height;
        let mut group_pix = Pixmap::new_transparent(w, h)?;

        // Optional /BC backdrop color (defaults to black for Luminosity).
        let bc_rgb = sm_dict
            .get("BC")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .map(|a| {
                if a.len() == 1 {
                    let v = a[0].as_f64().unwrap_or(0.0).clamp(0.0, 1.0) as f32;
                    [v, v, v]
                } else {
                    [
                        a.first().and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                        a.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                        a.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0) as f32,
                    ]
                }
            });

        let ctm = mat_mul(g_mat, self.gstate.ctm);
        self.depth += 1;
        let mut sub = Interpreter {
            doc: self.doc,
            pixmap: &mut group_pix,
            initial_ctm: self.initial_ctm,
            gstate: GraphicsState {
                ctm,
                ..Default::default()
            },
            gstate_stack: Vec::new(),
            current_path: Path::new(),
            pending_clip: None,
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache: self.font_cache,
            form_cache: self.form_cache,
            limits: self.limits,
            op_count: self.op_count,
            form_calls: self.form_calls,
            smask_calls: self.smask_calls,
            glyph_draws: self.glyph_draws,
            text_steps: self.text_steps,
            image_pixels_decoded: self.image_pixels_decoded,
            depth: self.depth,
            pattern_depth: self.pattern_depth,
            in_compat: false,
            text_clip_path: Path::new(),
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            knockout: false,
            active_forms: self.active_forms.clone(),
            active_patterns: self.active_patterns.clone(),
            active_type3: self.active_type3.clone(),
        };
        let _ = sub.execute_stream(&g_data, &g_res);
        self.op_count = sub.op_count;
        self.form_calls = sub.form_calls;
        self.smask_calls = sub.smask_calls;
        self.glyph_draws = sub.glyph_draws;
        self.depth -= 1;

        let tr_func = sm_dict.get("TR").and_then(|o| self.load_function(o));
        let n = (w as usize) * (h as usize);
        let mut mask = Vec::with_capacity(n);
        let bc = bc_rgb.unwrap_or([0.0, 0.0, 0.0]);
        for px in group_pix.data.chunks_exact(4) {
            let a = px[3] as f32 / 255.0;
            let mut m = if is_lum {
                let r = (px[0] as f32 / 255.0) * a + bc[0] * (1.0 - a);
                let g = (px[1] as f32 / 255.0) * a + bc[1] * (1.0 - a);
                let b = (px[2] as f32 / 255.0) * a + bc[2] * (1.0 - a);
                lum([r, g, b])
            } else {
                a
            };
            if let Some(ref f) = tr_func {
                if let Ok(out) = f.eval_with_limits(&[m as f64], self.limits) {
                    if let Some(&v) = out.first() {
                        m = v.clamp(0.0, 1.0) as f32;
                    }
                }
            }
            mask.push((m * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
        }
        Some(mask)
    }

    fn paint_pattern(&mut self, name: &str, resources: &Dict, mask: &ClipMask) {
        if self.pattern_depth >= MAX_PATTERN_DEPTH {
            return;
        }
        let Some(pat_obj) = resources
            .get("Pattern")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned())
        else {
            return;
        };
        let pat_ref = pat_obj.as_ref();
        if let Some(r) = pat_ref {
            if self.active_patterns.contains(&r) {
                return; // Cycle protection (`patron_propio`)
            }
            self.active_patterns.push(r);
        }
        let Ok(resolved) = self.doc.resolve(&pat_obj) else {
            if pat_ref.is_some() {
                self.active_patterns.pop();
            }
            return;
        };
        let Some(pdict) = resolved.as_dict() else {
            if pat_ref.is_some() {
                self.active_patterns.pop();
            }
            return;
        };
        let ptype = pdict.get("PatternType").and_then(|o| o.as_int()).unwrap_or(0);
        let pmat = pdict
            .get("Matrix")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or(IDENTITY_MAT);

        self.pattern_depth += 1;
        if ptype == 2 {
            // Shading pattern: /Matrix transforms pattern space to initial page user space (ISO 32000 §8.7.4.3).
            if let Some(sh_obj) = pdict.get("Shading") {
                if let Ok(sh_res) = self.doc.resolve(sh_obj) {
                    if let Some(sh_dict) = sh_res.as_dict() {
                        if let Some(sh) = self.parse_shading(sh_dict, sh_obj.as_ref(), resources) {
                            let eff_ctm = mat_mul(pmat, self.initial_ctm);
                            sh.render(
                                self.pixmap,
                                eff_ctm,
                                self.gstate.fill_alpha,
                                self.gstate.blend_mode,
                                Some(mask),
                                self.limits,
                            );
                        }
                    }
                }
            }
        } else if ptype == 1 {
            // Tiling pattern
            if let PdfObject::Stream(ref stm) = resolved {
                let paint_type = stm
                    .dict
                    .get("PaintType")
                    .and_then(|o| o.as_int())
                    .unwrap_or(1);
                let bbox = stm
                    .dict
                    .get("BBox")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| parse_rect(&o))
                    .unwrap_or([0.0, 0.0, 10.0, 10.0]);
                let x_step = stm
                    .dict
                    .get("XStep")
                    .and_then(|o| o.as_f64())
                    .unwrap_or((bbox[2] - bbox[0]).max(1.0))
                    .abs()
                    .max(1e-3);
                let y_step = stm
                    .dict
                    .get("YStep")
                    .and_then(|o| o.as_f64())
                    .unwrap_or((bbox[3] - bbox[1]).max(1.0))
                    .abs()
                    .max(1e-3);
                let pat_res = stm
                    .dict
                    .get("Resources")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| o.as_dict().cloned())
                    .unwrap_or_else(|| resources.clone());
                if let Ok(pat_bytes) = self.doc.decode_stream(stm, pat_ref) {
                    // ISO 32000 §8.7.3.1: tiling pattern /Matrix maps to initial page user space.
                    let base_ctm = mat_mul(pmat, self.initial_ctm);
                    if let Some(inv) = mat_invert(base_ctm) {
                        let w = self.pixmap.width as f64;
                        let h = self.pixmap.height as f64;
                        let corners = [
                            mat_transform_point(inv, 0.0, 0.0),
                            mat_transform_point(inv, w, 0.0),
                            mat_transform_point(inv, w, h),
                            mat_transform_point(inv, 0.0, h),
                        ];
                        let min_x = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                        let max_x = corners.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                        let min_y = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                        let max_y = corners.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);

                        let ix0 = (min_x / x_step).floor() as i64 - 1;
                        let ix1 = (max_x / x_step).ceil() as i64 + 1;
                        let iy0 = (min_y / y_step).floor() as i64 - 1;
                        let iy1 = (max_y / y_step).ceil() as i64 + 1;
                        let nx = (ix1 - ix0).max(0) as u64;
                        let ny = (iy1 - iy0).max(0) as u64;
                        if nx.saturating_mul(ny) <= 4096 {
                            let saved_cs = self.gstate.fill_cs.clone();
                            let saved_col = self.gstate.fill_color.clone();
                            let saved_scs = self.gstate.stroke_cs.clone();
                            let saved_scol = self.gstate.stroke_color.clone();
                            let use_temp_buf = self.gstate.fill_alpha < 0.999
                                || self.gstate.blend_mode != BlendMode::Normal;
                            let mut temp_pix = if use_temp_buf {
                                Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
                            } else {
                                None
                            };
                            let cell_alpha = if temp_pix.is_some() { 1.0 } else { self.gstate.fill_alpha };
                            let cell_stroke_alpha = if temp_pix.is_some() { 1.0 } else { self.gstate.stroke_alpha };
                            let cell_mode = if temp_pix.is_some() { BlendMode::Normal } else { self.gstate.blend_mode };
                            let cell_clip = if temp_pix.is_some() { None } else { Some(mask.clone()) };
                            let saved_op_target = temp_pix.is_some();

                            for iy in iy0..=iy1 {
                                for ix in ix0..=ix1 {
                                    let t = [
                                        1.0,
                                        0.0,
                                        0.0,
                                        1.0,
                                        ix as f64 * x_step,
                                        iy as f64 * y_step,
                                    ];
                                    let cell_ctm = mat_mul(t, base_ctm);
                                    let mut gs = GraphicsState {
                                        ctm: cell_ctm,
                                        clip: cell_clip.clone(),
                                        fill_alpha: cell_alpha,
                                        stroke_alpha: cell_stroke_alpha,
                                        blend_mode: cell_mode,
                                        ..Default::default()
                                    };
                                    if paint_type == 2 {
                                        gs.fill_cs = saved_cs.clone();
                                        gs.fill_color = saved_col.clone();
                                        gs.stroke_cs = saved_scs.clone();
                                        gs.stroke_color = saved_scol.clone();
                                    }
                                    let target: &mut Pixmap = match temp_pix.as_mut() {
                                        Some(tp) => tp,
                                        None => self.pixmap,
                                    };
                                    let mut sub = Interpreter {
                                        doc: self.doc,
                                        pixmap: target,
                                        initial_ctm: self.initial_ctm,
                                        gstate: gs,
                                        gstate_stack: Vec::new(),
                                        current_path: Path::new(),
                                        pending_clip: None,
                                        text_matrix: IDENTITY_MAT,
                                        text_line_matrix: IDENTITY_MAT,
                                        font_cache: self.font_cache,
                                        form_cache: self.form_cache,
                                        limits: self.limits,
                                        op_count: self.op_count,
                                        form_calls: self.form_calls,
                                        smask_calls: self.smask_calls,
                                        glyph_draws: self.glyph_draws,
                                        text_steps: self.text_steps,
                                        image_pixels_decoded: self.image_pixels_decoded,
                                        depth: self.depth + 1,
                                        pattern_depth: self.pattern_depth,
                                        in_compat: false,
                                        text_clip_path: Path::new(),
                                        oc_stack: Vec::new(),
                                        type3_d0_mode: false,
                                        type3_saw_d0: false,
                                        knockout: false,
                                        active_forms: self.active_forms.clone(),
                                        active_patterns: self.active_patterns.clone(),
                                        active_type3: self.active_type3.clone(),
                                    };
                                    let _ = sub.execute_stream(&pat_bytes, &pat_res);
                                    self.op_count = sub.op_count;
                                    self.form_calls = sub.form_calls;
                                    self.smask_calls = sub.smask_calls;
                                    self.glyph_draws = sub.glyph_draws;
                                    if self.op_count > self.limits.max_content_ops {
                                        break;
                                    }
                                }
                                if self.op_count > self.limits.max_content_ops {
                                    break;
                                }
                            }
                            if saved_op_target {
                                if let Some(tp) = temp_pix {
                                    self.pixmap.composite_over(
                                        &tp,
                                        self.gstate.fill_alpha,
                                        self.gstate.blend_mode,
                                        Some(mask),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        if pat_ref.is_some() {
            self.active_patterns.pop();
        }
        self.pattern_depth -= 1;
    }

    fn resolve_colorspace(&self, obj: &PdfObject, resources: &Dict, depth: usize) -> ColorSpace {
        if depth > self.limits.max_recursion_depth {
            return ColorSpace::DeviceRGB;
        }
        let resolved = match obj {
            PdfObject::Name(n) => match n.as_str() {
                "DeviceGray" | "G" => return ColorSpace::DeviceGray,
                "DeviceRGB" | "RGB" => return ColorSpace::DeviceRGB,
                "DeviceCMYK" | "CMYK" => return ColorSpace::DeviceCMYK,
                other => {
                    if let Some(cs_map) = resources
                        .get("ColorSpace")
                        .and_then(|o| self.doc.resolve(o).ok())
                    {
                        if let Some(entry) = cs_map.dict_get(other) {
                            if let Ok(r) = self.doc.resolve(entry) {
                                return self.resolve_colorspace(&r, resources, depth + 1);
                            }
                        }
                    }
                    return ColorSpace::DeviceRGB;
                }
            },
            other => self.doc.resolve(other).unwrap_or(PdfObject::Null),
        };

        if let Some(arr) = resolved.as_array() {
            let cs_name = arr.first().and_then(|o| o.as_name()).unwrap_or("");
            match cs_name {
                "ICCBased" => {
                    if let Some(stm_obj) = arr.get(1) {
                        if let Ok(stm) = self.doc.resolve(stm_obj) {
                            let n = stm.dict_get("N").and_then(|o| o.as_int()).unwrap_or(3);
                            return match n {
                                1 => ColorSpace::DeviceGray,
                                4 => ColorSpace::DeviceCMYK,
                                _ => ColorSpace::DeviceRGB,
                            };
                        }
                    }
                    return ColorSpace::DeviceRGB;
                }
                "CalGray" => {
                    let gamma = arr
                        .get(1)
                        .and_then(|o| o.dict_get("Gamma"))
                        .and_then(|o| o.as_f64())
                        .unwrap_or(1.0);
                    return ColorSpace::CalGray { gamma };
                }
                "CalRGB" => {
                    let gamma = arr
                        .get(1)
                        .and_then(|o| o.dict_get("Gamma"))
                        .and_then(|o| o.as_array())
                        .map(|a| {
                            [
                                a.first().and_then(|v| v.as_f64()).unwrap_or(1.0),
                                a.get(1).and_then(|v| v.as_f64()).unwrap_or(1.0),
                                a.get(2).and_then(|v| v.as_f64()).unwrap_or(1.0),
                            ]
                        })
                        .unwrap_or([1.0, 1.0, 1.0]);
                    return ColorSpace::CalRGB { gamma };
                }
                "Lab" => {
                    let range = arr
                        .get(1)
                        .and_then(|o| o.dict_get("Range"))
                        .and_then(|o| o.as_array())
                        .map(|a| {
                            [
                                a.first().and_then(|v| v.as_f64()).unwrap_or(-100.0),
                                a.get(1).and_then(|v| v.as_f64()).unwrap_or(100.0),
                                a.get(2).and_then(|v| v.as_f64()).unwrap_or(-100.0),
                                a.get(3).and_then(|v| v.as_f64()).unwrap_or(100.0),
                            ]
                        })
                        .unwrap_or([-100.0, 100.0, -100.0, 100.0]);
                    return ColorSpace::Lab { range };
                }
                "Indexed" | "I" => {
                    if arr.len() >= 4 {
                        let base = Box::new(self.resolve_colorspace(&arr[1], resources, depth + 1));
                        let hival = arr[2].as_int().unwrap_or(255).clamp(0, 255) as usize;
                        let lookup = match self.doc.resolve(&arr[3]) {
                            Ok(PdfObject::Str(b)) => b,
                            Ok(PdfObject::Stream(ref stm)) => self
                                .doc
                                .decode_stream(stm, arr[3].as_ref())
                                .unwrap_or_default(),
                            _ => Vec::new(),
                        };
                        return ColorSpace::Indexed {
                            base,
                            hival,
                            lookup,
                        };
                    }
                }
                "Separation" => {
                    if arr.len() >= 4 {
                        let alternate =
                            Box::new(self.resolve_colorspace(&arr[2], resources, depth + 1));
                        let tint = self.load_function(&arr[3]);
                        return ColorSpace::Separation {
                            alternate,
                            tint_transform: tint,
                        };
                    }
                }
                "DeviceN" => {
                    if arr.len() >= 4 {
                        let n_components = arr[1].as_array().map(|a| a.len()).unwrap_or(1).max(1);
                        let alternate =
                            Box::new(self.resolve_colorspace(&arr[2], resources, depth + 1));
                        let tint = self.load_function(&arr[3]);
                        return ColorSpace::DeviceN {
                            n_components,
                            alternate,
                            tint_transform: tint,
                        };
                    }
                }
                _ => {}
            }
        }
        ColorSpace::DeviceRGB
    }

    fn load_function(&self, obj: &PdfObject) -> Option<PdfFunction> {
        let obj_ref = obj.as_ref();
        let resolved = self.doc.resolve(obj).ok()?;
        let stream_data = match resolved {
            PdfObject::Stream(ref stm) => self.doc.decode_stream(stm, obj_ref).ok(),
            _ => None,
        };
        let doc = self.doc;
        let resolver = |sub: &PdfObject| -> Option<(PdfObject, Option<Vec<u8>>)> {
            let sr = sub.as_ref();
            let ro = doc.resolve(sub).ok()?;
            let sd = match ro {
                PdfObject::Stream(ref s) => doc.decode_stream(s, sr).ok(),
                _ => None,
            };
            Some((ro, sd))
        };
        let mut cache = HashMap::new();
        let mut nodes = 0usize;
        PdfFunction::from_object_resolved(
            &resolved,
            stream_data.as_deref(),
            self.limits,
            &resolver,
            &mut cache,
            &mut nodes,
            0,
        )
        .ok()
    }

    fn get_font_dict(&self, name: &str, resources: &Dict) -> Option<Dict> {
        resources
            .get("Font")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned())
            .and_then(|o| self.doc.resolve(&o).ok())
            .and_then(|o| o.as_dict().cloned())
    }

    fn get_font(&mut self, name: &str, resources: &Dict) -> LoadedFont {
        if let Some(cached) = self.font_cache.get(name) {
            return cached.clone();
        }
        let mut loaded;
        if let Some(fdict) = self.get_font_dict(name, resources) {
            let subtype = fdict.get("Subtype").and_then(|o| o.as_name()).unwrap_or("");
            let base_font = fdict
                .get("BaseFont")
                .and_then(|o| o.as_name())
                .unwrap_or("Helvetica");
            loaded = if subtype == "Type0" {
                self.load_type0_font(&fdict)
            } else {
                self.load_simple_font(&fdict, base_font)
            };
            if let Some(tu) = fdict.get("ToUnicode") {
                let tu_ref = tu.as_ref();
                if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(tu) {
                    if let Ok(bytes) = self.doc.decode_stream(&stm, tu_ref) {
                        loaded.to_unicode = parse_tounicode_cmap(&bytes);
                    }
                }
            }
        } else {
            loaded = LoadedFont::from_standard_name(name);
        }
        self.font_cache.insert(name.to_owned(), loaded.clone());
        loaded
    }

    fn load_simple_font(&self, fdict: &Dict, base_font: &str) -> LoadedFont {
        let mut loaded = None;
        if let Some(desc_obj) = fdict.get("FontDescriptor") {
            if let Ok(desc) = self.doc.resolve(desc_obj) {
                if let Some(ddict) = desc.as_dict() {
                    if let Some(ff2) = ddict.get("FontFile2") {
                        let ff_ref = ff2.as_ref();
                        if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff2) {
                            if let Ok(data) = self.doc.decode_stream(&stm, ff_ref) {
                                loaded = Some(LoadedFont::from_embedded(data));
                            }
                        }
                    }
                    if loaded.is_none() {
                        if let Some(ff3) = ddict.get("FontFile3") {
                            let ff_ref = ff3.as_ref();
                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff3) {
                                if let Ok(data) = self.doc.decode_stream(&stm, ff_ref) {
                                    let mut f = LoadedFont::default();
                                    if let Some(cff) = crate::type1_cff::parse_cff(&data, self.limits) {
                                        f.cff_or_t1 = Some(Arc::new(cff));
                                        loaded = Some(f);
                                    } else {
                                        loaded = Some(LoadedFont::from_embedded(data));
                                    }
                                }
                            }
                        }
                    }
                    if loaded.is_none() {
                        if let Some(ff1) = ddict.get("FontFile") {
                            let ff_ref = ff1.as_ref();
                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff1) {
                                let len1 = stm.dict.get("Length1").and_then(|o| o.as_int()).unwrap_or(0).max(0) as usize;
                                let len2 = stm.dict.get("Length2").and_then(|o| o.as_int()).unwrap_or(0).max(0) as usize;
                                if let Ok(data) = self.doc.decode_stream(&stm, ff_ref) {
                                    if let Some(t1) = crate::type1_cff::parse_type1(&data, len1, len2, self.limits) {
                                        let mut f = LoadedFont::default();
                                        f.cff_or_t1 = Some(Arc::new(t1));
                                        loaded = Some(f);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut font = loaded.unwrap_or_else(|| LoadedFont::from_standard_name(base_font));
        // Populate code -> glyph name map from /Encoding /Differences (used by CFF/Type1).
        if let Some(enc_obj) = fdict.get("Encoding") {
            if let Ok(enc) = self.doc.resolve(enc_obj) {
                if let Some(diffs) = enc
                    .dict_get("Differences")
                    .and_then(|o| self.doc.resolve(o).ok())
                {
                    if let Some(arr) = diffs.as_array() {
                        let mut cur = 0u16;
                        for item in arr {
                            match item {
                                PdfObject::Int(n) => cur = (*n).clamp(0, 255) as u16,
                                PdfObject::Name(n) => {
                                    if cur < 256 {
                                        font.code_names.insert(cur as u8, n.clone());
                                        cur += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        let first_char = fdict
            .get("FirstChar")
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as u16;
        if let Some(widths_obj) = fdict.get("Widths") {
            if let Ok(PdfObject::Array(widths)) = self.doc.resolve(widths_obj) {
                for (i, w) in widths.iter().enumerate() {
                    if let Some(val) = w.as_f64() {
                        font.widths.insert(first_char.saturating_add(i as u16), val);
                    }
                }
            }
        }
        font
    }

    fn load_type0_font(&self, fdict: &Dict) -> LoadedFont {
        let base_font = fdict
            .get("BaseFont")
            .and_then(|o| o.as_name())
            .unwrap_or("Helvetica");
        let mut font = LoadedFont::from_standard_name(base_font);
        font.is_cid = true;

        let mut is_vert = false;
        let mut embedded_cmap = None;
        if let Some(enc_obj) = fdict.get("Encoding") {
            match self.doc.resolve(enc_obj) {
                Ok(PdfObject::Name(n)) => {
                    is_vert = n.ends_with("-V");
                }
                Ok(PdfObject::Stream(ref stm)) => {
                    if let Ok(cmap_bytes) = self.doc.decode_stream(stm, enc_obj.as_ref()) {
                        embedded_cmap = Some(parse_cid_cmap(&cmap_bytes));
                    }
                    if stm.dict.get("WMode").and_then(|o| o.as_int()) == Some(1) {
                        is_vert = true;
                    }
                }
                _ => {}
            }
        }

        if let Some(desc_arr_obj) = fdict.get("DescendantFonts") {
            if let Ok(PdfObject::Array(arr)) = self.doc.resolve(desc_arr_obj) {
                if let Some(first) = arr.first() {
                    if let Ok(sub) = self.doc.resolve(first) {
                        if let Some(sdict) = sub.as_dict() {
                            let dw = sdict.get("DW").and_then(|o| o.as_f64()).unwrap_or(1000.0);
                            let dw2 = sdict
                                .get("DW2")
                                .and_then(|o| self.doc.resolve(o).ok())
                                .and_then(|o| o.as_array().map(|a| a.to_vec()))
                                .filter(|a| a.len() >= 2)
                                .map(|a| {
                                    [
                                        a[0].as_f64().unwrap_or(880.0),
                                        a[1].as_f64().unwrap_or(-1000.0),
                                    ]
                                })
                                .unwrap_or([880.0, -1000.0]);
                            font.default_width = dw;
                            font.dw2 = dw2;
                            let mut cid_widths = HashMap::new();
                            if let Some(w_obj) = sdict.get("W") {
                                if let Ok(PdfObject::Array(w_arr)) = self.doc.resolve(w_obj) {
                                    let mut idx = 0;
                                    while idx < w_arr.len() {
                                        let Some(c_first) = w_arr[idx].as_int() else {
                                            idx += 1;
                                            continue;
                                        };
                                        if idx + 1 >= w_arr.len() {
                                            break;
                                        }
                                        if let Ok(PdfObject::Array(list)) = self.doc.resolve(&w_arr[idx + 1]) {
                                            for (k, v) in list.iter().enumerate() {
                                                if let Some(wf) = v.as_f64() {
                                                    let cid = (c_first + k as i64).clamp(0, u16::MAX as i64) as u16;
                                                    cid_widths.insert(cid, wf);
                                                }
                                            }
                                            idx += 2;
                                        } else if idx + 2 < w_arr.len() {
                                            if let (Some(c_last), Some(wf)) = (w_arr[idx + 1].as_int(), w_arr[idx + 2].as_f64()) {
                                                let lo = c_first.clamp(0, u16::MAX as i64) as u16;
                                                let hi = c_last.clamp(0, u16::MAX as i64) as u16;
                                                for cid in lo..=hi {
                                                    cid_widths.insert(cid, wf);
                                                }
                                            }
                                            idx += 3;
                                        } else {
                                            break;
                                        }
                                    }
                                }
                            }
                            font.widths = cid_widths.clone();
                            if let Some(desc_obj) = sdict.get("FontDescriptor") {
                                if let Ok(desc) = self.doc.resolve(desc_obj) {
                                    if let Some(ddict) = desc.as_dict() {
                                        for key in ["FontFile2", "FontFile3"] {
                                            if let Some(ff) = ddict.get(key) {
                                                let ff_ref = ff.as_ref();
                                                if let Ok(PdfObject::Stream(stm)) =
                                                    self.doc.resolve(ff)
                                                {
                                                    if let Ok(data) =
                                                        self.doc.decode_stream(&stm, ff_ref)
                                                    {
                                                        let mut emb =
                                                            LoadedFont::from_embedded(data);
                                                        emb.is_cid = true;
                                                        emb.default_width = dw;
                                                        emb.dw2 = dw2;
                                                        emb.widths = cid_widths.clone();
                                                        font = emb;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        font.is_vertical = is_vert;
        if let Some(cm) = embedded_cmap {
            font.code_byte_lens = cm.code_byte_lens;
            font.cid_cmap = cm.cid_ranges;
        }
        font
    }

    fn draw_text_bytes(&mut self, bytes: &[u8], resources: &Dict) -> Result<()> {
        let font_name = self
            .gstate
            .font_name
            .clone()
            .unwrap_or_else(|| "Helvetica".to_string());

        // Check for Type 3 font first.
        if let Some(fdict) = self.get_font_dict(&font_name, resources) {
            if fdict.get("Subtype").and_then(|o| o.as_name()) == Some("Type3") {
                return self.draw_type3_text(&fdict, bytes, resources);
            }
        }

        let font = self.get_font(&font_name, resources);
        let is_vert = font.is_vertical;
        let tfs = self.gstate.font_size;
        let th = self.gstate.horiz_scale / 100.0;
        let tr = self.gstate.text_rise;
        let trm_mode = self.gstate.text_render_mode;
        let hidden = self.is_hidden();
        let eff_clip = if !hidden && trm_mode != 3 {
            self.effective_clip()
        } else {
            None
        };

        let ctm_scale = (self.gstate.ctm[0].hypot(self.gstate.ctm[1])
            * self.gstate.ctm[2].hypot(self.gstate.ctm[3]))
        .sqrt();
        let glyph_px_est = (tfs.abs() * ctm_scale).max(0.0);
        let skip_tiny = glyph_px_est < 0.05 && trm_mode == 0;

        let mut i = 0;
        while i < bytes.len() {
            self.text_steps += 1;
            if self.glyph_draws >= MAX_GLYPH_DRAWS || self.text_steps >= 200_000 {
                break;
            }
            let (code, adv_bytes) = font.next_code(bytes, i);
            i += adv_bytes;
            let ch = font.decode_code(code);
            let w0 = font.advance_width(code, ch) / 1000.0;
            let mut t_state = [tfs * th, 0.0, 0.0, tfs, 0.0, tr];
            if is_vert {
                // ISO 32000 §9.4.4: vertical glyph origin is offset by (-w0/2, -dw2[0]/1000).
                t_state[4] = -0.5 * w0 * tfs * th;
                t_state[5] = tr - (font.dw2[0] / 1000.0) * tfs;
            }
            let trm = mat_mul(mat_mul(t_state, self.text_matrix), self.gstate.ctm);

            if !hidden && !skip_tiny && trm_mode != 3 {
                self.glyph_draws += 1;
                let outline = font.glyph_outline(code, ch, self.limits);
                if !outline.is_empty() {
                    let dev_outline = outline.transform(trm);
                    let do_fill = matches!(trm_mode, 0 | 2 | 4 | 6);
                    let do_stroke = matches!(trm_mode, 1 | 2 | 5 | 6);
                    let do_clip = matches!(trm_mode, 4..=7);
                    if do_fill {
                        if let Some(pat_name) = self.gstate.fill_pattern.clone() {
                            let mut pat_clip = eff_clip
                                .clone()
                                .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                            if let Some(ref mut cm) = pat_clip {
                                cm.intersect_path(&dev_outline, FillRule::NonZero);
                                self.paint_pattern(&pat_name, resources, cm);
                            }
                        } else {
                            let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                            self.pixmap.fill_path_knockout(
                                &dev_outline,
                                FillRule::NonZero,
                                rgb,
                                self.gstate.fill_alpha,
                                self.gstate.blend_mode,
                                eff_clip.as_ref(),
                                self.knockout,
                            );
                        }
                    }
                    if do_stroke {
                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        // ISO 32000 §9.3.6: text stroke width is in user space (`ctm`), NOT multiplied
                        // by font size (`Tfs`). Transform `dev_outline` with IDENTITY_MAT and scaled width.
                        let mut text_stroke = self.gstate.stroke.clone();
                        let t_scale = (self.gstate.ctm[0].hypot(self.gstate.ctm[1])
                            * self.gstate.ctm[2].hypot(self.gstate.ctm[3]))
                        .sqrt()
                        .max(1e-6);
                        text_stroke.width *= t_scale;
                        if let Ok((st, da)) =
                            stroke_to_path(&dev_outline, IDENTITY_MAT, &text_stroke, self.limits)
                        {
                            self.pixmap.fill_path_knockout(
                                &st,
                                FillRule::NonZero,
                                rgb,
                                self.gstate.stroke_alpha * da,
                                self.gstate.blend_mode,
                                eff_clip.as_ref(),
                                self.knockout,
                            );
                        }
                    }
                    if do_clip {
                        self.text_clip_path.append(&dev_outline);
                    }
                }
            }

            let space_adj = if code == 0x20 { self.gstate.word_space } else { 0.0 };
            let advance = if is_vert {
                let ty = (font.dw2[1] / 1000.0) * tfs;
                [1.0, 0.0, 0.0, 1.0, 0.0, ty]
            } else {
                let tx = (w0 * tfs + self.gstate.char_space + space_adj) * th;
                [1.0, 0.0, 0.0, 1.0, tx, 0.0]
            };
            self.text_matrix = mat_mul(advance, self.text_matrix);
        }
        Ok(())
    }

    fn draw_type3_text(&mut self, fdict: &Dict, bytes: &[u8], page_res: &Dict) -> Result<()> {
        if self.depth >= MAX_FORM_DEPTH {
            return Ok(());
        }
        let font_mat = fdict
            .get("FontMatrix")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or([0.001, 0.0, 0.0, 0.001, 0.0, 0.0]);
        let font_res = fdict
            .get("Resources")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned())
            .unwrap_or_else(|| page_res.clone());
        let Some(char_procs) = fdict
            .get("CharProcs")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned())
        else {
            return Ok(());
        };
        let first_char = fdict
            .get("FirstChar")
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as usize;
        let widths: Vec<f64> = fdict
            .get("Widths")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
            .unwrap_or_default();

        // Build code -> glyph name map from /Encoding /Differences
        let mut code_names: HashMap<u8, String> = HashMap::new();
        if let Some(enc_obj) = fdict.get("Encoding") {
            if let Ok(enc) = self.doc.resolve(enc_obj) {
                if let Some(diffs) = enc
                    .dict_get("Differences")
                    .and_then(|o| self.doc.resolve(o).ok())
                {
                    if let Some(arr) = diffs.as_array() {
                        let mut cur = 0u16;
                        for item in arr {
                            match item {
                                PdfObject::Int(n) => cur = (*n).clamp(0, 255) as u16,
                                PdfObject::Name(n) => {
                                    if cur < 256 {
                                        code_names.insert(cur as u8, n.clone());
                                        cur += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let tfs = self.gstate.font_size;
        let th = self.gstate.horiz_scale / 100.0;
        let tr = self.gstate.text_rise;

        for &b in bytes {
            if !self.is_hidden() {
                if let Some(gname) = code_names.get(&b) {
                    if self.active_type3.contains(gname) {
                        continue; // Cycle protection (`type3_propia`)
                    }
                    if let Some(proc_obj) = char_procs.get(gname) {
                        let proc_ref = proc_obj.as_ref();
                        if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(proc_obj) {
                            if let Ok(data) = self.doc.decode_stream(&stm, proc_ref) {
                                self.active_type3.push(gname.clone());
                                let t_state = [tfs * th, 0.0, 0.0, tfs, 0.0, tr];
                                let glyph_ctm = mat_mul(
                                    mat_mul(mat_mul(font_mat, t_state), self.text_matrix),
                                    self.gstate.ctm,
                                );
                                let mut sub = Interpreter {
                                    doc: self.doc,
                                    pixmap: self.pixmap,
                                    initial_ctm: self.initial_ctm,
                                    gstate: GraphicsState {
                                        ctm: glyph_ctm,
                                        clip: self.gstate.clip.clone(),
                                        smask: self.gstate.smask.clone(),
                                        fill_cs: self.gstate.fill_cs.clone(),
                                        fill_color: self.gstate.fill_color.clone(),
                                        stroke_cs: self.gstate.stroke_cs.clone(),
                                        stroke_color: self.gstate.stroke_color.clone(),
                                        fill_alpha: self.gstate.fill_alpha,
                                        stroke_alpha: self.gstate.stroke_alpha,
                                        blend_mode: self.gstate.blend_mode,
                                        ..Default::default()
                                    },
                                    gstate_stack: Vec::new(),
                                    current_path: Path::new(),
                                    pending_clip: None,
                                    text_matrix: IDENTITY_MAT,
                                    text_line_matrix: IDENTITY_MAT,
                                    font_cache: self.font_cache,
                                    form_cache: self.form_cache,
                                    limits: self.limits,
                                    op_count: self.op_count,
                                    form_calls: self.form_calls,
                                    smask_calls: self.smask_calls,
                                    glyph_draws: self.glyph_draws,
                                    text_steps: self.text_steps,
                                    image_pixels_decoded: self.image_pixels_decoded,
                                    depth: self.depth + 1,
                                    pattern_depth: self.pattern_depth,
                                    in_compat: false,
                                    text_clip_path: Path::new(),
                                    oc_stack: Vec::new(),
                                    type3_d0_mode: false,
                                    type3_saw_d0: false,
                                    knockout: self.knockout,
                                    active_forms: self.active_forms.clone(),
                                    active_patterns: self.active_patterns.clone(),
                                    active_type3: self.active_type3.clone(),
                                };
                                let _ = sub.execute_stream(&data, &font_res);
                                self.op_count = sub.op_count;
                                self.form_calls = sub.form_calls;
                                self.smask_calls = sub.smask_calls;
                                self.glyph_draws = sub.glyph_draws;
                                self.active_type3.pop();
                            }
                        }
                    }
                }
            }
            let w0 = (b as usize)
                .checked_sub(first_char)
                .and_then(|idx| widths.get(idx))
                .copied()
                .unwrap_or(500.0);
            let tx = (w0 * font_mat[0] * tfs + self.gstate.char_space) * th;
            self.text_matrix = mat_mul([1.0, 0.0, 0.0, 1.0, tx, 0.0], self.text_matrix);
        }
        Ok(())
    }

    fn draw_shading(&mut self, name: &str, resources: &Dict) {
        let Some(sh_obj) = resources
            .get("Shading")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned())
        else {
            return;
        };
        let sh_ref = sh_obj.as_ref();
        let Ok(resolved) = self.doc.resolve(&sh_obj) else {
            return;
        };
        let Some(dict) = resolved.as_dict() else {
            return;
        };
        let Some(sh) = self.parse_shading(dict, sh_ref, resources) else {
            return;
        };
        let eff_clip = self.effective_clip();
        sh.render(
            self.pixmap,
            self.gstate.ctm,
            self.gstate.fill_alpha,
            self.gstate.blend_mode,
            eff_clip.as_ref(),
            self.limits,
        );
    }

    fn parse_shading(
        &self,
        dict: &Dict,
        obj_ref: Option<ObjRef>,
        resources: &Dict,
    ) -> Option<Shading> {
        let stype = dict.get("ShadingType")?.as_int()?;
        let cs = dict
            .get("ColorSpace")
            .map(|o| self.resolve_colorspace(o, resources, 0))
            .unwrap_or(ColorSpace::DeviceRGB);
        let bbox = dict
            .get("BBox")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o));
        let background = dict
            .get("Background")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .map(|a| {
                let vals: Vec<f64> = a.iter().filter_map(|v| v.as_f64()).collect();
                cs.to_rgb(&vals)
            });

        if matches!(stype, 4..=7) {
            let stm_obj = match obj_ref {
                Some(r) => self.doc.get_object(r).ok()?,
                None => return None,
            };
            let PdfObject::Stream(stm) = stm_obj else {
                return None;
            };
            let data = self.doc.decode_stream(&stm, obj_ref).ok()?;
            let bp_coord = dict
                .get("BitsPerCoordinate")
                .and_then(|o| o.as_int())
                .unwrap_or(8) as usize;
            let bp_comp = dict
                .get("BitsPerComponent")
                .and_then(|o| o.as_int())
                .unwrap_or(8) as usize;
            let bp_flag = dict
                .get("BitsPerFlag")
                .and_then(|o| o.as_int())
                .unwrap_or(8) as usize;
            let decode = dict
                .get("Decode")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| o.as_array().map(|a| a.to_vec()))
                .map(|a| {
                    let mut pairs = Vec::new();
                    let mut i = 0;
                    while i + 1 < a.len() {
                        pairs.push((
                            a[i].as_f64().unwrap_or(0.0),
                            a[i + 1].as_f64().unwrap_or(1.0),
                        ));
                        i += 2;
                    }
                    pairs
                })
                .unwrap_or_default();
            let func = dict.get("Function").and_then(|o| self.load_function(o));
            let max_tris = 100_000;
            let triangles = match stype {
                4 => parse_type4_mesh(&data, bp_coord, bp_comp, bp_flag, &decode, &cs, func.as_ref(), max_tris),
                5 => {
                    let vpr = dict
                        .get("VerticesPerRow")
                        .and_then(|o| o.as_int())
                        .unwrap_or(2) as usize;
                    parse_type5_mesh(&data, bp_coord, bp_comp, vpr, &decode, &cs, func.as_ref(), max_tris)
                }
                6 => parse_patch_mesh(&data, false, bp_coord, bp_comp, bp_flag, &decode, &cs, func.as_ref(), max_tris),
                7 => parse_patch_mesh(&data, true, bp_coord, bp_comp, bp_flag, &decode, &cs, func.as_ref(), max_tris),
                _ => Vec::new(),
            };
            return Some(Shading::Mesh {
                triangles,
                bbox,
                background,
            });
        }

        let func = self.load_function(dict.get("Function")?)?;
        let domain = dict
            .get("Domain")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .filter(|a| a.len() >= 2)
            .map(|a| [a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(1.0)])
            .unwrap_or([0.0, 1.0]);
        let extend = dict
            .get("Extend")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .map(|a| {
                [
                    a.first().and_then(|v| v.as_bool()).unwrap_or(false),
                    a.get(1).and_then(|v| v.as_bool()).unwrap_or(false),
                ]
            })
            .unwrap_or([false, false]);

        match stype {
            1 => {
                let d4 = dict
                    .get("Domain")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| parse_rect(&o))
                    .unwrap_or([0.0, 1.0, 0.0, 1.0]);
                let matrix = dict
                    .get("Matrix")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| parse_matrix(&o))
                    .unwrap_or(IDENTITY_MAT);
                Some(Shading::FunctionBased {
                    domain: d4,
                    matrix,
                    color_space: cs,
                    function: func,
                    bbox,
                    background,
                })
            }
            2 => {
                let c = dict.get("Coords").and_then(|o| self.doc.resolve(o).ok())?;
                let arr = c.as_array()?;
                if arr.len() < 4 {
                    return None;
                }
                Some(Shading::Axial {
                    coords: [
                        arr[0].as_f64()?,
                        arr[1].as_f64()?,
                        arr[2].as_f64()?,
                        arr[3].as_f64()?,
                    ],
                    domain,
                    extend,
                    color_space: cs,
                    function: func,
                    bbox,
                    background,
                })
            }
            3 => {
                let c = dict.get("Coords").and_then(|o| self.doc.resolve(o).ok())?;
                let arr = c.as_array()?;
                if arr.len() < 6 {
                    return None;
                }
                Some(Shading::Radial {
                    coords: [
                        arr[0].as_f64()?,
                        arr[1].as_f64()?,
                        arr[2].as_f64()?,
                        arr[3].as_f64()?,
                        arr[4].as_f64()?,
                        arr[5].as_f64()?,
                    ],
                    domain,
                    extend,
                    color_space: cs,
                    function: func,
                    bbox,
                    background,
                })
            }
            _ => None,
        }
    }

    fn draw_xobject(&mut self, name: &str, resources: &Dict) -> Result<()> {
        let Some(xo_obj) = resources
            .get("XObject")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned())
        else {
            return Ok(());
        };
        let xo_ref = xo_obj.as_ref();
        let Ok(PdfObject::Stream(stm)) = self.doc.resolve(&xo_obj) else {
            return Ok(());
        };
        // Check optional content layer (/OC) on XObject.
        if let Some(oc_obj) = stm.dict.get("OC") {
            if !self.doc.is_oc_visible(oc_obj) {
                return Ok(());
            }
        }
        let subtype = stm.dict.get("Subtype").and_then(|o| o.as_name()).unwrap_or("");
        match subtype {
            "Form" => self.draw_form_xobject(&stm, xo_ref, resources),
            "Image" => {
                if !self.is_hidden() {
                    self.draw_image_xobject(&stm, xo_ref, resources)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn draw_form_xobject(
        &mut self,
        stm: &PdfStream,
        obj_ref: Option<ObjRef>,
        parent_resources: &Dict,
    ) -> Result<()> {
        if self.depth >= MAX_FORM_DEPTH || self.form_calls >= MAX_FORM_CALLS {
            return Ok(());
        }
        if let Some(r) = obj_ref {
            if self.active_forms.contains(&r) {
                return Ok(()); // Cycle protection (`form_doble`)
            }
            self.active_forms.push(r);
        }
        self.form_calls += 1;

        let saved = self.gstate.clone();
        let saved_initial_ctm = self.initial_ctm;
        let (form_mat, bbox_opt, form_res_opt, group_dict, data) = if let Some(r) = obj_ref {
            if let Some(cached) = self.form_cache.get(&r) {
                (
                    cached.matrix,
                    cached.bbox,
                    cached.resources.clone(),
                    cached.group.clone(),
                    cached.data.clone(),
                )
            } else {
                let fm = stm
                    .dict
                    .get("Matrix")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| parse_matrix(&o))
                    .unwrap_or(IDENTITY_MAT);
                let bb = stm
                    .dict
                    .get("BBox")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| parse_rect(&o));
                let fr = stm
                    .dict
                    .get("Resources")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| o.as_dict().cloned())
                    .map(Arc::new);
                let gd = stm
                    .dict
                    .get("Group")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| o.as_dict().cloned());
                let decoded = self.doc.decode_stream(stm, Some(r))?;
                if self.form_cache.len() < 1024 && decoded.len() <= 256 * 1024 {
                    self.form_cache.insert(
                        r,
                        CachedForm {
                            data: decoded.clone(),
                            bbox: bb,
                            matrix: fm,
                            resources: fr.clone(),
                            group: gd.clone(),
                        },
                    );
                }
                (fm, bb, fr, gd, decoded)
            }
        } else {
            let fm = stm
                .dict
                .get("Matrix")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| parse_matrix(&o))
                .unwrap_or(IDENTITY_MAT);
            let bb = stm
                .dict
                .get("BBox")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| parse_rect(&o));
            let fr = stm
                .dict
                .get("Resources")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| o.as_dict().cloned())
                .map(Arc::new);
            let gd = stm
                .dict
                .get("Group")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| o.as_dict().cloned());
            let decoded = self.doc.decode_stream(stm, None)?;
            (fm, bb, fr, gd, decoded)
        };

        self.gstate.ctm = mat_mul(form_mat, self.gstate.ctm);
        let form_initial_ctm = self.gstate.ctm;
        self.initial_ctm = form_initial_ctm;
        if let Some(bbox) = bbox_opt {
            let mut bp = Path::new();
            let _ = bp.rect(bbox[0], bbox[1], bbox[2] - bbox[0], bbox[3] - bbox[1], self.limits);
            let dev_bp = bp.transform(self.gstate.ctm);
            self.apply_clip_path(&dev_bp, FillRule::NonZero);
        }

        let form_res_owned = form_res_opt;
        let form_res: &Dict = form_res_owned
            .as_deref()
            .unwrap_or(parent_resources);
        let has_group = group_dict.is_some();
        let is_isolated = group_dict
            .as_ref()
            .and_then(|g| g.get("I").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let is_knockout = group_dict
            .as_ref()
            .and_then(|g| g.get("K").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        self.depth += 1;
        if has_group && (is_isolated || is_knockout || saved.fill_alpha < 0.999) {
            if let Some(mut group_pix) =
                Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
            {
                let mut inherited = saved.clone();
                inherited.ctm = self.gstate.ctm;
                inherited.clip = None;
                inherited.smask = None;
                inherited.fill_alpha = 1.0;
                inherited.stroke_alpha = 1.0;
                inherited.blend_mode = BlendMode::Normal;
                let mut group_interp = Interpreter {
                    doc: self.doc,
                    pixmap: &mut group_pix,
                    initial_ctm: form_initial_ctm,
                    gstate: inherited,
                    gstate_stack: Vec::new(),
                    current_path: Path::new(),
                    pending_clip: None,
                    text_matrix: IDENTITY_MAT,
                    text_line_matrix: IDENTITY_MAT,
                    font_cache: self.font_cache,
                    form_cache: self.form_cache,
                    limits: self.limits,
                    op_count: self.op_count,
                    form_calls: self.form_calls,
                    smask_calls: self.smask_calls,
                    glyph_draws: self.glyph_draws,
                    text_steps: self.text_steps,
                    image_pixels_decoded: self.image_pixels_decoded,
                    depth: self.depth,
                    pattern_depth: self.pattern_depth,
                    in_compat: false,
                    text_clip_path: Path::new(),
                    oc_stack: Vec::new(),
                    type3_d0_mode: false,
                    type3_saw_d0: false,
                    knockout: is_knockout,
                    active_forms: self.active_forms.clone(),
                    active_patterns: self.active_patterns.clone(),
                    active_type3: self.active_type3.clone(),
                };
                let _ = group_interp.execute_stream(&data, form_res);
                self.op_count = group_interp.op_count;
                self.form_calls = group_interp.form_calls;
                self.smask_calls = group_interp.smask_calls;
                self.glyph_draws = group_interp.glyph_draws;
                self.pixmap.composite_over(
                    &group_pix,
                    saved.fill_alpha,
                    saved.blend_mode,
                    saved.clip.as_ref(),
                );
            }
        } else {
            let _ = self.execute_stream(&data, form_res);
        }
        self.depth -= 1;
        if obj_ref.is_some() {
            self.active_forms.pop();
        }
        self.gstate = saved;
        self.initial_ctm = saved_initial_ctm;
        Ok(())
    }

    fn draw_image_xobject(
        &mut self,
        stm: &PdfStream,
        obj_ref: Option<ObjRef>,
        resources: &Dict,
    ) -> Result<()> {
        let w = stm
            .dict
            .get("Width")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as u32;
        let h = stm
            .dict
            .get("Height")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as u32;
        if w == 0 || h == 0 {
            return Ok(());
        }
        if (w as u64) * (h as u64) > self.limits.max_image_pixels {
            return Err(PdfError::LimitExceeded("image XObject pixel count"));
        }
        // Cumulative per-page decoded image budget prevents thumbnail bombs (`jpeg_progresivos`).
        let px_count = (w as u64) * (h as u64);
        if self.image_pixels_decoded.saturating_add(px_count) > self.limits.max_image_pixels {
            return Ok(());
        }
        self.image_pixels_decoded = self.image_pixels_decoded.saturating_add(px_count);

        let is_mask = stm
            .dict
            .get("ImageMask")
            .and_then(|o| o.as_bool())
            .unwrap_or(false);
        let bpc = stm
            .dict
            .get("BitsPerComponent")
            .and_then(|o| o.as_int())
            .unwrap_or(if is_mask { 1 } else { 8 })
            .max(1) as usize;
        let decode_arr: Option<Vec<f64>> = stm
            .dict
            .get("Decode")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| {
                o.as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
            });
        let color_key_mask: Option<Vec<f64>> = stm
            .dict
            .get("Mask")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| {
                o.as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
            });

        let (filters, parms) = extract_filters(&stm.dict);
        let is_jpeg = filters.iter().any(|&f| f == "DCTDecode" || f == "DCT");
        let is_jbig2 = filters.iter().any(|&f| f == "JBIG2Decode");

        let rgba = if is_jpeg {
            let raw = self.doc.raw_stream_bytes(stm, obj_ref);
            let Ok(jpeg) = decode_jpeg(&raw, self.limits) else {
                return Ok(());
            };
            jpeg_to_rgba(&jpeg, decode_arr.as_deref())
        } else if is_jbig2 {
            // Resolve optional /DecodeParms -> /JBIG2Globals stream.
            let globals_bytes: Option<Vec<u8>> = parms
                .iter()
                .zip(filters.iter())
                .find(|(_, f)| **f == "JBIG2Decode")
                .and_then(|(p, _)| *p)
                .and_then(|d| d.get("JBIG2Globals"))
                .and_then(|g_obj| {
                    let gr = g_obj.as_ref();
                    if let Ok(PdfObject::Stream(gs)) = self.doc.resolve(g_obj) {
                        self.doc.decode_stream(&gs, gr).ok()
                    } else {
                        None
                    }
                });
            let raw = self.doc.raw_stream_bytes(stm, obj_ref);
            // If another filter (e.g. FlateDecode) precedes JBIG2Decode, decode non-JBIG2 prefix.
            let pre_jbig2 = if filters.len() > 1 && filters[0] != "JBIG2Decode" {
                let mut pre_dict = stm.dict.clone();
                let pre_filters: Vec<PdfObject> = filters
                    .iter()
                    .take_while(|f| **f != "JBIG2Decode")
                    .map(|f| PdfObject::Name((*f).to_string()))
                    .collect();
                pre_dict.insert("Filter".to_string(), PdfObject::Array(pre_filters));
                crate::filter::decode_stream_bytes(&raw, &pre_dict, self.limits).unwrap_or(raw)
            } else {
                raw
            };
            let Ok(pixels) =
                crate::filter::decode_jbig2(&pre_jbig2, globals_bytes.as_deref(), self.limits)
            else {
                return Ok(());
            };
            let cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_colorspace(o, resources, 0))
                .unwrap_or(ColorSpace::DeviceGray);
            let fill_rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            decode_raw_image_to_rgba(
                w,
                h,
                1,
                is_mask,
                fill_rgb,
                &cs,
                &pixels,
                decode_arr.as_deref(),
                color_key_mask.as_deref(),
            )
        } else {
            let Ok(pixels) = self.doc.decode_stream(stm, obj_ref) else {
                return Ok(());
            };
            let cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_colorspace(o, resources, 0))
                .unwrap_or(ColorSpace::DeviceRGB);
            let fill_rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            decode_raw_image_to_rgba(
                w,
                h,
                bpc,
                is_mask,
                fill_rgb,
                &cs,
                &pixels,
                decode_arr.as_deref(),
                color_key_mask.as_deref(),
            )
        };

        // High-resolution independent mask buffer (`mascara_fina`): supports both
        // `/Mask <ImageMaskStream>` and `/SMask <GrayImageStream>` without downsampling to image size.
        let mut hi_mask: Option<(u32, u32, Vec<u8>)> = None;

        // Explicit /Mask <Stream> (ImageMask: bit 0 = opaque, bit 1 = transparent)
        if color_key_mask.is_none() {
            if let Some(mask_obj) = stm.dict.get("Mask") {
                let mask_ref = mask_obj.as_ref();
                if let Ok(PdfObject::Stream(m_stm)) = self.doc.resolve(mask_obj) {
                    if let Ok(m_bytes) = self.doc.decode_stream(&m_stm, mask_ref) {
                        let mw = m_stm.dict.get("Width").and_then(|o| o.as_int()).unwrap_or(w as i64).max(1) as u32;
                        let mh = m_stm.dict.get("Height").and_then(|o| o.as_int()).unwrap_or(h as i64).max(1) as u32;
                        if (mw as u64) * (mh as u64) <= self.limits.max_image_pixels {
                            let row_bytes = (mw as usize + 7) / 8;
                            let mut buf = vec![255u8; (mw as usize) * (mh as usize)];
                            for y in 0..mh as usize {
                                for x in 0..mw as usize {
                                    let byte = m_bytes.get(y * row_bytes + x / 8).copied().unwrap_or(0);
                                    let bit = (byte >> (7 - (x % 8))) & 1;
                                    if bit != 0 {
                                        buf[y * mw as usize + x] = 0;
                                    }
                                }
                            }
                            hi_mask = Some((mw, mh, buf));
                        }
                    }
                }
            }
        }

        // Apply optional /SMask soft mask image at its native resolution.
        if let Some(smask_obj) = stm.dict.get("SMask") {
            let smask_ref = smask_obj.as_ref();
            if let Ok(PdfObject::Stream(sm_stm)) = self.doc.resolve(smask_obj) {
                if let Ok(sm_bytes) = self.doc.decode_stream(&sm_stm, smask_ref) {
                    let sw = sm_stm
                        .dict
                        .get("Width")
                        .and_then(|o| o.as_int())
                        .unwrap_or(w as i64)
                        .max(1) as u32;
                    let sh = sm_stm
                        .dict
                        .get("Height")
                        .and_then(|o| o.as_int())
                        .unwrap_or(h as i64)
                        .max(1) as u32;
                    if (sw as u64) * (sh as u64) <= self.limits.max_image_pixels {
                        hi_mask = Some((sw, sh, sm_bytes));
                    }
                }
            }
        }

        let eff_clip = self.effective_clip();
        let hi_ref = hi_mask.as_ref().map(|(mw, mh, buf)| (*mw, *mh, buf.as_slice()));
        self.pixmap.draw_image_with_mask(
            w,
            h,
            &rgba,
            self.gstate.ctm,
            self.gstate.fill_alpha,
            self.gstate.blend_mode,
            eff_clip.as_ref(),
            hi_ref,
        );
        Ok(())
    }

    fn handle_inline_image(&mut self, lex: &mut Lexer<'_>, resources: &Dict) -> Result<()> {
        let mut dict = Dict::new();
        while let Some(tok) = lex.read_token()? {
            if matches!(tok, Token::Keyword(ref k) if k == "ID") {
                break;
            }
            if let Token::Name(k) = tok {
                let norm_key = match k.as_str() {
                    "W" => "Width",
                    "H" => "Height",
                    "BPC" => "BitsPerComponent",
                    "CS" => "ColorSpace",
                    "F" => "Filter",
                    "IM" => "ImageMask",
                    other => other,
                };
                if let Ok(val) = lex.parse_object(0) {
                    let norm_val = match val {
                        PdfObject::Name(ref n) if norm_key == "ColorSpace" => {
                            PdfObject::Name(match n.as_str() {
                                "G" => "DeviceGray".to_string(),
                                "RGB" => "DeviceRGB".to_string(),
                                "CMYK" => "DeviceCMYK".to_string(),
                                other => other.to_string(),
                            })
                        }
                        PdfObject::Name(ref n) if norm_key == "Filter" => {
                            PdfObject::Name(match n.as_str() {
                                "Fl" => "FlateDecode".to_string(),
                                "AHx" => "ASCIIHexDecode".to_string(),
                                "A85" => "ASCII85Decode".to_string(),
                                "RL" => "RunLengthDecode".to_string(),
                                "DCT" => "DCTDecode".to_string(),
                                other => other.to_string(),
                            })
                        }
                        other => other,
                    };
                    dict.insert(norm_key.to_string(), norm_val);
                }
            }
        }
        let rem = lex.remaining();
        if !rem.is_empty() && crate::lexer::is_whitespace(rem[0]) {
            lex.pos += 1;
        }
        let start = lex.pos;
        let rem = lex.remaining();
        let mut end = rem.len();
        let mut found_ei = false;
        for i in 0..rem.len().saturating_sub(2) {
            if crate::lexer::is_whitespace(rem[i])
                && rem[i + 1] == b'E'
                && rem[i + 2] == b'I'
                && (i + 3 == rem.len() || crate::lexer::is_whitespace(rem[i + 3]))
            {
                end = i;
                lex.pos = start + i + 3;
                found_ei = true;
                break;
            }
        }
        if !found_ei {
            // Unclosed inline image (`bi_repetido`): advance to EOF to avoid O(N^2) rescanning.
            lex.pos = start + rem.len();
            return Ok(());
        }
        let payload = rem[..end].to_vec();
        let stm = PdfStream {
            dict,
            data_offset: 0,
            data_len: payload.len(),
            inline_data: Some(payload),
        };
        if !self.is_hidden() {
            let _ = self.draw_image_xobject(&stm, None, resources);
        }
        Ok(())
    }
}

fn jpeg_to_rgba(j: &crate::filter::DecodedJpeg, decode: Option<&[f64]>) -> Vec<u8> {
    let n = (j.width as usize) * (j.height as usize);
    let mut out = Vec::with_capacity(n * 4);
    let apply_dec = |raw: u8, ch: usize| -> f64 {
        let t = raw as f64 / 255.0;
        if let Some(d) = decode {
            if ch * 2 + 1 < d.len() {
                let dmin = d[ch * 2];
                let dmax = d[ch * 2 + 1];
                return dmin + t * (dmax - dmin);
            }
        }
        t
    };

    match j.channels {
        1 => {
            for &g in &j.data {
                let v = (apply_dec(g, 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                out.extend_from_slice(&[v, v, v, 255]);
            }
        }
        3 => {
            for c in j.data.chunks_exact(3) {
                out.extend_from_slice(&[
                    (apply_dec(c[0], 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (apply_dec(c[1], 1).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (apply_dec(c[2], 2).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    255,
                ]);
            }
        }
        4 => {
            // Note: `jpeg-decoder` already returns Adobe-inverted CMYK bytes (255 - ink) for YCCK.
            // Wait: in PDF spec, /Decode [1 0 1 0 1 0 1 0] means raw bytes are inverted inks.
            for c in j.data.chunks_exact(4) {
                let (c0, m0, y0, k0) = (
                    apply_dec(255 - c[0], 0),
                    apply_dec(255 - c[1], 1),
                    apply_dec(255 - c[2], 2),
                    apply_dec(255 - c[3], 3),
                );
                let rgb = crate::color::cmyk_to_rgb(c0, m0, y0, k0);
                out.extend_from_slice(&[
                    (rgb[0] * 255.0 + 0.5) as u8,
                    (rgb[1] * 255.0 + 0.5) as u8,
                    (rgb[2] * 255.0 + 0.5) as u8,
                    255,
                ]);
            }
        }
        _ => {}
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn decode_raw_image_to_rgba(
    w: u32,
    h: u32,
    bpc: usize,
    is_mask: bool,
    fill_rgb: [f32; 3],
    cs: &ColorSpace,
    pixels: &[u8],
    decode: Option<&[f64]>,
    color_key_mask: Option<&[f64]>,
) -> Vec<u8> {
    let n = (w as usize) * (h as usize);
    let mut out = Vec::with_capacity(n * 4);
    if is_mask {
        let row_bytes = (w as usize + 7) / 8;
        let fr = (fill_rgb[0] * 255.0 + 0.5) as u8;
        let fg = (fill_rgb[1] * 255.0 + 0.5) as u8;
        let fb = (fill_rgb[2] * 255.0 + 0.5) as u8;
        let invert = decode
            .map(|d| d.len() >= 2 && d[0] > d[1])
            .unwrap_or(false);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let byte = pixels.get(y * row_bytes + x / 8).copied().unwrap_or(255);
                let bit = (byte >> (7 - (x % 8))) & 1;
                let paint = if invert { bit == 1 } else { bit == 0 };
                if paint {
                    out.extend_from_slice(&[fr, fg, fb, 255]);
                } else {
                    out.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        return out;
    }

    let nc = cs.n_components();
    let max_val = ((1u32 << bpc.min(16)) - 1).max(1) as f64;
    let is_indexed = matches!(cs, ColorSpace::Indexed { .. });
    let mut comps = vec![0.0f64; nc];
    let mut raw_samples = vec![0.0f64; nc];

    let row_bytes = ((w as usize) * nc * bpc + 7) / 8;
    for y in 0..h as usize {
        let row_start = y * row_bytes;
        for x in 0..w as usize {
            for j in 0..nc {
                let raw = if bpc == 8 {
                    pixels.get(row_start + x * nc + j).copied().unwrap_or(0) as f64
                } else {
                    let bit_pos = (x * nc + j) * bpc;
                    let byte = pixels.get(row_start + bit_pos / 8).copied().unwrap_or(0);
                    let shift = 8 - bpc - (bit_pos % 8);
                    ((byte >> shift) & ((1u8 << bpc.min(7)) - 1)) as f64
                };
                raw_samples[j] = raw;
                comps[j] = if let Some(d) = decode {
                    if j * 2 + 1 < d.len() {
                        let dmin = d[j * 2];
                        let dmax = d[j * 2 + 1];
                        dmin + (raw / max_val) * (dmax - dmin)
                    } else if is_indexed {
                        raw
                    } else {
                        raw / max_val
                    }
                } else if is_indexed {
                    raw
                } else {
                    raw / max_val
                };
            }

            let mut masked = false;
            if let Some(mk) = color_key_mask {
                if mk.len() >= nc * 2 {
                    masked = true;
                    for j in 0..nc {
                        if raw_samples[j] < mk[j * 2] || raw_samples[j] > mk[j * 2 + 1] {
                            masked = false;
                            break;
                        }
                    }
                }
            }

            if masked {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let rgb = cs.to_rgb(&comps);
                out.extend_from_slice(&[
                    (rgb[0] * 255.0 + 0.5) as u8,
                    (rgb[1] * 255.0 + 0.5) as u8,
                    (rgb[2] * 255.0 + 0.5) as u8,
                    255,
                ]);
            }
        }
    }
    out
}

#[inline]
fn num(args: &[PdfObject], idx: usize) -> f64 {
    args.get(idx).and_then(|o| o.as_f64()).unwrap_or(0.0)
}
