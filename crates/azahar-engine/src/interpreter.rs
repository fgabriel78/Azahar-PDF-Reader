use std::collections::HashMap;
use std::sync::Arc;

use crate::color::{lum, BlendMode, ColorSpace};
use crate::document::{Document, PageEntry};
use crate::filter::{decode_jpeg_with_options, decode_jpx, extract_filters};
use crate::font::{
    glyph_name_to_char, load_cid_cmap, mac_roman_decode, parse_tounicode_cmap, parse_vertical_widths,
    standard_encoding_name, win_ansi_decode, win_ansi_name, zapf_dingbats_decode,
    zapf_dingbats_name, LoadedFont,
};
use crate::function::PdfFunction;
use crate::lexer::{is_whitespace, is_ws_or_delim, skip_whitespace, ContentToken, Lexer, Token, POW10};
use crate::limits::{Limits, PdfError, Result};
use crate::object::{
    mat_invert, mat_mul, mat_transform_point, parse_matrix, parse_rect, Dict, ObjRef, PdfObject,
    PdfStream, IDENTITY_MAT,
};
use crate::path::{stroke_to_path, FillRule, LineCap, LineJoin, Path, StrokeStyle};
use crate::raster::{CachedGlyphMask, ClipBatchOp, ClipMask, ClipRef, CoverageLayer, DotLayer, Pixmap, PreparedFill, TextKnockout};
use crate::shading::{parse_patch_mesh, parse_type4_mesh, parse_type4_mesh_parametric, Shading};
use crate::text::{PageText, TextCollector};

const MAX_FORM_CALLS: usize = 250_000;
const MAX_FORM_DEPTH: usize = 512;
/// Budget of device pixels painted inside Form XObjects, in units of cheap (opaque, Normal-blend)
/// pixels; costly ones weigh `COSTLY_FORM_PIXEL_WEIGHT`, so 50M blended pixels at most.
const MAX_FORM_PIXELS: u64 = 2_000_000_000;
const COSTLY_FORM_PIXEL_WEIGHT: u64 = 40;
/// Isolated groups that only place other groups (and everything nested in them) are cached at
/// this many texture pixels per device pixel (per axis), and at least `FORM_GROUP_MIN_TEX`
/// pixels on their long side, so nested group levels keep sub-pixel detail instead of
/// compounding a resample blur at every level.
const FORM_GROUP_OVERSAMPLE: f64 = 4.0;
const FORM_GROUP_MIN_TEX: f64 = 512.0;
const FORM_GROUP_MAX_OVER: f64 = 32.0;
const FORM_GROUP_MAX_DIM: f64 = 2048.0;
/// The same for groups whose resources blend non-linearly (blend modes, soft masks): a blend
/// of resampled averages is not the average of the blend, so they keep finer textures.
const FORM_GROUP_BLEND_OVERSAMPLE: f64 = 8.0;
const FORM_GROUP_BLEND_MIN_TEX: f64 = 4096.0;
const FORM_GROUP_BLEND_MAX_DIM: f64 = 4096.0;
/// Texels per device pixel from which nested groups drawn with a non-Normal blend mode are
/// point-sampled into their parent group texture instead of filtered.
const FORM_GROUP_POINT_SAMPLE_OVER: f64 = 24.0;
const MAX_FORM_PIX_ENTRIES: usize = 512;
const MAX_FORM_PIX_BYTES: usize = 1024 * 1024 * 1024;
const MAX_PATTERN_DEPTH: usize = 64;
const MAX_SMASK_CALLS: usize = 4096;
const MAX_GLYPH_DRAWS: usize = 100_000;
const SMALL_FORM_BYTES: usize = 256 * 1024;
const MAX_CACHED_FORM_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_FORMS_BIG_BYTES: usize = 128 * 1024 * 1024;
/// Decoded bytes that ahead-of-draw JPEG decoding may hold at once.
const PREFETCH_JPEG_BYTES: usize = 256 * 1024 * 1024;
const TYPE3_PROC_BYTES: usize = 32 * 1024 * 1024;

/// Decoded Form XObject content shared by all its uses, with lazily memoised scans.
struct FormBody {
    bytes: Vec<u8>,
    builtin_only: std::sync::OnceLock<bool>,
    only_places_forms: std::sync::OnceLock<bool>,
}

impl FormBody {
    fn new(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            bytes,
            builtin_only: std::sync::OnceLock::new(),
            only_places_forms: std::sync::OnceLock::new(),
        })
    }

    fn uses_only_builtin_names(&self) -> bool {
        *self.builtin_only.get_or_init(|| form_uses_only_builtin_names(&self.bytes))
    }

    fn only_places_forms(&self) -> bool {
        *self.only_places_forms.get_or_init(|| content_only_places_forms(&self.bytes))
    }
}

impl std::ops::Deref for FormBody {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

struct CachedForm {
    data: Arc<FormBody>,
    bbox: Option<[f64; 4]>,
    matrix: [f64; 6],
    resources: Option<Arc<Dict>>,
    group: Option<Dict>,
    oc: Option<PdfObject>,
    scope: u64,
}

struct CachedImage {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    hi_mask: Option<(u32, u32, Vec<u8>)>,
    smask: Option<Arc<DecodedSMask>>,
}

type ImageCacheKey = (ObjRef, u64, Option<(u32, u32)>);

/// A pre-decoded JPEG, and whether its `data` already holds the image's RGBA pixels.
type PrefetchedJpeg = (crate::filter::DecodedJpeg, bool);
type PendingJpeg = std::sync::mpsc::Receiver<Option<PrefetchedJpeg>>;
type PendingStream = std::sync::mpsc::Receiver<Option<Vec<u8>>>;

enum PrefetchJob {
    Jpeg {
        raw: Vec<u8>,
        prefix_dict: Option<Dict>,
        color_transform: Option<i64>,
        size: (u32, u32),
        target: Option<(u32, u32)>,
        /// Convert CMYK output to RGBA too: nothing but the samples (no /Decode, color key
        /// /Mask or soft-mask /Matte) determines its colors.
        cmyk_rgba: bool,
        tx: std::sync::mpsc::SyncSender<Option<PrefetchedJpeg>>,
    },
    Stream {
        raw: Vec<u8>,
        dict: Dict,
        tx: std::sync::mpsc::SyncSender<Option<Vec<u8>>>,
    },
}

type GlyphMaskKey = (u64, u32, u8, [u32; 4], u8, u8);
type GlyphStrokePathKey = (u64, u32, u8, [u32; 4], u64);

/// A deferred glyph paint of [`Interpreter::draw_text_bytes`]: a coverage mask blitted at a
/// pixel origin, or a nonzero path fill under a matrix; both with colour and alpha.
enum TextOp {
    Blit(Arc<CachedGlyphMask>, i32, i32, [f32; 3], f32),
    Fill(Arc<Path>, [f64; 6], [f32; 3], f32),
    /// A glyph outline under its text rendering matrix whose mask is not cached yet.
    NewMask(GlyphMaskKey, Arc<Path>, [f64; 6], [f32; 3], f32),
}

enum PreparedTextOp {
    None,
    Fill(PreparedFill),
    Mask(Option<CachedGlyphMask>),
}

#[derive(Default)]
pub(crate) struct RenderCache {
    forms: HashMap<ObjRef, CachedForm>,
    /// Decoded bytes held by `forms` entries larger than `SMALL_FORM_BYTES`.
    forms_big_bytes: usize,
    form_pix: HashMap<(ObjRef, u32, u32, bool, u64), (Arc<Pixmap>, [f64; 4])>,
    pattern_mean: HashMap<(ObjRef, u64), [f32; 4]>,
    pattern_tile: HashMap<(ObjRef, u32, u32, u64), (Arc<Pixmap>, Option<Arc<Vec<u8>>>)>,
    non_iso_roi: HashMap<(ObjRef, [u64; 6], u32, u32), (u32, u32, u32, u32)>,
    smask_cache: HashMap<(ObjRef, u32, u32, u64, [u64; 6]), Arc<ClipMask>>,
    glyph_masks: HashMap<GlyphMaskKey, Arc<CachedGlyphMask>>,
    glyph_masks_bytes: usize,
    glyph_stroke_paths: HashMap<GlyphStrokePathKey, (Arc<Path>, f32)>,
    /// Decoded images with the tick of their last use, evicted least recently used first.
    images: HashMap<ImageCacheKey, (Arc<CachedImage>, u64)>,
    images_bytes: usize,
    images_tick: u64,
    /// JPEGs being decoded ahead of their `Do` by [`Interpreter::prefetch_jpegs`] on a helper
    /// thread, keyed by image and reduced decode size, with the decoded bytes each will hold.
    jpeg_prefetch: HashMap<(ObjRef, Option<(u32, u32)>), (PendingJpeg, usize)>,
    jpeg_prefetch_bytes: usize,
    /// Filtered (non-DCT) image and soft-mask streams being decoded ahead of their `Do` by
    /// [`Interpreter::prefetch_jpegs`], with the decoded bytes each is expected to hold.
    stream_prefetch: HashMap<ObjRef, (PendingStream, usize)>,
    /// Fonts of the page being loaded on a helper thread by [`render_page_internal`]; whichever of
    /// it and `resolve_font_object` gets to a font first loads it.
    font_prefetch: HashMap<ObjRef, Arc<FontSlot>>,
    type3_fonts: HashMap<ObjRef, Arc<Type3Font>>,
    /// Decoded Type 3 glyph procedures, up to `TYPE3_PROC_BYTES` in total.
    type3_procs: HashMap<ObjRef, Arc<Vec<u8>>>,
    type3_procs_bytes: usize,
    /// Glyph procedures that only fill one path, parsed once (`None`: not of that form).
    type3_shapes: HashMap<ObjRef, Option<Arc<Type3Shape>>>,
    /// JPEG frame sizes read by [`Interpreter::jpeg_frame_dims`].
    jpeg_dims: HashMap<ObjRef, Option<(u32, u32)>>,
    oc_cache: HashMap<(u64, String), bool>,
    default_cs_scope: Option<u64>,
    default_cs: Option<Arc<[Option<ColorSpace>; 3]>>,
    /// Set while the default colour spaces themselves are being resolved (no substitution there).
    default_cs_loading: bool,
    glyph_pixels: u64,
    wide_stroke_draws: usize,
    wide_stroke_pixels: u64,
    icc_cache: HashMap<ObjRef, ColorSpace>,
    clip_bytes: usize,
    /// How many cached-form pixels the current CTM spends per device pixel (0 = 1).
    form_over: f64,
    /// Set while rendering the content of an oversampled group; its nested groups oversample too.
    in_oversampled_group: bool,
    form_pix_bytes: usize,
    /// Count of pattern paints whose cells span under 16 device pixels (fine detail detector).
    fine_patterns: u64,
}

pub(crate) struct DecodedSMask {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alpha: Vec<u8>,
    pub(crate) matte: Option<Vec<f64>>,
}

/// Cross-page persistent render caches owned by `Document` so multi-page scroll/jump
/// (`pergamino`, `infinito`) reuses decoded fonts, Form XObjects, and soft masks.
pub(crate) struct SessionRenderCache {
    pub(crate) font_cache: HashMap<ObjRef, Arc<LoadedFont>>,
    pub(crate) form_cache: RenderCache,
    pub(crate) smask_img_cache: HashMap<ObjRef, Arc<DecodedSMask>>,
    pub(crate) next_scope: u64,
}

impl Default for SessionRenderCache {
    fn default() -> Self {
        Self {
            font_cache: HashMap::new(),
            form_cache: RenderCache::default(),
            smask_img_cache: HashMap::new(),
            next_scope: 1,
        }
    }
}

/// Limits each texel of `pix` to the coverage of its column times that of its row. A texel whose
/// content already has partial coverage there (content that ends at the clip edge, or is smaller
/// than a texel) keeps it, instead of having its coverage counted twice.
fn fade_pixmap_border(pix: &mut Pixmap, col: impl Fn(u32) -> f64, row: impl Fn(u32) -> f64) {
    let (w, h) = (pix.width, pix.height);
    if w == 0 || h == 0 {
        return;
    }
    let cols: Vec<f64> = (0..w).map(col).collect();
    let partial_cols: Vec<u32> = (0..w).filter(|&x| cols[x as usize] < 1.0).collect();
    let mut limit = |x: u32, y: u32, f: f64| {
        let i = (y as usize * w as usize + x as usize) * 4;
        let a = pix.data[i + 3] as f64;
        let max_a = (f.clamp(0.0, 1.0) * 255.0).round();
        if a > max_a {
            let k = max_a / a;
            for c in &mut pix.data[i..i + 4] {
                *c = (*c as f64 * k).round() as u8;
            }
        }
    };
    for y in 0..h {
        let ry = row(y);
        if ry < 1.0 {
            for x in 0..w {
                limit(x, y, ry * cols[x as usize]);
            }
        } else {
            for &x in &partial_cols {
                limit(x, y, cols[x as usize]);
            }
        }
    }
}

/// Returns `true` if the content stream only uses `q`, `Q`, `cm`, `gs` and `Do`, i.e. it places
/// forms without painting anything itself.
fn content_only_places_forms(bytes: &[u8]) -> bool {
    let is_delim = |c: u8| c.is_ascii_whitespace() || b"()<>[]{}/%".contains(&c);
    let mut i = 0usize;
    let mut saw_do = false;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if c == b'/' {
            i += 1;
            while i < bytes.len() && !is_delim(bytes[i]) {
                i += 1;
            }
        } else if c.is_ascii_digit() || c == b'-' || c == b'+' || c == b'.' {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
        } else if c.is_ascii_alphabetic() {
            let s = i;
            while i < bytes.len() && !is_delim(bytes[i]) {
                i += 1;
            }
            match &bytes[s..i] {
                b"q" | b"Q" | b"cm" | b"gs" => {}
                b"Do" => saw_do = true,
                _ => return false,
            }
        } else {
            return false;
        }
    }
    saw_do
}

/// Returns `true` if every PDF `/Name` token in `bytes` is a built-in Device color space
/// (`/DeviceRGB`, `/DeviceGray`, `/DeviceCMYK`), guaranteeing the form does not depend on
/// caller `/Resources` (fonts, `ExtGState`, XObjects, patterns, shadings).
fn form_uses_only_builtin_names(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if b == b'%' {
            i += 1;
            while i < n && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            // Skip literal string
            i += 1;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'(' {
                    depth += 1;
                } else if bytes[i] == b')' {
                    depth -= 1;
                }
                i += 1;
            }
            continue;
        }
        if b == b'/' {
            let start = i + 1;
            let mut j = start;
            while j < n
                && !matches!(
                    bytes[j],
                    b' ' | b'\t' | b'\r' | b'\n' | b'\x0C' | 0
                        | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
                )
            {
                j += 1;
            }
            let name = &bytes[start..j];
            if !matches!(name, b"DeviceRGB" | b"DeviceGray" | b"DeviceCMYK") {
                return false;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    true
}

fn hash_f64_slice(vals: &[f64], seed: u64) -> u64 {
    let mut h = seed;
    for &v in vals {
        h ^= v.to_bits().wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = h.rotate_left(13).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    }
    h
}

#[derive(Clone)]
enum ActiveFont {
    Loaded(Arc<LoadedFont>),
    Type3 {
        dict: Arc<Dict>,
        resources: Arc<Dict>,
        obj: Option<ObjRef>,
    },
}

/// What [`Interpreter::draw_type3_text`] derives from a Type 3 font dictionary, kept per font
/// object so each `Tj` does not rebuild it.
struct Type3Font {
    font_mat: [f64; 6],
    /// The font's own /Resources and the stable scope they are cached under.
    own_res: Option<(Arc<Dict>, u64)>,
    char_procs: Dict,
    first_char: usize,
    widths: Vec<f64>,
    code_names: HashMap<u8, String>,
}

/// A Type 3 glyph procedure of the form `wx wy llx lly urx ury d1`, path construction, one fill:
/// ISO 32000 §9.6.5 — a `d1` glyph is a shape painted in the current fill colour, so its coverage
/// can be rasterised once per glyph matrix and reused like any other glyph mask.
struct Type3Shape {
    wx: f64,
    segs: Vec<Type3Seg>,
    rule: FillRule,
}

enum Type3Seg {
    Move(f64, f64),
    Line(f64, f64),
    Curve([f64; 6]),
    Close,
    Rect([f64; 4]),
}

impl Type3Shape {
    fn parse(data: &[u8]) -> Option<Self> {
        let mut nums: Vec<f64> = Vec::with_capacity(8);
        let mut segs = Vec::new();
        let mut wx = None;
        let mut rule = None;
        let mut cur = (0.0, 0.0);
        let mut start = (0.0, 0.0);
        let mut pos = 0;
        while pos < data.len() {
            pos = skip_whitespace(data, pos, data.len());
            if pos >= data.len() {
                break;
            }
            if data[pos] == b'%' {
                while pos < data.len() && data[pos] != b'\n' && data[pos] != b'\r' {
                    pos += 1;
                }
                continue;
            }
            let begin = pos;
            while pos < data.len() && !is_ws_or_delim(data[pos]) {
                pos += 1;
            }
            if pos == begin {
                return None;
            }
            let tok = &data[begin..pos];
            if matches!(tok[0], b'0'..=b'9' | b'+' | b'-' | b'.') {
                let v = crate::lexer::parse_pdf_number(tok)?;
                if !v.is_finite() || nums.len() >= 6 {
                    return None;
                }
                nums.push(v);
                continue;
            }
            if rule.is_some() || (wx.is_none() && tok != b"d1") {
                return None;
            }
            let n = &nums[..];
            match (tok, n.len()) {
                (b"d1", 6) if wx.is_none() => wx = Some(n[0]),
                (b"m", 2) => {
                    cur = (n[0], n[1]);
                    start = cur;
                    segs.push(Type3Seg::Move(n[0], n[1]));
                }
                (b"l", 2) => {
                    cur = (n[0], n[1]);
                    segs.push(Type3Seg::Line(n[0], n[1]));
                }
                (b"c", 6) => {
                    cur = (n[4], n[5]);
                    segs.push(Type3Seg::Curve([n[0], n[1], n[2], n[3], n[4], n[5]]));
                }
                (b"v", 4) => {
                    segs.push(Type3Seg::Curve([cur.0, cur.1, n[0], n[1], n[2], n[3]]));
                    cur = (n[2], n[3]);
                }
                (b"y", 4) => {
                    cur = (n[2], n[3]);
                    segs.push(Type3Seg::Curve([n[0], n[1], n[2], n[3], n[2], n[3]]));
                }
                (b"h", 0) => {
                    cur = start;
                    segs.push(Type3Seg::Close);
                }
                (b"re", 4) => {
                    cur = (n[0], n[1]);
                    start = cur;
                    segs.push(Type3Seg::Rect([n[0], n[1], n[2], n[3]]));
                }
                (b"f" | b"F", 0) => rule = Some(FillRule::NonZero),
                (b"f*", 0) => rule = Some(FillRule::EvenOdd),
                _ => return None,
            }
            nums.clear();
        }
        if !nums.is_empty() {
            return None;
        }
        let rule = match rule {
            Some(r) => r,
            None if segs.is_empty() => FillRule::NonZero,
            None => return None,
        };
        Some(Self { wx: wx?, segs, rule })
    }
}

/// A pattern selected with `scn`/`SCN`, captured where it was selected: ISO 32000 §8.7.3.1 —
/// the pattern is looked up in the resources of the stream executing `scn`, and its matrix maps
/// to that stream's default space, even when the colour is later inherited by a Form XObject.
struct PatternCtx {
    /// The `/Pattern` resource entry, or `None` when it was not found at selection time.
    obj: Option<PdfObject>,
    /// Pattern anchor relative to the current stream's `initial_ctm`
    /// (anchor = `anchor_rel` × `initial_ctm`).
    anchor_rel: [f64; 6],
}

impl PatternCtx {
    fn rebased(&self, old_initial: [f64; 6], new_initial: [f64; 6]) -> Option<Arc<Self>> {
        let inv = mat_invert(new_initial)?;
        Some(Arc::new(Self {
            obj: self.obj.clone(),
            anchor_rel: mat_mul(mat_mul(self.anchor_rel, old_initial), inv),
        }))
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: [f64; 6],
    clip: Option<Arc<ClipMask>>,
    smask: Option<Arc<ClipMask>>, // Per-pixel soft mask alpha (shared via Arc), replaces previous
    stroke_cs: ColorSpace,
    fill_cs: ColorSpace,
    stroke_color: Vec<f64>,
    fill_color: Vec<f64>,
    stroke_pattern: Option<String>,
    fill_pattern: Option<String>,
    stroke_pattern_ctx: Option<Arc<PatternCtx>>,
    fill_pattern_ctx: Option<Arc<PatternCtx>>,
    stroke_alpha: f32,
    fill_alpha: f32,
    blend_mode: BlendMode,
    stroke: StrokeStyle,
    active_font: Option<ActiveFont>,
    font_size: f64,
    char_space: f64,
    word_space: f64,
    horiz_scale: f64,
    leading: f64,
    text_render_mode: i64,
    text_knockout: bool,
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
            stroke_pattern_ctx: None,
            fill_pattern_ctx: None,
            stroke_alpha: 1.0,
            fill_alpha: 1.0,
            blend_mode: BlendMode::Normal,
            stroke: StrokeStyle::default(),
            active_font: None,
            font_size: 12.0,
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale: 100.0,
            leading: 0.0,
            text_render_mode: 0,
            text_knockout: true,
            text_rise: 0.0,
        }
    }
}

/// Resource scope of a page's own resources. Scope-keyed caches (default colour spaces, optional
/// content, decoded images, ...) persist across pages, so each page needs its own scope.
fn page_res_scope(page: &PageEntry) -> u64 {
    page.obj_ref.map_or(0, |r| {
        0x4000_0000_0000_0000 | (u64::from(r.num) << 16) | u64::from(r.gen)
    })
}

/// A font loaded by whichever of the page's font helper and the interpreter gets to it first.
/// Helpers (rayon workers) never wait on a slot, so a worker cannot block the jobs the
/// interpreting thread waits for; only the interpreting thread waits for a helper's load.
#[derive(Default)]
pub(crate) struct FontSlot {
    state: std::sync::Mutex<FontSlotState>,
    ready: std::sync::Condvar,
}

#[derive(Default)]
enum FontSlotState {
    #[default]
    Empty,
    Loading,
    Done(Arc<LoadedFont>),
}

/// Puts a slot claimed for loading back to `Empty` if the load unwinds.
struct FontSlotClaim<'a>(&'a FontSlot);

impl Drop for FontSlotClaim<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*st, FontSlotState::Loading) {
            *st = FontSlotState::Empty;
        }
        self.0.ready.notify_all();
    }
}

impl FontSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, FontSlotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn finish(&self, font: &Arc<LoadedFont>) {
        *self.lock() = FontSlotState::Done(Arc::clone(font));
    }

    /// Loads the font unless it is loaded or being loaded already; never waits.
    fn try_load(&self, load: impl FnOnce() -> Arc<LoadedFont>) {
        {
            let mut st = self.lock();
            if !matches!(*st, FontSlotState::Empty) {
                return;
            }
            *st = FontSlotState::Loading;
        }
        let claim = FontSlotClaim(self);
        let font = load();
        self.finish(&font);
        drop(claim);
    }

    /// The font, loading it here unless a helper already is (then waiting for it).
    fn get_or_load(&self, load: impl FnOnce() -> Arc<LoadedFont>) -> Arc<LoadedFont> {
        {
            let mut st = self.lock();
            loop {
                match &*st {
                    FontSlotState::Done(f) => return Arc::clone(f),
                    // A rayon worker must not wait (the loading worker may need it); it loads its own copy.
                    FontSlotState::Loading if rayon::current_thread_index().is_some() => {
                        drop(st);
                        return load();
                    }
                    FontSlotState::Loading => st = self.ready.wait(st).unwrap_or_else(|e| e.into_inner()),
                    FontSlotState::Empty => break,
                }
            }
            *st = FontSlotState::Loading;
        }
        let claim = FontSlotClaim(self);
        let font = load();
        self.finish(&font);
        drop(claim);
        font
    }

    fn get(&self) -> Option<Arc<LoadedFont>> {
        match &*self.lock() {
            FontSlotState::Done(f) => Some(Arc::clone(f)),
            _ => None,
        }
    }
}

/// Fonts (non-Type 3, by reference, not loaded yet) of the page's resources and of the forms it
/// names directly, to be loaded while the content stream is interpreted.
#[allow(clippy::type_complexity)]
fn page_fonts_to_prefetch(
    doc: &Document,
    resources: &Dict,
    loaded: &HashMap<ObjRef, Arc<LoadedFont>>,
) -> Vec<(ObjRef, Dict, Arc<FontSlot>)> {
    const MAX_FONTS: usize = 64;
    let mut out: Vec<(ObjRef, Dict, Arc<FontSlot>)> = Vec::new();
    let add_fonts = |res: &Dict, out: &mut Vec<_>| {
        let Some(fonts) = res.get("Font").and_then(|o| doc.resolve(o).ok()) else { return };
        let Some(fonts) = fonts.as_dict() else { return };
        for (_, v) in fonts.iter() {
            if out.len() >= MAX_FONTS {
                return;
            }
            let Some(r) = v.as_ref() else { continue };
            if loaded.contains_key(&r) || out.iter().any(|(o, _, _)| *o == r) {
                continue;
            }
            let Ok(PdfObject::Dict(d)) = doc.resolve(v) else { continue };
            if d.get("Subtype").and_then(|o| o.as_name()) == Some("Type3") {
                continue;
            }
            out.push((r, d, Arc::new(FontSlot::default())));
        }
    };
    add_fonts(resources, &mut out);
    if let Some(xobjects) = resources.get("XObject").and_then(|o| doc.resolve(o).ok()) {
        if let Some(xobjects) = xobjects.as_dict() {
            for (_, v) in xobjects.iter().take(64) {
                let Ok(PdfObject::Stream(stm)) = doc.resolve(v) else { continue };
                if stm.dict.get("Subtype").and_then(|o| o.as_name()) != Some("Form") {
                    continue;
                }
                if let Some(res) = stm.dict.get("Resources").and_then(|o| doc.resolve(o).ok()) {
                    if let Some(res) = res.as_dict() {
                        add_fonts(res, &mut out);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn render_page_internal(
    doc: &Document,
    page: &PageEntry,
    width: u32,
    height: u32,
    extra_rotate_deg: i32,
    session: &mut SessionRenderCache,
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

    let contents_sources = collect_page_content_streams(doc, &page.dict)?;
    // Keep resource-name-to-font mapping page-local so identical resource names (e.g. `/F1`)
    // on different pages never collide, while `session.font_cache` (keyed by ObjRef) persists.
    let mut named_font_cache: HashMap<u64, HashMap<String, ActiveFont>> = HashMap::new();
    let font_cache = &mut session.font_cache;
    let next_scope = &mut session.next_scope;
    let form_cache = &mut session.form_cache;
    // Pre-decoded JPEGs a previous page never drew would only hold memory.
    form_cache.jpeg_prefetch.clear();
    form_cache.stream_prefetch.clear();
    form_cache.jpeg_prefetch_bytes = 0;
    let smask_img_cache = &mut session.smask_img_cache;
    let fonts_ahead = if contents_sources.is_empty() {
        Vec::new()
    } else {
        page_fonts_to_prefetch(doc, &page.resources, font_cache)
    };
    form_cache.font_prefetch = fonts_ahead.iter().map(|(r, _, cell)| (*r, Arc::clone(cell))).collect();
    let stop_prefetch = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|scope| {
        if !fonts_ahead.is_empty() {
            let stop = &stop_prefetch;
            let jobs = &fonts_ahead;
            let spawned = std::thread::Builder::new().name("azahar-fonts".into()).spawn_scoped(scope, move || {
                use rayon::prelude::*;
                let fl = FontLoad { doc, limits: &doc.limits };
                jobs.par_iter().for_each(|(_, fdict, cell)| {
                    if !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        cell.try_load(|| Arc::new(fl.load_font_dict(fdict)));
                    }
                });
            });
            if spawned.is_err() {
                form_cache.font_prefetch.clear();
            }
        }
        if !contents_sources.is_empty() {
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
                pending_clip_fill: None,
                clip_fill_chain: None,
                clip_batch: Vec::new(),
                clip_batch_bbox: [0; 4],
                text_matrix: IDENTITY_MAT,
                text_line_matrix: IDENTITY_MAT,
                font_cache,
                named_font_cache: &mut named_font_cache,
                res_scope: page_res_scope(page),
                next_scope,
                form_cache,
                smask_img_cache,
                limits: &doc.limits,
                op_count: 0,
                form_op_count: 0,
                form_calls: 0,
                form_pixels: 0,
                smask_calls: 0,
                smask_depth: 0,
                glyph_draws: 0,
                text_steps: 0,
                image_pixels_decoded: 0,
                depth: 0,
                pattern_depth: 0,
                in_pattern_mean: false,
                in_compat: false,
                text_clip_path: Path::new(),
                text_fill_path: None,
                text_backdrop: None,
                ko_spare: None,
                text_ko_scan: None,
                text_width_table: None,
                oc_stack: Vec::new(),
                type3_d0_mode: false,
                type3_saw_d0: false,
                type3_wx: None,
                knockout: false,
                group_backdrop: None,
                group_alpha: None,
                group_shape: None,
                active_forms: Vec::new(),
                active_patterns: Vec::new(),
                active_type3: Vec::new(),
                text_collector: None,
                pending_text: Vec::new(),
                pending_text_clip: None,
                pending_text_ko: false,
                cov_layer: None,
                dot_layer: None,
            };
            let _ = interp.execute_page_contents(&contents_sources, &page.resources);
            interp.flush_cov_layer();
        }
        stop_prefetch.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    form_cache.font_prefetch.clear();
    for (r, _, cell) in fonts_ahead {
        if let Some(font) = cell.get() {
            font_cache.entry(r).or_insert(font);
        }
    }

    render_annotations(
        doc,
        page,
        base_ctm,
        &mut pixmap,
        font_cache,
        &mut named_font_cache,
        next_scope,
        form_cache,
        smask_img_cache,
    );
    Ok(pixmap)
}

/// Extract Unicode text and normalized `[0, 1]` bounding boxes from a PDF page without rasterizing.
pub(crate) fn extract_page_text_internal(
    doc: &Document,
    page: &PageEntry,
    session: &mut SessionRenderCache,
) -> Result<PageText> {
    let mut pixmap = Pixmap::new_transparent(1, 1)
        .ok_or(PdfError::LimitExceeded("pixmap allocation"))?;
    let vb = page.view_box();
    let vw = (vb[2] - vb[0]).abs().max(1e-6);
    let vh = (vb[3] - vb[1]).abs().max(1e-6);
    let (w_pt, h_pt) = page.size_pt();
    let total_rot = ((page.rotate % 360) + 360) % 360;
    let base_ctm = build_page_ctm(vb, vw, vh, w_pt, h_pt, total_rot);
    let contents_sources = collect_page_content_streams(doc, &page.dict)?;
    let mut named_font_cache: HashMap<u64, HashMap<String, ActiveFont>> = HashMap::new();
    let mut collector = TextCollector::new(w_pt, h_pt);

    if !contents_sources.is_empty() {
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
            pending_clip_fill: None,
            clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache: &mut session.font_cache,
            named_font_cache: &mut named_font_cache,
            res_scope: page_res_scope(page),
            next_scope: &mut session.next_scope,
            form_cache: &mut session.form_cache,
            smask_img_cache: &mut session.smask_img_cache,
            limits: &doc.limits,
            op_count: 0,
            form_op_count: 0,
            form_calls: 0,
            form_pixels: 0,
            smask_calls: 0,
            smask_depth: 0,
            glyph_draws: 0,
            text_steps: 0,
            image_pixels_decoded: 0,
            depth: 0,
            pattern_depth: 0,
            in_pattern_mean: false,
            in_compat: false,
            text_clip_path: Path::new(),
            text_fill_path: None,
            text_backdrop: None,
            ko_spare: None,
            text_ko_scan: None,
            text_width_table: None,
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            type3_wx: None,
            knockout: false,
            group_backdrop: None,
            group_alpha: None,
            group_shape: None,
            active_forms: Vec::new(),
            active_patterns: Vec::new(),
            active_type3: Vec::new(),
            text_collector: Some(&mut collector),
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
        };
        let _ = interp.execute_page_contents(&contents_sources, &page.resources);
    }

    Ok(collector.finish())
}

fn build_page_ctm(vb: [f64; 4], vw: f64, vh: f64, pw: f64, ph: f64, rot: i32) -> [f64; 6] {
    let t_origin = [1.0, 0.0, 0.0, 1.0, -vb[0], -vb[1]];
    let (r_mat, rw, rh) = match rot {
        90 => ([0.0, -1.0, 1.0, 0.0, 0.0, vw], vh, vw),
        180 => ([-1.0, 0.0, 0.0, -1.0, vw, vh], vw, vh),
        270 => ([0.0, 1.0, -1.0, 0.0, vh, 0.0], vh, vw),
        _ => (IDENTITY_MAT, vw, vh),
    };
    let mut sx = pw / rw.max(1e-6);
    let mut sy = ph / rh.max(1e-6);
    // Fitting a page into whole pixels rounds its shorter side; keep the page's aspect ratio
    // (one scale, set by the longer side) rather than stretch it by that rounding.
    let s = if pw >= ph { sx } else { sy };
    if sx != sy && (rw * s - pw).abs() <= 1.0 && (rh * s - ph).abs() <= 1.0 {
        sx = s;
        sy = s;
    }
    let scale_flip = [sx, 0.0, 0.0, -sy, 0.0, sy * rh];
    mat_mul(mat_mul(t_origin, r_mat), scale_flip)
}

fn collect_page_content_streams(
    doc: &Document,
    page_dict: &Dict,
) -> Result<Vec<(PdfStream, Option<ObjRef>)>> {
    let Some(contents) = page_dict.get("Contents") else {
        return Ok(Vec::new());
    };
    let resolved = doc.resolve(contents)?;
    match resolved {
        PdfObject::Stream(stm) => Ok(vec![(stm, contents.as_ref())]),
        PdfObject::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let r = item.as_ref();
                if let Ok(PdfObject::Stream(stm)) = doc.resolve(&item) {
                    out.push((stm, r));
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_annotations(
    doc: &Document,
    page: &PageEntry,
    base_ctm: [f64; 6],
    pixmap: &mut Pixmap,
    font_cache: &mut HashMap<ObjRef, Arc<LoadedFont>>,
    named_font_cache: &mut HashMap<u64, HashMap<String, ActiveFont>>,
    next_scope: &mut u64,
    form_cache: &mut RenderCache,
    smask_img_cache: &mut HashMap<ObjRef, Arc<DecodedSMask>>,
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
        let Some(raw_rect) = adict
            .get("Rect")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o))
        else {
            continue;
        };
        let rect = [
            raw_rect[0].min(raw_rect[2]),
            raw_rect[1].min(raw_rect[3]),
            raw_rect[0].max(raw_rect[2]),
            raw_rect[1].max(raw_rect[3]),
        ];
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
        let Ok(resolved_n) = doc.resolve(&n_obj) else {
            continue;
        };
        let (form_stm, form_ref) = match resolved_n {
            PdfObject::Stream(s) => (s, n_obj.as_ref()),
            PdfObject::Dict(ref sub) => {
                // Appearance subdictionary (e.g. checkboxes / widgets): look up /AS state.
                let Some(as_name) = adict.get("AS").and_then(|o| o.as_name()) else {
                    continue;
                };
                let Some(state_obj) = sub.get(as_name) else {
                    continue;
                };
                let Ok(PdfObject::Stream(s)) = doc.resolve(state_obj) else {
                    continue;
                };
                (s, state_obj.as_ref())
            }
            _ => continue,
        };
        // §8.11.3.3: an appearance (or its annotation) in a hidden optional content group is not drawn.
        if let Some(oc) = form_stm.dict.get("OC").or_else(|| adict.get("OC")) {
            if !doc.is_oc_visible(oc) {
                continue;
            }
        }
        let bbox = form_stm
            .dict
            .get("BBox")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o))
            .unwrap_or([0.0, 0.0, rect[2] - rect[0], rect[3] - rect[1]]);
        let form_mat = form_stm
            .dict
            .get("Matrix")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or(IDENTITY_MAT);
        let bc = [
            mat_transform_point(form_mat, bbox[0], bbox[1]),
            mat_transform_point(form_mat, bbox[2], bbox[1]),
            mat_transform_point(form_mat, bbox[2], bbox[3]),
            mat_transform_point(form_mat, bbox[0], bbox[3]),
        ];
        let tx0 = bc.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let ty0 = bc.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let tx1 = bc.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let ty1 = bc.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        let tbw = (tx1 - tx0).abs().max(1e-6);
        let tbh = (ty1 - ty0).abs().max(1e-6);
        let sx = (rect[2] - rect[0]) / tbw;
        let sy = (rect[3] - rect[1]) / tbh;
        let place_mat = [sx, 0.0, 0.0, sy, rect[0] - tx0 * sx, rect[1] - ty0 * sy];
        let ctm = mat_mul(mat_mul(form_mat, place_mat), base_ctm);
        let annot_alpha = adict
            .get("CA")
            .and_then(|o| o.as_f64())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32;
        if annot_alpha <= 0.0005 {
            continue;
        }
        let own_res = form_stm
            .dict
            .get("Resources")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned());
        let annot_scope = if own_res.is_some() {
            let s = *next_scope;
            *next_scope = next_scope.wrapping_add(1);
            s
        } else {
            page_res_scope(page)
        };
        let res = own_res.unwrap_or_else(|| page.resources.clone());
        let Ok(bytes) = doc.decode_stream(&form_stm, form_ref) else {
            continue;
        };

        let mut clip_path = Path::new();
        let _ = clip_path.rect(rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1], &doc.limits);
        let dev_rect_clip = clip_path.transform(base_ctm);
        let mut clip_mask = ClipMask::full(pixmap.width, pixmap.height);
        if let Some(ref mut cm) = clip_mask {
            cm.intersect_path(&dev_rect_clip, FillRule::NonZero);
            let mut bp = Path::new();
            let _ = bp.rect(bbox[0], bbox[1], bbox[2] - bbox[0], bbox[3] - bbox[1], &doc.limits);
            cm.intersect_path(&bp.transform(ctm), FillRule::NonZero);
        }

        // Per ISO 32000 §12.5.5, `/CA` on the annotation dict is already baked into `/AP /N`.
        // Only isolate `/AP /N` into a separate buffer if its `/Group` specifies `/I true`.
        let is_isolated_group = form_stm
            .dict
            .get("Group")
            .and_then(|o| doc.resolve(o).ok())
            .and_then(|g| g.dict_get("I").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        if is_isolated_group {
            if let Some(roi) = clip_mask.as_ref().and_then(|c| c.non_zero_bounds()) {
                let (rx0, ry0, rx1, ry1) = roi;
                if let Some(mut apix) = Pixmap::new_transparent(rx1 - rx0, ry1 - ry0) {
                    let shift = [1.0, 0.0, 0.0, 1.0, -(rx0 as f64), -(ry0 as f64)];
                    let sctm = mat_mul(ctm, shift);
                    let mut interp = Interpreter {
                        doc,
                        pixmap: &mut apix,
                        initial_ctm: sctm,
                        gstate: GraphicsState {
                            ctm: sctm,
                            ..Default::default()
                        },
                        gstate_stack: Vec::new(),
                        current_path: Path::new(),
                        pending_clip: None,
            pending_clip_fill: None,
            clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
                        text_matrix: IDENTITY_MAT,
                        text_line_matrix: IDENTITY_MAT,
                        font_cache,
                        named_font_cache,
                        res_scope: annot_scope,
                        next_scope,
                        form_cache,
                        smask_img_cache,
                        limits: &doc.limits,
                        op_count: 0,
                        form_op_count: 0,
                        form_calls: 0,
                        form_pixels: 0,
                        smask_calls: 0,
            smask_depth: 0,
                        glyph_draws: 0,
                        text_steps: 0,
                        image_pixels_decoded: 0,
                        depth: 1,
                        pattern_depth: 0,
            in_pattern_mean: false,
                        in_compat: false,
                        text_clip_path: Path::new(),
                        text_fill_path: None,
                        text_backdrop: None,
                        ko_spare: None,
                        text_ko_scan: None,
                        text_width_table: None,
                        oc_stack: Vec::new(),
                        type3_d0_mode: false,
                        type3_saw_d0: false,
            type3_wx: None,
                        knockout: false,
                        group_backdrop: None,
                        group_alpha: None,
                        group_shape: None,
                        active_forms: Vec::new(),
                        active_patterns: Vec::new(),
                        active_type3: Vec::new(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                    };
                    let _ = interp.execute_stream(&bytes, &res);
                    pixmap.composite_over_at(
                        &apix,
                        rx0,
                        ry0,
                        1.0,
                        BlendMode::Normal,
                        clip_mask.as_ref(),
                    );
                }
            }
            continue;
        }
        let _ = annot_alpha;

        let mut interp = Interpreter {
            doc,
            pixmap,
            initial_ctm: ctm,
            gstate: GraphicsState {
                ctm,
                clip: clip_mask.map(Arc::new),
                ..Default::default()
            },
            gstate_stack: Vec::new(),
            current_path: Path::new(),
            pending_clip: None,
            pending_clip_fill: None,
            clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache,
            named_font_cache,
            res_scope: annot_scope,
            next_scope,
            form_cache,
            smask_img_cache,
            limits: &doc.limits,
            op_count: 0,
            form_op_count: 0,
            form_calls: 0,
            form_pixels: 0,
            smask_calls: 0,
            smask_depth: 0,
            glyph_draws: 0,
            text_steps: 0,
            image_pixels_decoded: 0,
            depth: 1,
            pattern_depth: 0,
            in_pattern_mean: false,
            in_compat: false,
            text_clip_path: Path::new(),
            text_fill_path: None,
            text_backdrop: None,
            ko_spare: None,
            text_ko_scan: None,
            text_width_table: None,
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            type3_wx: None,
            knockout: false,
            group_backdrop: None,
            group_alpha: None,
            group_shape: None,
            active_forms: Vec::new(),
            active_patterns: Vec::new(),
            active_type3: Vec::new(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
        };
        let _ = interp.execute_stream(&bytes, &res);
    }
}

#[inline(never)]
fn spill_fast_nums(
    fast_nums: &[f64; 8],
    fast_int_mask: u8,
    fast_len: usize,
    operands: &mut Vec<PdfObject>,
) {
    for i in 0..fast_len {
        if (fast_int_mask & (1u8 << i)) != 0 {
            operands.push(PdfObject::Int(fast_nums[i] as i64));
        } else {
            operands.push(PdfObject::Real(fast_nums[i]));
        }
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
    pending_clip_fill: Option<[u8; 4]>,
    /// Colour of the last full-clip opaque fill, kept while nothing else paints and the clip
    /// (identified by its allocation; the `Weak` keeps the address from being reused) only
    /// shrinks: every sample still inside the clip holds that colour.
    clip_fill_chain: Option<([u8; 4], std::sync::Weak<ClipMask>)>,
    clip_batch: Vec<ClipBatchOp>,
    clip_batch_bbox: [usize; 4],
    text_matrix: [f64; 6],
    text_line_matrix: [f64; 6],
    font_cache: &'a mut HashMap<ObjRef, Arc<LoadedFont>>,
    named_font_cache: &'a mut HashMap<u64, HashMap<String, ActiveFont>>,
    res_scope: u64,
    next_scope: &'a mut u64,
    form_cache: &'a mut RenderCache,
    smask_img_cache: &'a mut HashMap<ObjRef, Arc<DecodedSMask>>,
    limits: &'a Limits,
    op_count: usize,
    form_op_count: usize,
    form_calls: usize,
    form_pixels: u64,
    smask_calls: usize,
    smask_depth: usize,
    glyph_draws: usize,
    text_steps: usize,
    image_pixels_decoded: u64,
    depth: usize,
    pattern_depth: usize,
    in_pattern_mean: bool,
    in_compat: bool,
    text_clip_path: Path,
    text_fill_path: Option<Path>,
    /// Backdrop under the glyphs of the current knockout text object (§9.3.8).
    text_backdrop: Option<Box<TextKnockout>>,
    /// The last text object's knockout state, kept so its glyph masks serve the next one.
    ko_spare: Option<Box<TextKnockout>>,
    /// Where the current text object starts in the content slice (its address, length and
    /// offset), until a glyph is about to paint and decides whether it needs `text_backdrop`.
    text_ko_scan: Option<(usize, usize, usize)>,
    /// Advance widths of the last simple font whose glyphs were too small to draw, by code
    /// (NaN until looked up).
    text_width_table: Option<(Arc<LoadedFont>, Box<[f64; 256]>)>,
    oc_stack: Vec<bool>,
    type3_d0_mode: bool,
    type3_saw_d0: bool,
    type3_wx: Option<f64>,
    knockout: bool,
    group_backdrop: Option<Arc<Pixmap>>,
    group_alpha: Option<Vec<u8>>,
    group_shape: Option<Vec<u8>>,
    active_forms: Vec<ObjRef>,
    active_patterns: Vec<ObjRef>,
    active_type3: Vec<String>,
    text_collector: Option<&'a mut TextCollector>,
    cov_layer: Option<Box<CoverageLayer>>,
    /// Union of consecutive tiny opaque marks of one colour, composited once (see `DotLayer`).
    dot_layer: Option<Box<DotLayer>>,
    /// Cached-glyph text paints not yet composited, kept across text operators so the masks
    /// and coverage of consecutive runs are prepared in parallel; all share `pending_text_clip`.
    pending_text: Vec<TextOp>,
    pending_text_clip: Option<Arc<ClipMask>>,
    /// `pending_text` holds glyphs of a knockout text object (their backdrop is saved at flush).
    pending_text_ko: bool,
}

/// Operators that cannot paint or read the page behind a pending coverage layer.
fn op_keeps_cov_layer(op: &str) -> bool {
    matches!(
        op,
        "m" | "l" | "c" | "v" | "y" | "h" | "re" | "w" | "J" | "j" | "M" | "d" | "ri" | "i" | "q" | "Q" | "cm"
            | "CS" | "cs" | "SC" | "SCN" | "sc" | "scn" | "G" | "g" | "RG" | "rg" | "K" | "k" | "W" | "W*"
            | "n" | "gs" | "BMC" | "BDC" | "EMC" | "MP" | "DP" | "BX" | "EX"
            // Painting operators decide in `paint_path`.
            | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*"
    )
}

/// Whether a `gs` may run before the `ET` closing the text object that starts at `data[pos..]`
/// (also when that can't be told cheaply: another `BT`, an inline image, or no `ET` within reach).
/// The value of four ASCII digits at `data[p..p + 4]`, if they are all digits.
#[inline(always)]
fn four_digits(data: &[u8], p: usize) -> Option<u64> {
    let b: [u8; 4] = data.get(p..p + 4)?.try_into().ok()?;
    let x = u32::from_le_bytes(b);
    // Every byte is 0x30..=0x39: high nibble 3, and the low nibble stays below 16 after adding 6.
    if x & 0xF0F0_F0F0 != 0x3030_3030 || x.wrapping_add(0x0606_0606) & 0xF0F0_F0F0 != 0x3030_3030 {
        return None;
    }
    let d = b.map(|c| u64::from(c - b'0'));
    Some(d[0] * 1000 + d[1] * 100 + d[2] * 10 + d[3])
}

/// The content-stream fast number at `data[pos..]` (a sign, digits and an optional fraction
/// of at most 15 significant digits, ended by whitespace, a delimiter or the data end):
/// `(value, is_integer, end)`. `None` leaves the token to the general lexer.
#[inline(always)]
fn parse_fast_number(data: &[u8], pos: usize) -> Option<(f64, bool, usize)> {
    let len = data.len();
    let b = *data.get(pos)?;
    let mut p = pos;
    let neg = if b == b'-' {
        p += 1;
        true
    } else {
        if b == b'+' {
            p += 1;
        }
        false
    };
    // At most 15 significant digits: the mantissa stays below 10^14 before each further
    // digit is appended.
    const MAX_BEFORE_DIGIT: u64 = 100_000_000_000_000;
    let mut mantissa: u64 = 0;
    let int_start = p;
    while mantissa < 10_000_000_000 {
        let Some(v) = four_digits(data, p) else { break };
        mantissa = mantissa * 10_000 + v;
        p += 4;
    }
    while p < len {
        let d = data[p].wrapping_sub(b'0');
        if d >= 10 {
            break;
        }
        if mantissa >= MAX_BEFORE_DIGIT {
            return None;
        }
        mantissa = mantissa * 10 + d as u64;
        p += 1;
    }
    let mut digits = p - int_start;
    let mut frac_digits: usize = 0;
    let has_dot = p < len && data[p] == b'.';
    if has_dot {
        p += 1;
        let frac_start = p;
        while mantissa < 10_000_000_000 {
            let Some(v) = four_digits(data, p) else { break };
            mantissa = mantissa * 10_000 + v;
            p += 4;
        }
        while p < len {
            let d = data[p].wrapping_sub(b'0');
            if d >= 10 {
                break;
            }
            if mantissa >= MAX_BEFORE_DIGIT {
                return None;
            }
            mantissa = mantissa * 10 + d as u64;
            p += 1;
        }
        frac_digits = p - frac_start;
        digits += frac_digits;
    }
    if (p < len && !is_ws_or_delim(data[p])) || digits == 0 || frac_digits >= POW10.len() {
        return None;
    }
    let f = if frac_digits == 0 { mantissa as f64 } else { (mantissa as f64) / POW10[frac_digits] };
    Some((if neg { -f } else { f }, !has_dot, p))
}

/// A number the helper lexer found in a streamed content stream, at stream offset `start`.
/// `next` is the offset (from `start`) of the first byte after it and the whitespace that
/// follows, when that is known within the bytes seen so far.
/// `op` is 0 for a lone number, or `b'm'` / `b'l'` when `val val2 op` was lexed as one path
/// operator (then `next` is past the operator).
#[derive(Clone, Copy)]
struct NumTok {
    start: u64,
    val: f64,
    val2: f64,
    next: u32,
    int: bool,
    op: u8,
}

/// Numbers of a huge streamed content stream, lexed ahead on a helper thread
/// (see `NumLexer`). It is only a cache: the interpreter uses an entry when its own next
/// token starts exactly at that offset, and `parse_fast_number` of the same bytes gives
/// the same value there; everything else is lexed as usual.
#[derive(Default)]
struct NumTape {
    q: std::collections::VecDeque<Vec<NumTok>>,
    idx: usize,
    /// Offset in the buffered content (counting every byte ever buffered) of `buf[0]`.
    base: u64,
    /// Buffered-content offset of the current stream's first byte.
    origin: u64,
    spent: Vec<Vec<NumTok>>,
}

impl NumTape {
    fn start_stream(&mut self, buffered: usize) {
        self.clear();
        self.origin = self.base + buffered as u64;
    }

    fn clear(&mut self) {
        self.spent.extend(self.q.drain(..));
        self.idx = 0;
    }

    /// The entry at stream offset `want`, skipping those before it (inside strings or
    /// tokens the interpreter read otherwise).
    #[inline(always)]
    fn take(&mut self, want: i64) -> Option<NumTok> {
        loop {
            let cur = self.q.front()?;
            let Some(t) = cur.get(self.idx) else {
                if let Some(v) = self.q.pop_front() {
                    self.spent.push(v);
                }
                self.idx = 0;
                continue;
            };
            let s = t.start as i64;
            if s < want {
                self.idx += 1;
                continue;
            }
            if s == want {
                self.idx += 1;
                return Some(*t);
            }
            return None;
        }
    }
}

const MAX_TAPE_TOKS: usize = 1 << 19;

/// Finds the numbers of a content stream fed in chunks (on a helper thread) for `NumTape`.
struct NumLexer {
    /// Unfinished tail of the previous chunk (from a token start), and its stream offset.
    carry: Vec<u8>,
    carry_at: u64,
    prev_sep: bool,
    work: Vec<u8>,
}

impl NumLexer {
    fn new() -> Self {
        NumLexer { carry: Vec::new(), carry_at: 0, prev_sep: true, work: Vec::new() }
    }

    /// `second op` after a number ending at `end` (the next token at `next`), for `op` `m`
    /// or `l`: `(second, op, offset after op and whitespace)`.
    #[inline(always)]
    fn path_op(work: &[u8], end: usize, next: usize, eof: bool) -> Option<(f64, u8, usize)> {
        let n = work.len();
        if next == end || next >= n {
            return None;
        }
        let (val2, _, end2) = parse_fast_number(work, next)?;
        let at = crate::lexer::skip_whitespace(work, end2, n);
        if at == end2 || at >= n {
            return None;
        }
        let op = work[at];
        if !matches!(op, b'm' | b'l') {
            return None;
        }
        match work.get(at + 1) {
            Some(&c) if is_ws_or_delim(c) => {}
            None if eof => {}
            _ => return None,
        }
        let after = crate::lexer::skip_whitespace(work, at + 1, n);
        Some((val2, op, if after == n { at + 1 } else { after }))
    }

    fn feed(&mut self, chunk: &[u8], eof: bool, out: &mut Vec<NumTok>) {
        let mut work = std::mem::take(&mut self.work);
        work.clear();
        work.extend_from_slice(&self.carry);
        work.extend_from_slice(chunk);
        let at = self.carry_at;
        let n = work.len();
        let mut prev_sep = self.prev_sep;
        let mut i = 0usize;
        let mut cut = n;
        while i < n {
            if out.len() >= MAX_TAPE_TOKS {
                // Only a cache: the rest of this chunk is lexed by the interpreter.
                cut = n;
                prev_sep = false;
                break;
            }
            let b = work[i];
            if prev_sep && (b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'+')) {
                if let Some((val, int, end)) = parse_fast_number(&work, i) {
                    if end == n && !eof {
                        cut = i;
                        break;
                    }
                    let next = crate::lexer::skip_whitespace(&work, end, n);
                    if let Some((val2, op, op_next)) = Self::path_op(&work, end, next, eof) {
                        out.push(NumTok { start: at + i as u64, val, val2, next: (op_next - i) as u32, int, op });
                        i = op_next;
                        prev_sep = true;
                        continue;
                    }
                    let next = if next == n { end } else { next };
                    out.push(NumTok { start: at + i as u64, val, val2: 0.0, next: (next - i) as u32, int, op: 0 });
                    i = end;
                    prev_sep = false;
                    continue;
                }
                // Not a fast number (here): skip the token, unless it may still grow.
                let te = work[i..].iter().position(|&c| is_ws_or_delim(c)).map_or(n, |k| i + k);
                if te == n && !eof {
                    cut = i;
                    break;
                }
                i = te;
                prev_sep = false;
                continue;
            }
            prev_sep = is_ws_or_delim(b);
            i += 1;
        }
        // A token longer than this can't be a fast number: drop it rather than carry it.
        if cut < n && n - cut > 4096 {
            cut = n;
            prev_sep = false;
        }
        self.carry.clear();
        self.carry.extend_from_slice(&work[cut..]);
        self.carry_at = at + cut as u64;
        self.prev_sep = prev_sep;
        self.work = work;
    }
}

fn text_object_may_set_gstate(data: &[u8], mut pos: usize) -> bool {
    let end = data.len().min(pos.saturating_add(1 << 20));
    while pos < end {
        match data[pos] {
            b'(' => {
                let mut depth = 0usize;
                while pos < end {
                    match data[pos] {
                        b'\\' => pos += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    pos += 1;
                }
                pos += 1;
            }
            b'<' if data.get(pos + 1) != Some(&b'<') => {
                while pos < end && data[pos] != b'>' {
                    pos += 1;
                }
                pos += 1;
            }
            b'%' => {
                while pos < end && data[pos] != b'\n' && data[pos] != b'\r' {
                    pos += 1;
                }
            }
            c if !is_ws_or_delim(c) => {
                let start = pos;
                while pos < end && !is_ws_or_delim(data[pos]) {
                    pos += 1;
                }
                match &data[start..pos] {
                    b"ET" => return false,
                    b"gs" | b"BT" | b"BI" => return true,
                    _ => {}
                }
            }
            _ => pos += 1,
        }
    }
    true
}

fn save_mask_backdrop(ko: Option<&mut TextKnockout>, pix: &Pixmap, mask: &CachedGlyphMask, fx: f64, fy: f64) {
    if let Some(t) = ko {
        let x0 = fx + f64::from(mask.ox);
        let y0 = fy + f64::from(mask.oy);
        t.tiles_mut().save(pix, [x0, y0, x0 + f64::from(mask.w), y0 + f64::from(mask.h)]);
    }
}

/// Font loading needs only the document, so fonts can also be loaded off the interpreting thread.
#[derive(Clone, Copy)]
struct FontLoad<'a> {
    doc: &'a Document,
    limits: &'a Limits,
}

impl<'a> FontLoad<'a> {
    fn load_simple_font(&self, fdict: &Dict, base_font: &str) -> LoadedFont {
        let mut loaded = None;
        let mut is_symbolic = false;
        let mut missing_width: Option<f64> = None;
        if let Some(desc_obj) = fdict.get("FontDescriptor") {
            if let Ok(desc) = self.doc.resolve(desc_obj) {
                if let Some(ddict) = desc.as_dict() {
                    let flags = ddict.get("Flags").and_then(|o| o.as_int()).unwrap_or(0);
                    is_symbolic = (flags & 4) != 0;
                    missing_width = ddict.get("MissingWidth").and_then(|o| o.as_f64());
                    if let Some(ff2) = ddict.get("FontFile2") {
                        let ff_ref = ff2.as_ref();
                        if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff2) {
                            if let Ok(data) =
                                self.doc
                                    .decode_stream_with_limit(&stm, ff_ref, 64 * 1024 * 1024)
                            {
                                let data = crate::font::sanitize_ttf(data);
                                if ttf_parser::Face::parse(&data, 0).is_ok() {
                                    loaded = Some(LoadedFont::from_embedded(data));
                                }
                            }
                        }
                    }
                    if loaded.is_none() {
                        if let Some(ff3) = ddict.get("FontFile3") {
                            let ff_ref = ff3.as_ref();
                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff3) {
                                if let Ok(data) = self.doc.decode_stream_with_limit(
                                    &stm,
                                    ff_ref,
                                    64 * 1024 * 1024,
                                ) {
                                    let mut f = LoadedFont::default();
                                    if let Some(cff) = crate::type1_cff::parse_cff(&data, self.limits) {
                                        f.cff_or_t1 = Some(Arc::new(cff));
                                        f.is_embedded = true;
                                        loaded = Some(f);
                                    } else if ttf_parser::Face::parse(&data, 0).is_ok() {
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
                                if let Ok(data) = self.doc.decode_stream_with_limit(
                                    &stm,
                                    ff_ref,
                                    64 * 1024 * 1024,
                                ) {
                                    let parsed = if data.starts_with(&[1, 0]) {
                                        crate::type1_cff::parse_cff(&data, self.limits)
                                            .or_else(|| crate::type1_cff::parse_type1(&data, len1, len2, self.limits))
                                    } else {
                                        crate::type1_cff::parse_type1(&data, len1, len2, self.limits)
                                    };
                                    if let Some(t1) = parsed {
                                        let mut f = LoadedFont::default();
                                        f.cff_or_t1 = Some(Arc::new(t1));
                                        f.is_embedded = true;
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
        font.is_symbolic = is_symbolic;
        font.has_explicit_encoding = fdict.get("Encoding").is_some();
        let lower_base = base_font.to_ascii_lowercase();
        let is_dingbats = lower_base.contains("zapfdingbat") || lower_base.contains("dingbat");
        let symbol = (!font.is_embedded && lower_base == "symbol")
            .then_some(pdf_standard_fonts::StandardFont::Symbol);

        // Determine base encoding name from /Encoding (or /BaseEncoding in an Encoding dict).
        let enc_resolved = fdict.get("Encoding").and_then(|o| self.doc.resolve(o).ok());
        let base_enc_name = match enc_resolved.as_ref() {
            Some(PdfObject::Name(n)) => Some(n.as_str()),
            Some(PdfObject::Dict(d)) => d.get("BaseEncoding").and_then(|o| o.as_name()),
            _ => None,
        }
        .or_else(|| {
            (!font.is_embedded
                && !is_symbolic
                && fdict.get("Subtype").and_then(|o| o.as_name()) == Some("TrueType"))
            .then_some("StandardEncoding")
        });

        // 1. Seed base encoding names & Unicode chars.
        if is_dingbats {
            for b in 0..=255u8 {
                if let Some(n) = zapf_dingbats_name(b) {
                    font.code_names.insert(b, n.to_string());
                }
                if let Some(ch) = zapf_dingbats_decode(b) {
                    font.code_to_char[b as usize] = Some(ch);
                }
            }
        } else {
            match base_enc_name {
                Some("WinAnsiEncoding") => {
                    for b in 0..=255u8 {
                        font.code_to_char[b as usize] = Some(win_ansi_decode(b));
                        if let Some(n) = win_ansi_name(b) {
                            font.code_names.insert(b, n.to_string());
                        }
                    }
                }
                Some("MacRomanEncoding") => {
                    for b in 0..=255u8 {
                        let ch = mac_roman_decode(b);
                        font.code_to_char[b as usize] = Some(ch);
                        if b == 0xCA {
                            font.code_names.insert(b, "space".to_string());
                        } else if b < 0x80 {
                            if let Some(n) = standard_encoding_name(b) {
                                font.code_names.insert(b, n.to_string());
                            }
                        } else if let Some(n) = win_ansi_name(b) {
                            let _ = n;
                        }
                    }
                }
                Some("StandardEncoding") => {
                    for b in 0..=255u8 {
                        if let Some(n) = standard_encoding_name(b) {
                            font.code_names.insert(b, n.to_string());
                            if let Some(ch) = glyph_name_to_char(n) {
                                font.code_to_char[b as usize] = Some(ch);
                            }
                        }
                    }
                }
                _ => {
                    if let Some(face) = symbol {
                        if let Some(table) = face.encoding_table() {
                            for &(b, name) in table {
                                font.code_names.insert(b, name.to_owned());
                                font.code_to_char[b as usize] = face.glyph_name_to_char(name);
                            }
                        }
                    } else if let Some(ref cff) = font.cff_or_t1 {
                        for (&b, name) in &cff.builtin_encoding {
                            font.code_names.insert(b, name.clone());
                            if let Some(ch) = glyph_name_to_char(name) {
                                font.code_to_char[b as usize] = Some(ch);
                            }
                        }
                    }
                }
            }
        }

        // 2. Apply /Differences from /Encoding dict (updating both code_names and code_to_char).
        if let Some(enc) = enc_resolved {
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
                                    font.code_to_char[cur as usize] = symbol
                                        .and_then(|face| face.glyph_name_to_char(n))
                                        .or_else(|| glyph_name_to_char(n));
                                    cur += 1;
                                }
                            }
                            _ => {}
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
                // ISO 32000 Table 122: when /Widths is provided, codes outside
                // [FirstChar, LastChar] use /MissingWidth (default 0).
                font.default_width = missing_width.unwrap_or(0.0);
                let mut ref_cache: HashMap<ObjRef, Option<f64>> = HashMap::new();
                for (i, w) in widths.iter().enumerate() {
                    let val = if let Some(v) = w.as_f64() {
                        Some(v)
                    } else if let Some(r) = w.as_ref() {
                        *ref_cache.entry(r).or_insert_with(|| {
                            self.doc.resolve(w).ok().and_then(|o| o.as_f64())
                        })
                    } else {
                        None
                    };
                    if let Some(val) = val {
                        font.widths.insert(first_char.saturating_add(i as u16), val);
                    }
                }
            }
        } else if let Some(mw) = missing_width {
            font.default_width = mw;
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
        let mut vertical_widths = Vec::new();
        let mut is_shift_jis = false;
        let mut is_euc_jp = false;
        let mut is_gbk_euc = false;
        let mut is_adobe_uni_cmap = false;
        let mut has_named_cmap = false;
        let mut is_japan1_ordering = false;
        let mut cjk_ordering: Option<Vec<u8>> = None;
        let mut embedded_cmap = None;
        let mut predefined_cmap = None;
        if let Some(enc_obj) = fdict.get("Encoding") {
            match self.doc.resolve(enc_obj) {
                Ok(PdfObject::Name(n)) => {
                    has_named_cmap = true;
                    if !matches!(n.as_str(), "Identity-H" | "Identity-V") {
                        predefined_cmap = crate::font::predefined_cjk_cmap(&n);
                    }
                    is_vert = predefined_cmap.as_ref().and_then(|cmap| cmap.vertical)
                        .unwrap_or_else(|| n.ends_with("-V"));
                    if n.contains("RKSJ") {
                        is_shift_jis = true;
                    }
                    if n == "EUC-H" || n == "EUC-V" {
                        is_euc_jp = true;
                    }
                    if n.starts_with("GBK-EUC")
                        || n.starts_with("GBKp-EUC")
                        || n.starts_with("GB-EUC")
                        || n.starts_with("GBpc-EUC")
                    {
                        is_gbk_euc = true;
                    }
                    if n.starts_with("UniJIS-")
                        || n.starts_with("UniKS-")
                        || n.starts_with("UniGB-")
                        || n.starts_with("UniCNS-")
                    {
                        is_adobe_uni_cmap = true;
                    }
                }
                Ok(PdfObject::Stream(_)) => {
                    embedded_cmap = load_cid_cmap(self.doc, enc_obj);
                    is_vert = embedded_cmap.as_ref().and_then(|cm| cm.vertical).unwrap_or(false);
                }
                _ => {}
            }
        }

        if let Some(desc_arr_obj) = fdict.get("DescendantFonts") {
            if let Ok(PdfObject::Array(arr)) = self.doc.resolve(desc_arr_obj) {
                if let Some(first) = arr.first() {
                    if let Ok(sub) = self.doc.resolve(first) {
                        if let Some(sdict) = sub.as_dict() {
                            if let Some(csi_obj) = sdict.get("CIDSystemInfo") {
                                if let Ok(csi) = self.doc.resolve(csi_obj) {
                                    if let Some(ord) = csi
                                        .dict_get("Ordering")
                                        .and_then(|o| self.doc.resolve(o).ok())
                                        .and_then(|o| o.as_bytes().map(|b| b.to_vec()))
                                    {
                                        if ord == b"Japan1" {
                                            is_japan1_ordering = true;
                                        }
                                        cjk_ordering = Some(ord);
                                    }
                                }
                            }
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
                            if is_vert {
                                if let Some(w2) = sdict.get("W2") {
                                    vertical_widths = parse_vertical_widths(self.doc, w2);
                                }
                            }
                            let mut cid_widths = HashMap::new();
                            if let Some(w_obj) = sdict.get("W") {
                                if let Ok(PdfObject::Array(w_arr)) = self.doc.resolve(w_obj) {
                                    let mut ref_cache: HashMap<ObjRef, Option<f64>> = HashMap::new();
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
                                                let wf = if let Some(f) = v.as_f64() {
                                                    Some(f)
                                                } else if let Some(r) = v.as_ref() {
                                                    *ref_cache.entry(r).or_insert_with(|| {
                                                        self.doc.resolve(v).ok().and_then(|o| o.as_f64())
                                                    })
                                                } else {
                                                    None
                                                };
                                                if let Some(wf) = wf {
                                                    let cid = (c_first + k as i64).clamp(0, u16::MAX as i64) as u16;
                                                    cid_widths.insert(cid, wf);
                                                }
                                            }
                                            idx += 2;
                                        } else if idx + 2 < w_arr.len() {
                                            let c_last = w_arr[idx + 1].as_int().or_else(|| {
                                                self.doc.resolve(&w_arr[idx + 1]).ok().and_then(|r| r.as_int())
                                            });
                                            let wf = if let Some(f) = w_arr[idx + 2].as_f64() {
                                                Some(f)
                                            } else if let Some(r) = w_arr[idx + 2].as_ref() {
                                                *ref_cache.entry(r).or_insert_with(|| {
                                                    self.doc.resolve(&w_arr[idx + 2]).ok().and_then(|o| o.as_f64())
                                                })
                                            } else {
                                                None
                                            };
                                            if let (Some(c_last), Some(wf)) = (c_last, wf) {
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
                            let cid_to_gid_map = sdict.get("CIDToGIDMap").and_then(|o| {
                                let r = o.as_ref();
                                if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(o) {
                                    if let Ok(bytes) = self.doc.decode_stream(&stm, r) {
                                        let mut table = Vec::with_capacity(bytes.len() / 2);
                                        for ch in bytes.chunks_exact(2) {
                                            table.push(u16::from_be_bytes([ch[0], ch[1]]));
                                        }
                                        return Some(table);
                                    }
                                }
                                None
                            });
                            font.cid_to_gid = cid_to_gid_map.clone();
                            if let Some(desc_obj) = sdict.get("FontDescriptor") {
                                if let Ok(desc) = self.doc.resolve(desc_obj) {
                                    if let Some(ddict) = desc.as_dict() {
                                        if let Some(ff2) = ddict.get("FontFile2") {
                                            let ff_ref = ff2.as_ref();
                                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff2)
                                            {
                                                if let Ok(data) =
                                                    self.doc.decode_stream_with_limit(
                                                        &stm,
                                                        ff_ref,
                                                        64 * 1024 * 1024,
                                                    )
                                                {
                                                    let data = crate::font::sanitize_ttf(data);
                                                    if ttf_parser::Face::parse(&data, 0).is_ok() {
                                                        let mut emb = LoadedFont::from_embedded(data);
                                                        emb.is_cid = true;
                                                        emb.default_width = dw;
                                                        emb.dw2 = dw2;
                                                        emb.widths = cid_widths.clone();
                                                        emb.cid_to_gid = cid_to_gid_map.clone();
                                                        font = emb;
                                                    }
                                                }
                                            }
                                        } else if let Some(ff3) = ddict.get("FontFile3") {
                                            let ff_ref = ff3.as_ref();
                                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff3)
                                            {
                                                if let Ok(data) =
                                                    self.doc.decode_stream_with_limit(
                                                        &stm,
                                                        ff_ref,
                                                        64 * 1024 * 1024,
                                                    )
                                                {
                                                    let cff = if data.starts_with(b"OTTO") {
                                                        ttf_parser::RawFace::parse(&data, 0)
                                                            .ok()
                                                            .and_then(|face| face.table(ttf_parser::Tag::from_bytes(b"CFF ")))
                                                            .and_then(|table| crate::type1_cff::parse_cff(table, self.limits))
                                                            .filter(|font| font.is_cid)
                                                    } else {
                                                        crate::type1_cff::parse_cff(&data, self.limits)
                                                    };
                                                    if let Some(cff) = cff {
                                                        let mut emb = LoadedFont::default();
                                                        emb.cff_or_t1 = Some(Arc::new(cff));
                                                        emb.is_embedded = true;
                                                        emb.is_cid = true;
                                                        emb.default_width = dw;
                                                        emb.dw2 = dw2;
                                                        emb.widths = cid_widths.clone();
                                                        emb.cid_to_gid = cid_to_gid_map.clone();
                                                        font = emb;
                                                    } else if ttf_parser::Face::parse(&data, 0).is_ok() {
                                                        let mut emb =
                                                            LoadedFont::from_embedded(data);
                                                        emb.is_cid = true;
                                                        emb.default_width = dw;
                                                        emb.dw2 = dw2;
                                                        emb.widths = cid_widths.clone();
                                                        emb.cid_to_gid = cid_to_gid_map.clone();
                                                        font = emb;
                                                    }
                                                }
                                            }
                                        } else if let Some(ff1) = ddict.get("FontFile") {
                                            let ff_ref = ff1.as_ref();
                                            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(ff1)
                                            {
                                                let len1 = stm.dict.get("Length1").and_then(|o| o.as_int()).unwrap_or(0).max(0) as usize;
                                                let len2 = stm.dict.get("Length2").and_then(|o| o.as_int()).unwrap_or(0).max(0) as usize;
                                                if let Ok(data) =
                                                    self.doc.decode_stream_with_limit(
                                                        &stm,
                                                        ff_ref,
                                                        64 * 1024 * 1024,
                                                    )
                                                {
                                                    let parsed = if data.starts_with(&[1, 0]) {
                                                        crate::type1_cff::parse_cff(&data, self.limits)
                                                            .or_else(|| {
                                                                crate::type1_cff::parse_type1(
                                                                    &data,
                                                                    len1,
                                                                    len2,
                                                                    self.limits,
                                                                )
                                                            })
                                                    } else {
                                                        crate::type1_cff::parse_type1(
                                                            &data,
                                                            len1,
                                                            len2,
                                                            self.limits,
                                                        )
                                                    };
                                                    if let Some(t1) = parsed {
                                                        let mut emb = LoadedFont::default();
                                                        emb.cff_or_t1 = Some(Arc::new(t1));
                                                        emb.is_embedded = true;
                                                        emb.is_cid = true;
                                                        emb.default_width = dw;
                                                        emb.dw2 = dw2;
                                                        emb.widths = cid_widths.clone();
                                                        emb.cid_to_gid = cid_to_gid_map.clone();
                                                        font = emb;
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
        if !font.is_embedded {
            if let Some(ref ord) = cjk_ordering {
                if let Some(mut cjk) = LoadedFont::from_cjk_ordering(ord, base_font) {
                    cjk.default_width = font.default_width;
                    cjk.dw2 = font.dw2;
                    cjk.widths = font.widths;
                    cjk.cid_to_gid = font.cid_to_gid;
                    cjk.to_unicode = font.to_unicode;
                    font = cjk;
                }
            }
        }
        font.is_vertical = is_vert;
        font.vertical_widths = vertical_widths;
        font.is_shift_jis = is_shift_jis;
        font.is_euc_jp = is_euc_jp;
        font.is_gbk_euc = is_gbk_euc;
        font.is_adobe_uni_cmap = is_adobe_uni_cmap;
        font.is_adobe_japan1_cid = !font.is_embedded
            && is_japan1_ordering
            && !is_adobe_uni_cmap
            && (has_named_cmap || embedded_cmap.is_some());
        if let Some(cm) = embedded_cmap.or(predefined_cmap) {
            font.has_embedded_cmap = true;
            font.code_byte_lens = cm.code_byte_lens;
            font.cid_cmap = cm.cid_ranges;
            font.cid_notdef = cm.notdef_ranges;
        } else if is_shift_jis {
            // Predefined Adobe-Japan1 Shift-JIS codespace ranges (90ms-RKSJ-H/V).
            font.code_byte_lens = vec![
                (0x00, 0x7F, 1),
                (0xA1, 0xDF, 1),
                (0x8140, 0x9FFC, 2),
                (0xE040, 0xFCFC, 2),
            ];
        }
        font
    }

    /// The `LoadedFont` for a non-Type3 font dictionary, with its /ToUnicode map.
    fn load_font_dict(&self, fdict: &Dict) -> LoadedFont {
        let subtype = fdict.get("Subtype").and_then(|o| o.as_name()).unwrap_or("");
        let base_font = fdict.get("BaseFont").and_then(|o| o.as_name()).unwrap_or("Helvetica");
        let mut loaded = if subtype == "Type0" {
            self.load_type0_font(fdict)
        } else {
            self.load_simple_font(fdict, base_font)
        };
        if let Some(tu) = fdict.get("ToUnicode") {
            let tu_ref = tu.as_ref();
            if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(tu) {
                if let Ok(bytes) = self.doc.decode_stream(&stm, tu_ref) {
                    loaded.to_unicode = parse_tounicode_cmap(&bytes);
                }
            }
        }
        loaded
    }
}

impl<'a> Interpreter<'a> {
    fn is_hidden(&self) -> bool {
        self.oc_stack.iter().any(|&v| !v)
    }

    /// Colour space selected by `g`/`rg`/`k` (kind 0/1/2): `/DefaultGray`, `/DefaultRGB` or
    /// `/DefaultCMYK` from the current resources replace the device space (ISO 32000 §8.6.5.6).
    fn device_cs(&mut self, kind: usize, resources: &Dict) -> ColorSpace {
        if self.form_cache.default_cs_scope != Some(self.res_scope) {
            let loaded = self.load_default_cs(resources);
            self.form_cache.default_cs = loaded;
            self.form_cache.default_cs_scope = Some(self.res_scope);
        }
        if let Some(d) = &self.form_cache.default_cs {
            if let Some(cs) = &d[kind] {
                return cs.clone();
            }
        }
        match kind {
            0 => ColorSpace::DeviceGray,
            1 => ColorSpace::DeviceRGB,
            _ => ColorSpace::DeviceCMYK,
        }
    }

    fn load_default_cs(&mut self, resources: &Dict) -> Option<Arc<[Option<ColorSpace>; 3]>> {
        let csd = resources
            .get("ColorSpace")
            .and_then(|o| self.doc.resolve(o).ok())?;
        let d = csd.as_dict()?;
        let mut out: [Option<ColorSpace>; 3] = [None, None, None];
        let mut any = false;
        let was_loading = std::mem::replace(&mut self.form_cache.default_cs_loading, true);
        for (i, k) in ["DefaultGray", "DefaultRGB", "DefaultCMYK"].iter().enumerate() {
            if let Some(o) = d.get(*k) {
                out[i] = Some(self.resolve_colorspace(o, resources, 0));
                any = true;
            }
        }
        self.form_cache.default_cs_loading = was_loading;
        any.then(|| Arc::new(out))
    }

    /// Base of an `/Indexed` space or alternate of `/Separation` / `/DeviceN`: a device space
    /// there is also replaced by its default colour space (ISO 32000 §8.6.5.6).
    fn resolve_base_colorspace(&mut self, obj: &PdfObject, resources: &Dict, depth: usize) -> ColorSpace {
        if !self.form_cache.default_cs_loading {
            let kind = match self.doc.resolve(obj).ok().as_ref().and_then(|o| o.as_name()) {
                Some("DeviceGray" | "G") => Some(0),
                Some("DeviceRGB" | "RGB") => Some(1),
                Some("DeviceCMYK" | "CMYK") => Some(2),
                _ => None,
            };
            if let Some(kind) = kind {
                return self.device_cs(kind, resources);
            }
        }
        self.resolve_colorspace(obj, resources, depth)
    }

    fn clip_only(&mut self) -> Option<Arc<ClipMask>> {
        if !self.clip_batch.is_empty() {
            self.flush_clip_batch(false);
        }
        self.gstate.clip.as_ref().map(Arc::clone)
    }

    /// Resolve an Image XObject or inline image `/ColorSpace` entry, applying
    /// `/DefaultGray`, `/DefaultRGB`, and `/DefaultCMYK` per ISO 32000-1 §8.6.5.6.
    /// Scope that an image decode depends on. Decoded samples only vary with the resources when
    /// `/Default*` colour spaces are in effect or the colour space names a resource, so other
    /// images share one cache entry across pages and forms.
    fn image_cache_scope(&mut self, cs: Option<&PdfObject>, resources: &Dict) -> u64 {
        if self.form_cache.default_cs_scope != Some(self.res_scope) {
            let loaded = self.load_default_cs(resources);
            self.form_cache.default_cs = loaded;
            self.form_cache.default_cs_scope = Some(self.res_scope);
        }
        if self.form_cache.default_cs.is_some()
            || cs.is_some_and(|o| self.colorspace_names_resource(o, 0))
        {
            self.res_scope
        } else {
            0
        }
    }

    fn colorspace_names_resource(&self, obj: &PdfObject, depth: usize) -> bool {
        if depth > 4 {
            return true;
        }
        let Ok(resolved) = self.doc.resolve(obj) else {
            return false;
        };
        if let Some(name) = resolved.as_name() {
            return !matches!(
                name,
                "DeviceGray" | "G" | "DeviceRGB" | "RGB" | "DeviceCMYK" | "CMYK" | "Pattern"
            );
        }
        let Some(arr) = resolved.as_array() else {
            return false;
        };
        match arr.first().and_then(|o| o.as_name()) {
            Some("Indexed" | "I") => arr.get(1).is_some_and(|b| self.colorspace_names_resource(b, depth + 1)),
            Some("Separation" | "DeviceN") => {
                arr.get(2).is_some_and(|b| self.colorspace_names_resource(b, depth + 1))
            }
            Some("ICCBased" | "CalGray" | "CalRGB" | "Lab") => false,
            _ => true,
        }
    }

    /// Frame size from the header of a bare DCT image stream, remembered per object.
    fn jpeg_frame_dims(&mut self, stm: &PdfStream, obj_ref: Option<ObjRef>) -> Option<(u32, u32)> {
        if let Some(dims) = obj_ref.and_then(|r| self.form_cache.jpeg_dims.get(&r)) {
            return *dims;
        }
        let dims = self
            .doc
            .raw_stream_prefix(stm, 64 * 1024)
            .and_then(|b| crate::filter::jpeg_frame_size(&b))
            .filter(|&(fw, fh, _)| fw > 0 && fh > 0)
            .map(|(fw, fh, _)| (fw, fh));
        if let Some(r) = obj_ref {
            if self.form_cache.jpeg_dims.len() < 65_536 {
                self.form_cache.jpeg_dims.insert(r, dims);
            }
        }
        dims
    }

    fn resolve_image_colorspace(&mut self, obj: &PdfObject, resources: &Dict) -> ColorSpace {
        if let Ok(resolved) = self.doc.resolve(obj) {
            if let Some(name) = resolved.as_name() {
                match name {
                    "DeviceGray" | "G" => return self.device_cs(0, resources),
                    "DeviceRGB" | "RGB" => return self.device_cs(1, resources),
                    "DeviceCMYK" | "CMYK" => return self.device_cs(2, resources),
                    _ => {}
                }
            }
        }
        self.resolve_colorspace(obj, resources, 0)
    }

    fn effective_clip(&mut self) -> Option<Arc<ClipMask>> {
        if !self.clip_batch.is_empty() {
            self.flush_clip_batch(false);
        }
        match (&self.gstate.clip, &self.gstate.smask) {
            (None, None) => None,
            (Some(c), None) => Some(Arc::clone(c)),
            (None, Some(sm)) => Some(Arc::clone(sm)),
            (Some(c), Some(sm)) => {
                if sm.is_empty() {
                    return Some(Arc::clone(sm));
                }
                if c.is_empty() {
                    return Some(Arc::clone(c));
                }
                if c.clip_ref(sm.bx0, sm.by0, sm.bx1, sm.by1).is_none() {
                    return Some(Arc::clone(sm));
                }
                if sm.clip_ref(c.bx0, c.by0, c.bx1, c.by1).is_none() {
                    return Some(Arc::clone(c));
                }
                let mut m = (**c).clone();
                m.intersect_clip_mask(sm);
                Some(Arc::new(m))
            }
        }
    }

    fn is_streamable_content(&self, stm: &PdfStream) -> bool {
        let rd = self.doc.resolve_stream_filter_dict(&stm.dict);
        let (filters, parms) = extract_filters(&rd);
        if filters.is_empty() {
            return true;
        }
        let last_pred = parms
            .last()
            .and_then(|p| *p)
            .and_then(|d| d.get("Predictor"))
            .and_then(|o| o.as_int())
            .unwrap_or(1);
        if last_pred != 1 {
            return false;
        }
        match filters.as_slice() {
            ["FlateDecode" | "Fl"] => true,
            ["ASCII85Decode" | "A85" | "ASCIIHexDecode" | "AHx", "FlateDecode" | "Fl"] => true,
            _ => false,
        }
    }

    /// Execute a page's `/Contents` stream(s) (or a large Form XObject stream). Small streams
    /// are concatenated so split tokens across `/Contents [...]` work seamlessly; large
    /// `FlateDecode` / `[ASCII85|ASCIIHex, FlateDecode]` streams (>= 16 MiB compressed) are
    /// streamed in 4 MiB sliding windows using O(1) RAM while enforcing zip-bomb ratio limits.
    fn execute_page_contents(
        &mut self,
        streams: &[(PdfStream, Option<ObjRef>)],
        resources: &Dict,
    ) -> Result<()> {
        let r = self.execute_page_contents_inner(streams, resources, false);
        self.flush_pending_text();
        self.flush_text_knockout();
        r
    }

    /// `force_stream`: the contents decode to more than `max_stream_decode_bytes` (e.g. hundreds
    /// of MiB of comments from a tiny compressed stream), so they are streamed through the lexer
    /// in O(1) RAM instead, up to 2 GiB decoded.
    fn execute_page_contents_inner(
        &mut self,
        streams: &[(PdfStream, Option<ObjRef>)],
        resources: &Dict,
        force_stream: bool,
    ) -> Result<()> {
        let total_raw: usize = streams.iter().map(|(s, _)| s.data_len).sum();
        let can_stream_direct = (force_stream || total_raw >= 16 * 1024 * 1024)
            && streams.iter().all(|(s, _)| self.is_streamable_content(s));

        if can_stream_direct {
            let mut operands: Vec<PdfObject> = Vec::with_capacity(16);
            let mut ntape = NumTape::default();
            let mut buf: Vec<u8> = Vec::with_capacity(4 * 1024 * 1024 + 65_536);
            let mut total_decoded = 0usize;
            let mut target_fill = 4 * 1024 * 1024usize;
            // Bomb protection: genuinely large compressed PDFs (>= 16 MiB) allow up to 20× expansion capped at 2 GiB.
            let decode_cap = if force_stream {
                2 * 1024 * 1024 * 1024
            } else {
                total_raw.saturating_mul(20).min(2 * 1024 * 1024 * 1024)
            };

            for (idx, (stm, obj_ref)) in streams.iter().enumerate() {
                let rd = self.doc.resolve_stream_filter_dict(&stm.dict);
                let (filters, _) = extract_filters(&rd);
                let is_last_stream = idx + 1 == streams.len();

                // Fast zero-copy streaming directly from File for single-FlateDecode >= 1 MiB streams
                // (`abismo` 129.5 MB, `helipuerto` 140 MB) — avoids copying 100+ MB into heap RAM.
                if matches!(filters.as_slice(), ["FlateDecode" | "Fl"])
                    && stm.data_len >= 1_000_000
                {
                    if let Some(file_reader) = self.doc.raw_stream_file_reader(stm) {
                        use std::io::Read;
                        const CHUNK: usize = 2 * 1024 * 1024;
                        let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(3);
                        let (ret_tx, ret_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
                        for _ in 0..4 {
                            let _ = ret_tx.send(vec![0u8; CHUNK]);
                        }
                        let mut stream_err: Option<PdfError> = None;
                        let mut hit_decode_cap = false;
                        std::thread::scope(|scope| {
                            let producer = scope.spawn(move || -> bool {
                                let buffered =
                                    std::io::BufReader::with_capacity(256 * 1024, file_reader);
                                let mut dec = flate2::read::ZlibDecoder::new(buffered);
                                let mut prod_total = total_decoded;
                                loop {
                                    let mut chunk = match ret_rx.recv() {
                                        Ok(c) => c,
                                        Err(_) => return false,
                                    };
                                    let mut filled = 0usize;
                                    let mut eof = false;
                                    while filled < CHUNK {
                                        match dec.read(&mut chunk[filled..]) {
                                            Ok(0) => {
                                                eof = true;
                                                break;
                                            }
                                            Ok(n) => {
                                                filled += n;
                                                prod_total = prod_total.saturating_add(n);
                                                if prod_total > decode_cap {
                                                    return true;
                                                }
                                            }
                                            Err(e)
                                                if e.kind() == std::io::ErrorKind::Interrupted =>
                                            {
                                                continue
                                            }
                                            Err(_) => {
                                                eof = true;
                                                break;
                                            }
                                        }
                                    }
                                    if filled > 0 && tx.send((chunk, filled)).is_err() {
                                        return false;
                                    }
                                    if eof {
                                        return false;
                                    }
                                }
                            });
                            ntape.start_stream(buf.len());
                            // Numbers are lexed ahead on a third thread, so the interpreter mostly reads them
                            // from `ntape` (`abismo`: 532 MB of path coordinates).
                            let (ltx, lrx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize, Vec<NumTok>)>(3);
                            let (tret_tx, tret_rx) = std::sync::mpsc::sync_channel::<Vec<NumTok>>(4);
                            scope.spawn(move || {
                                let mut lexer = NumLexer::new();
                                let fresh = || {
                                    let mut t = tret_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(1 << 18));
                                    t.clear();
                                    t
                                };
                                while let Ok((chunk, filled)) = rx.recv() {
                                    let mut tape = fresh();
                                    lexer.feed(&chunk[..filled], false, &mut tape);
                                    if ltx.send((chunk, filled, tape)).is_err() {
                                        return;
                                    }
                                }
                                let mut tape = fresh();
                                lexer.feed(&[], true, &mut tape);
                                let _ = ltx.send((Vec::new(), 0, tape));
                            });
                            while let Ok((chunk, filled, tape)) = lrx.recv() {
                                total_decoded = total_decoded.saturating_add(filled);
                                buf.extend_from_slice(&chunk[..filled]);
                                if filled > 0 {
                                    let _ = ret_tx.send(chunk);
                                }
                                ntape.q.push_back(tape);
                                for t in ntape.spent.drain(..) {
                                    let _ = tret_tx.try_send(t);
                                }
                                if buf.len() >= target_fill {
                                    let before_len = buf.len();
                                    if let Err(e) = self.drain_stream_buffer(&mut buf, &mut operands, resources, false, &mut ntape) {
                                        stream_err = Some(e);
                                        break;
                                    }
                                    if buf.len() == before_len {
                                        if target_fill >= 32 * 1024 * 1024 {
                                            stream_err = Some(PdfError::LimitExceeded(
                                                "oversized content token",
                                            ));
                                            break;
                                        }
                                        target_fill = (target_fill * 2).min(32 * 1024 * 1024);
                                    } else {
                                        target_fill = 4 * 1024 * 1024;
                                    }
                                }
                            }
                            drop(lrx);
                            drop(ret_tx);
                            hit_decode_cap = producer.join().unwrap_or(false);
                        });
                        if let Some(e) = stream_err {
                            self.flush_pending_clip_fill();
                            return Err(e);
                        }
                        if hit_decode_cap {
                            self.flush_pending_clip_fill();
                            return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
                        }
                        buf.push(b'\n');
                        self.drain_stream_buffer(&mut buf, &mut operands, resources, is_last_stream, &mut ntape)?;
                        ntape.clear();
                        continue;
                    }
                }

                let owned_raw;
                let base_slice: &[u8] = if let Some(s) = self.doc.raw_stream_slice(stm) {
                    s
                } else {
                    owned_raw = self.doc.raw_stream_bytes(stm, *obj_ref);
                    &owned_raw
                };
                let pre_decoded: Vec<u8>;
                let raw_slice: &[u8] = match filters.as_slice() {
                    ["ASCII85Decode" | "A85", "FlateDecode" | "Fl"] => {
                        pre_decoded = crate::filter::decode_ascii85(base_slice, self.limits)?;
                        &pre_decoded
                    }
                    ["ASCIIHexDecode" | "AHx", "FlateDecode" | "Fl"] => {
                        pre_decoded = crate::filter::decode_ascii_hex(base_slice, self.limits)?;
                        &pre_decoded
                    }
                    _ => base_slice,
                };

                if filters.is_empty() {
                    total_decoded = total_decoded.saturating_add(raw_slice.len());
                    if total_decoded > decode_cap {
                        self.flush_pending_clip_fill();
                        return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
                    }
                    buf.extend_from_slice(raw_slice);
                    buf.push(b'\n');
                    self.drain_stream_buffer(&mut buf, &mut operands, resources, is_last_stream, &mut ntape)?;
                    ntape.clear();
                } else if raw_slice.len() >= 1_000_000 {
                    // Pipelined 2-thread inflate -> lex/render for large FlateDecode streams
                    // (`helipuerto` 779 MB, `abismo` 544 MB, `cebolla` 49 MB).
                    use std::io::Read;
                    const CHUNK: usize = 2 * 1024 * 1024;
                    let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(3);
                    let (ret_tx, ret_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
                    for _ in 0..4 {
                        let _ = ret_tx.send(vec![0u8; CHUNK]);
                    }
                    let mut stream_err: Option<PdfError> = None;
                    let mut hit_decode_cap = false;
                    std::thread::scope(|scope| {
                        let producer = scope.spawn(move || -> bool {
                            let mut dec = flate2::read::ZlibDecoder::new(raw_slice);
                            let mut prod_total = total_decoded;
                            loop {
                                let mut chunk = match ret_rx.recv() {
                                    Ok(c) => c,
                                    Err(_) => return false,
                                };
                                let mut filled = 0usize;
                                let mut eof = false;
                                while filled < CHUNK {
                                    match dec.read(&mut chunk[filled..]) {
                                        Ok(0) => {
                                            eof = true;
                                            break;
                                        }
                                        Ok(n) => {
                                            filled += n;
                                            prod_total = prod_total.saturating_add(n);
                                            if prod_total > decode_cap {
                                                return true;
                                            }
                                        }
                                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                            continue
                                        }
                                        Err(_) => {
                                            eof = true;
                                            break;
                                        }
                                    }
                                }
                                if filled > 0 && tx.send((chunk, filled)).is_err() {
                                    return false;
                                }
                                if eof {
                                    return false;
                                }
                            }
                        });
                        ntape.start_stream(buf.len());
                        // Numbers are lexed ahead on a third thread, so the interpreter mostly reads them
                        // from `ntape` (`abismo`: 532 MB of path coordinates).
                        let (ltx, lrx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize, Vec<NumTok>)>(3);
                        let (tret_tx, tret_rx) = std::sync::mpsc::sync_channel::<Vec<NumTok>>(4);
                        scope.spawn(move || {
                            let mut lexer = NumLexer::new();
                            let fresh = || {
                                let mut t = tret_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(1 << 18));
                                t.clear();
                                t
                            };
                            while let Ok((chunk, filled)) = rx.recv() {
                                let mut tape = fresh();
                                lexer.feed(&chunk[..filled], false, &mut tape);
                                if ltx.send((chunk, filled, tape)).is_err() {
                                    return;
                                }
                            }
                            let mut tape = fresh();
                            lexer.feed(&[], true, &mut tape);
                            let _ = ltx.send((Vec::new(), 0, tape));
                        });
                        while let Ok((chunk, filled, tape)) = lrx.recv() {
                            total_decoded = total_decoded.saturating_add(filled);
                            buf.extend_from_slice(&chunk[..filled]);
                            if filled > 0 {
                                let _ = ret_tx.send(chunk);
                            }
                            ntape.q.push_back(tape);
                            for t in ntape.spent.drain(..) {
                                let _ = tret_tx.try_send(t);
                            }
                            if buf.len() >= target_fill {
                                let before_len = buf.len();
                                if let Err(e) =
                                    self.drain_stream_buffer(&mut buf, &mut operands, resources, false, &mut ntape)
                                {
                                    stream_err = Some(e);
                                    break;
                                }
                                if buf.len() == before_len {
                                    if target_fill >= 32 * 1024 * 1024 {
                                        stream_err =
                                            Some(PdfError::LimitExceeded("oversized content token"));
                                        break;
                                    }
                                    target_fill = (target_fill * 2).min(32 * 1024 * 1024);
                                } else {
                                    target_fill = 4 * 1024 * 1024;
                                }
                            }
                        }
                        drop(lrx);
                        drop(ret_tx);
                        hit_decode_cap = producer.join().unwrap_or(false);
                    });
                    if let Some(e) = stream_err {
                        self.flush_pending_clip_fill();
                        return Err(e);
                    }
                    if hit_decode_cap {
                        self.flush_pending_clip_fill();
                        return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
                    }
                    buf.push(b'\n');
                    self.drain_stream_buffer(&mut buf, &mut operands, resources, is_last_stream, &mut ntape)?;
                    ntape.clear();
                } else {
                    use std::io::Read;
                    let mut dec = flate2::read::ZlibDecoder::new(raw_slice);
                    let mut tmp = vec![0u8; 256 * 1024];
                    loop {
                        let mut hit_eof = false;
                        while buf.len() < target_fill {
                            match dec.read(&mut tmp) {
                                Ok(0) => {
                                    hit_eof = true;
                                    break;
                                }
                                Ok(n) => {
                                    total_decoded = total_decoded.saturating_add(n);
                                    if total_decoded > decode_cap {
                                        self.flush_pending_clip_fill();
                                        return Err(PdfError::LimitExceeded(
                                            "FlateDecode bomb limit",
                                        ));
                                    }
                                    buf.extend_from_slice(&tmp[..n]);
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => {
                                    hit_eof = true;
                                    break;
                                }
                            }
                        }
                        if hit_eof {
                            buf.push(b'\n');
                            self.drain_stream_buffer(&mut buf, &mut operands, resources, is_last_stream, &mut ntape)?;
                            ntape.clear();
                            break;
                        }
                        let before_len = buf.len();
                        self.drain_stream_buffer(&mut buf, &mut operands, resources, false, &mut ntape)?;
                        if buf.len() == before_len {
                            // Single token/array spans > target_fill: grow window up to 32 MiB.
                            if target_fill >= 32 * 1024 * 1024 {
                                self.flush_pending_clip_fill();
                                return Err(PdfError::LimitExceeded("oversized content token"));
                            }
                            target_fill = (target_fill * 2).min(32 * 1024 * 1024);
                        } else {
                            target_fill = 4 * 1024 * 1024;
                        }
                    }
                }
            }
            if !buf.is_empty() {
                self.drain_stream_buffer(&mut buf, &mut operands, resources, true, &mut ntape)?;
            }
            self.flush_pending_clip_fill();
            self.flush_text_fill();
            self.flush_text_knockout();
            self.flush_cov_layer();
            return Ok(());
        }

        // Standard path for small/multi-filter page contents.
        let mut combined = Vec::new();
        for (stm, obj_ref) in streams {
            match self.doc.decode_stream(stm, *obj_ref) {
                Ok(decoded) => {
                    if combined.len().saturating_add(decoded.len())
                        > self.limits.max_stream_decode_bytes
                    {
                        if !force_stream && streams.iter().all(|(s, _)| self.is_streamable_content(s)) {
                            return self.execute_page_contents_inner(streams, resources, true);
                        }
                        return Err(PdfError::LimitExceeded("combined page contents"));
                    }
                    if streams.len() == 1 {
                        return self.execute_stream(&decoded, resources);
                    }
                    combined.extend_from_slice(&decoded);
                    combined.push(b'\n');
                }
                Err(PdfError::FilterError(_)) => {}
                Err(PdfError::LimitExceeded(_))
                    if !force_stream && streams.iter().all(|(s, _)| self.is_streamable_content(s)) =>
                {
                    return self.execute_page_contents_inner(streams, resources, true);
                }
                Err(e) => return Err(e),
            }
        }
        if !combined.is_empty() {
            self.execute_stream(&combined, resources)?;
        }
        Ok(())
    }

    /// Allocation-free fast path for `(str) Tj`, `[(str) num ...] TJ` and `/Name size Tf` with
    /// no operands pending. Returns the position after the operator, or `None` (nothing done)
    /// for anything else (escapes, nested parentheses, `#` in names, incomplete data, ...),
    /// which the general parser then handles.
    fn try_fast_text_op(
        &mut self,
        data: &[u8],
        pos: usize,
        resources: &Dict,
    ) -> Result<Option<usize>> {
        let max_string = self.limits.max_string_len;
        let simple_string = |data: &[u8], pos: usize| -> Option<(usize, usize)> {
            let body = pos + 1;
            let end = body + data.get(body..)?.iter().position(|&c| matches!(c, b')' | b'(' | b'\\' | b'\r'))?;
            (data[end] == b')' && end - body <= max_string).then_some((body, end))
        };
        fn skip_ws(data: &[u8], mut p: usize) -> usize {
            while p < data.len() && is_whitespace(data[p]) {
                p += 1;
            }
            p
        }
        fn keyword(data: &[u8], p: usize, kw: &[u8]) -> Option<usize> {
            let end = p + kw.len();
            (data.get(p..end)? == kw && data.get(end).is_some_and(|&c| is_ws_or_delim(c)))
                .then_some(end)
        }
        fn number(data: &[u8], p: usize) -> Option<(f64, usize)> {
            let len = data.get(p..)?.iter().position(|&c| is_ws_or_delim(c))?;
            let bytes = &data[p..p + len];
            if bytes.is_empty()
                || !bytes.iter().all(|&c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.'))
            {
                return None;
            }
            // Plain `[-]digits[.digits]` with at most 15 digits: m / 10^k is exact-input division,
            // so it rounds exactly like `str::parse`.
            let (neg, body) = match bytes[0] {
                b'-' => (true, &bytes[1..]),
                _ => (false, bytes),
            };
            let dot = body.iter().position(|&c| c == b'.');
            let digits = body.len() - usize::from(dot.is_some());
            if (1..=15).contains(&digits) && body.iter().filter(|&&c| c == b'.').count() <= 1 && !body.contains(&b'+') && !body.contains(&b'-') {
                let mut m = 0u64;
                for &c in body.iter().filter(|&&c| c != b'.') {
                    m = m * 10 + u64::from(c - b'0');
                }
                let frac = dot.map_or(0, |d| body.len() - d - 1);
                let v = m as f64 / POW10[frac];
                return Some((if neg { -v } else { v }, p + len));
            }
            let v: f64 = std::str::from_utf8(bytes).ok()?.parse().ok()?;
            v.is_finite().then_some((v, p + len))
        }
        match data[pos] {
            b'(' => {
                let Some((body, end)) = simple_string(data, pos) else {
                    return Ok(None);
                };
                let Some(next) = keyword(data, skip_ws(data, end + 1), b"Tj") else {
                    return Ok(None);
                };
                self.prepare_text_knockout(data);
                self.draw_text_bytes(&data[body..end], resources)?;
                Ok(Some(next))
            }
            b'[' => {
                enum Item {
                    Str(usize, usize),
                    Num(f64),
                }
                let mut items: [Option<Item>; 8] = Default::default();
                let mut n = 0usize;
                let mut p = skip_ws(data, pos + 1);
                loop {
                    match data.get(p) {
                        Some(b']') => break,
                        Some(b'(') if n < items.len() => {
                            let Some((body, end)) = simple_string(data, p) else {
                                return Ok(None);
                            };
                            items[n] = Some(Item::Str(body, end));
                            p = end + 1;
                        }
                        Some(_) if n < items.len() => {
                            let Some((v, next)) = number(data, p) else {
                                return Ok(None);
                            };
                            items[n] = Some(Item::Num(v));
                            p = next;
                        }
                        _ => return Ok(None),
                    }
                    n += 1;
                    p = skip_ws(data, p);
                }
                let Some(next) = keyword(data, skip_ws(data, p + 1), b"TJ") else {
                    return Ok(None);
                };
                self.prepare_text_knockout(data);
                let is_vert = matches!(
                    self.gstate.active_font.as_ref(),
                    Some(ActiveFont::Loaded(f)) if f.is_vertical
                );
                for item in items.iter().take(n).flatten() {
                    match *item {
                        Item::Str(body, end) => self.draw_text_bytes(&data[body..end], resources)?,
                        Item::Num(v) => {
                            let shift = -v / 1000.0 * self.gstate.font_size;
                            let t = if is_vert {
                                [1.0, 0.0, 0.0, 1.0, 0.0, shift]
                            } else {
                                [1.0, 0.0, 0.0, 1.0, shift * (self.gstate.horiz_scale / 100.0), 0.0]
                            };
                            self.text_matrix = mat_mul(t, self.text_matrix);
                        }
                    }
                }
                Ok(Some(next))
            }
            _ => {
                let start = pos + 1;
                let Some(len) = data.get(start..).and_then(|d| d.iter().position(|&c| is_ws_or_delim(c)))
                else {
                    return Ok(None);
                };
                let name = &data[start..start + len];
                if name.is_empty() || name.len() > self.limits.max_name_len || name.contains(&b'#') {
                    return Ok(None);
                }
                let Ok(name) = std::str::from_utf8(name) else {
                    return Ok(None);
                };
                let p = skip_ws(data, start + len);
                let Some((size, p)) = number(data, p) else {
                    return Ok(None);
                };
                let Some(next) = keyword(data, skip_ws(data, p), b"Tf") else {
                    return Ok(None);
                };
                let af = self.resolve_named_font(name, resources);
                self.gstate.active_font = Some(af);
                self.gstate.font_size = size;
                Ok(Some(next))
            }
        }
    }

    fn drain_stream_buffer(
        &mut self,
        buf: &mut Vec<u8>,
        operands: &mut Vec<PdfObject>,
        resources: &Dict,
        eof: bool,
        tape: &mut NumTape,
    ) -> Result<()> {
        let consumed = self.exec_stream_slice(buf, operands, resources, eof, Some(&mut *tape))?;
        if consumed > 0 {
            buf.drain(..consumed);
            tape.base += consumed as u64;
        }
        Ok(())
    }

    /// Decode in parallel the image XObjects that `data` paints with `Do`: JPEGs at the reduced
    /// size `draw_image_xobject` will ask for, and the filtered bytes of other images and of their
    /// soft masks, so pages with several images do not decode them one after another. Only a
    /// cache warm-up: anything it misses or mispredicts is decoded normally when drawn.
    fn prefetch_jpegs(&mut self, data: &[u8], resources: &Dict) {
        use rayon::prelude::*;
        if self.text_collector.is_some() {
            return;
        }
        let Some(xobjects) = resources.get("XObject").and_then(|o| self.doc.resolve(o).ok()) else {
            return;
        };
        let draws = scan_xobject_draws(data, self.gstate.ctm, 64);
        if draws.is_empty() {
            return;
        }
        let mut jobs: Vec<PrefetchJob> = Vec::new();
        // Decoded bytes the pre-decode may hold at once, counting entries still waiting for
        // their `Do`; sized from each JPEG's own frame header, not the PDF's /Width /Height.
        let mut budget = PREFETCH_JPEG_BYTES.saturating_sub(self.form_cache.jpeg_prefetch_bytes);
        for (name, ctm) in draws {
            let Some(obj) = xobjects.dict_get(&name) else { continue };
            let Some(r) = obj.as_ref() else { continue };
            let Ok(PdfObject::Stream(stm)) = self.doc.resolve(obj) else { continue };
            let dict = &stm.dict;
            if dict.get("Subtype").and_then(|o| o.as_name()) != Some("Image")
                || dict.contains_key("OC")
                || dict.get("ImageMask").and_then(|o| o.as_bool()).unwrap_or(false)
            {
                continue;
            }
            let dim = |d: &Dict, key: &str| {
                d.get(key)
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| o.as_int())
                    .unwrap_or(0)
                    .max(0) as u32
            };
            let (w, h) = (dim(dict, "Width"), dim(dict, "Height"));
            let px = u64::from(w) * u64::from(h);
            if px == 0 || px > self.limits.max_image_pixels.min(16_000_000) {
                continue;
            }
            // The soft mask's filtered bytes, unless its decoded mask is cached already.
            if let Some(sm_obj) = dict.get("SMask") {
                if let Some(sr) = sm_obj.as_ref() {
                    if !self.smask_img_cache.contains_key(&sr) && !self.form_cache.stream_prefetch.contains_key(&sr) {
                        if let Ok(PdfObject::Stream(sm)) = self.doc.resolve(sm_obj) {
                            let sm_px = u64::from(dim(&sm.dict, "Width")) * u64::from(dim(&sm.dict, "Height"));
                            let bpc = u64::from(dim(&sm.dict, "BitsPerComponent").clamp(1, 16));
                            let bytes = sm_px * bpc / 8 + 1;
                            if sm_px > 0 && sm_px <= 16_000_000 && bytes <= budget as u64 {
                                if let Some(job) = self.stream_prefetch_job(&sm, sr, bytes as usize) {
                                    budget -= bytes as usize;
                                    jobs.push(job);
                                }
                            }
                        }
                    }
                }
            }
            let resolved = self.doc.resolve_stream_filter_dict(dict);
            let (filters, parms) = extract_filters(&resolved);
            let reducible = !dict.contains_key("Mask");
            let img_scope = self.image_cache_scope(dict.get("ColorSpace"), resources);
            // DCT streams, possibly behind other filters (e.g. Flate): a bare one's frame header
            // is checked here, a wrapped one's by the worker once unwrapped.
            let bare = matches!(filters.as_slice(), ["DCTDecode" | "DCT"]);
            if !matches!(filters.last(), Some(&("DCTDecode" | "DCT"))) {
                // Other filtered images (Flate, LZW, ...): their bytes, unfiltered.
                let bpc = u64::from(dim(dict, "BitsPerComponent").clamp(1, 16));
                let bytes = px * 4 * bpc / 8 + 1;
                let reduce_to = reducible.then(|| reduced_image_size(w, h, ctm, 2.0)).flatten();
                if filters.is_empty()
                    || filters.iter().any(|f| matches!(*f, "DCTDecode" | "DCT" | "JPXDecode" | "JBIG2Decode"))
                    || bytes > budget as u64
                    || self.form_cache.stream_prefetch.contains_key(&r)
                    || self.form_cache.images.contains_key(&(r, img_scope, reduce_to))
                {
                    continue;
                }
                if let Some(job) = self.stream_prefetch_job(&stm, r, bytes as usize) {
                    budget -= bytes as usize;
                    jobs.push(job);
                }
                continue;
            }
            if filters[..filters.len() - 1].iter().any(|f| matches!(*f, "DCTDecode" | "DCT" | "JPXDecode" | "JBIG2Decode")) {
                continue;
            }
            let target = reducible
                .then(|| image_target_size(w, h, ctm, 1.25))
                .flatten()
                .filter(|&(tw, th)| tw <= w / 2 && th <= h / 2);
            let reduce_to = reducible.then(|| reduced_image_size(w, h, ctm, 2.0)).flatten();
            let key = (r, target);
            if self.form_cache.jpeg_prefetch.contains_key(&key)
                || self.form_cache.images.contains_key(&(r, img_scope, target.or(reduce_to)))
            {
                continue;
            }
            let raw = self.doc.raw_stream_bytes(&stm, Some(r));
            let nc = if bare {
                let Some((fw, fh, nc)) = crate::filter::jpeg_frame_size(&raw) else { continue };
                if (fw, fh) != (w, h) {
                    continue;
                }
                nc
            } else {
                4
            };
            let bytes = px * u64::from(nc.max(4));
            if bytes > budget as u64 {
                continue;
            }
            budget -= bytes as usize;
            let color_transform = extract_color_transform(&resolved, &filters, &parms);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            self.form_cache.jpeg_prefetch_bytes += bytes as usize;
            self.form_cache.jpeg_prefetch.insert(key, (rx, bytes as usize));
            let prefix_dict = (!bare).then(|| resolved.clone());
            let cmyk_rgba = !dict.contains_key("Decode")
                && !dict.contains_key("Mask")
                && dict.get("SMask").is_none_or(|sm| match self.doc.resolve(sm) {
                    Ok(PdfObject::Stream(sm)) => !sm.dict.contains_key("Matte"),
                    _ => true,
                });
            jobs.push(PrefetchJob::Jpeg { raw, prefix_dict, color_transform, size: (w, h), target, cmyk_rgba, tx });
        }
        if jobs.is_empty() {
            return;
        }
        // Decode off the interpreting thread so the content before each `Do` (and the other
        // images) proceeds meanwhile; the `Do` waits for its own result.
        let limits = self.limits.clone();
        let spawned = std::thread::Builder::new().name("azahar-jpeg".into()).spawn(move || {
            jobs.into_par_iter().for_each(|job| match job {
                PrefetchJob::Jpeg { raw, prefix_dict, color_transform, size: (w, h), target, cmyk_rgba, tx } => {
                    let data = match &prefix_dict {
                        Some(d) => {
                            let data = decode_prefix_filters(&raw, d, &["DCTDecode", "DCT"], &limits);
                            let frame = crate::filter::jpeg_frame_size(&data);
                            if frame.map(|(fw, fh, _)| (fw, fh)) != Some((w, h)) {
                                let _ = tx.send(None);
                                return;
                            }
                            data
                        }
                        None => raw,
                    };
                    let min_size = target.map(|(tw, th)| (tw as f64 / w as f64, th as f64 / h as f64));
                    let jpeg = crate::filter::decode_jpeg_scaled(&data, color_transform, min_size, &limits).ok();
                    let _ = tx.send(jpeg.map(|mut j| {
                        let rgba = cmyk_rgba && j.channels == 4;
                        if rgba {
                            j.data = jpeg_to_rgba(&j, None, None, None, None);
                        }
                        (j, rgba)
                    }));
                }
                PrefetchJob::Stream { raw, dict, tx } => {
                    let _ = tx.send(crate::filter::decode_stream_bytes(&raw, &dict, &limits).ok());
                }
            });
        });
        if spawned.is_err() {
            self.form_cache.jpeg_prefetch.clear();
            self.form_cache.stream_prefetch.clear();
            self.form_cache.jpeg_prefetch_bytes = 0;
        }
    }

    /// Queue the unfiltering of stream `r` (see [`Self::prefetch_jpegs`]), expected to yield
    /// `bytes` bytes.
    fn stream_prefetch_job(&mut self, stm: &PdfStream, r: ObjRef, bytes: usize) -> Option<PrefetchJob> {
        let dict = self.doc.resolve_stream_filter_dict(&stm.dict);
        let (filters, _) = extract_filters(&dict);
        if filters.is_empty() || filters.iter().any(|f| matches!(*f, "DCTDecode" | "DCT" | "JPXDecode" | "JBIG2Decode")) {
            return None;
        }
        let raw = self.doc.raw_stream_bytes(stm, Some(r));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.form_cache.jpeg_prefetch_bytes += bytes;
        self.form_cache.stream_prefetch.insert(r, (rx, bytes));
        Some(PrefetchJob::Stream { raw, dict, tx })
    }

    /// The decoded bytes of image or soft-mask stream `stm`, from [`Self::prefetch_jpegs`] when
    /// it decoded them ahead.
    fn decode_image_stream(&mut self, stm: &PdfStream, obj_ref: Option<ObjRef>) -> Result<Vec<u8>> {
        if let Some((rx, bytes)) = obj_ref.and_then(|r| self.form_cache.stream_prefetch.remove(&r)) {
            self.form_cache.jpeg_prefetch_bytes = self.form_cache.jpeg_prefetch_bytes.saturating_sub(bytes);
            if let Ok(Some(data)) = rx.recv() {
                return Ok(data);
            }
        }
        self.doc.decode_stream(stm, obj_ref)
    }

    fn execute_stream(&mut self, data: &[u8], resources: &Dict) -> Result<()> {
        if self.depth > MAX_FORM_DEPTH {
            return Err(PdfError::LimitExceeded("content stream recursion depth"));
        }
        self.prefetch_jpegs(data, resources);
        let mut operands: Vec<PdfObject> = Vec::with_capacity(16);
        let r = self.exec_stream_slice(data, &mut operands, resources, true, None);
        self.flush_pending_text();
        self.flush_text_knockout();
        r?;
        self.flush_text_fill();
        self.flush_cov_layer();
        self.flush_pending_clip_fill();
        Ok(())
    }

    /// Unified single-pass content stream executor with inline fast path for numeric
    /// operands and high-frequency path/color/state operators. Returns the number of
    /// bytes safely consumed from `data`.
    fn exec_stream_slice(
        &mut self,
        data: &[u8],
        operands: &mut Vec<PdfObject>,
        resources: &Dict,
        eof: bool,
        tape: Option<&mut NumTape>,
    ) -> Result<usize> {
        let mut tape = tape.filter(|t| !t.q.is_empty());
        let tape_shift = tape.as_ref().map_or(0, |t| t.base as i64 - t.origin as i64);
        let op_limit = 200_000_000usize;
        let len = data.len();
        let limit_pos = if eof { len } else { len.saturating_sub(65_536) };
        let mut pos = 0usize;
        let mut last_safe_pos = 0usize;
        let mut fast_nums = [0.0f64; 8];
        let mut fast_int_mask: u8 = 0;
        let mut fast_len = 0usize;

        while pos < limit_pos {
            pos = skip_whitespace(data, pos, limit_pos);
            if pos >= limit_pos {
                last_safe_pos = pos;
                break;
            }
            let b = data[pos];
            if operands.is_empty() {
                if b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'+' {
                    if fast_len < 8 {
                        if let Some(t) = tape.as_deref_mut() {
                            if let Some(tok) = t.take(pos as i64 + tape_shift) {
                                if tok.op != 0 {
                                    if fast_len == 0
                                        && self.text_fill_path.as_ref().is_none_or(Path::is_empty)
                                    {
                                        if tok.op == b'm' {
                                            self.current_path.move_to(tok.val, tok.val2);
                                        } else {
                                            self.current_path.line_to(tok.val, tok.val2, self.limits)?;
                                        }
                                        self.op_count += 1;
                                        if self.depth > 0 {
                                            self.form_op_count += 1;
                                        }
                                        if self.op_count > op_limit {
                                            self.flush_pending_clip_fill();
                                            return Err(PdfError::LimitExceeded(
                                                "content stream operator count",
                                            ));
                                        }
                                        pos += tok.next as usize;
                                        last_safe_pos = pos;
                                        continue;
                                    }
                                } else {
                                if tok.int {
                                    fast_int_mask |= 1u8 << fast_len;
                                }
                                fast_nums[fast_len] = tok.val;
                                fast_len += 1;
                                pos += tok.next as usize;
                                last_safe_pos = pos;
                                continue;
                                }
                            }
                        }
                        if let Some((f, int, p)) = parse_fast_number(data, pos) {
                            if int {
                                fast_int_mask |= 1u8 << fast_len;
                            }
                            fast_nums[fast_len] = f;
                            fast_len += 1;
                            pos = p;
                            last_safe_pos = pos;
                            continue;
                        }
                    }
                } else if fast_len == 0 && matches!(b, b'(' | b'[' | b'/') {
                    if let Some(next) = self.try_fast_text_op(data, pos, resources)? {
                        self.op_count += 1;
                        if self.depth > 0 {
                            self.form_op_count += 1;
                        }
                        if self.op_count > op_limit {
                            self.flush_pending_clip_fill();
                            return Err(PdfError::LimitExceeded("content stream operator count"));
                        }
                        pos = next;
                        last_safe_pos = pos;
                        continue;
                    }
                } else if b.is_ascii_alphabetic()
                    && self.text_fill_path.as_ref().is_none_or(Path::is_empty)
                {
                    let b1 = if pos + 1 < len { data[pos + 1] } else { b' ' };
                    if is_ws_or_delim(b1) {
                        let handled = match b {
                            b'm' => {
                                if fast_len >= 2 {
                                    self.current_path.move_to(fast_nums[0], fast_nums[1]);
                                }
                                true
                            }
                            b'l' => {
                                if fast_len >= 2 {
                                    self.current_path.line_to(
                                        fast_nums[0],
                                        fast_nums[1],
                                        self.limits,
                                    )?;
                                }
                                true
                            }
                            b'h' => {
                                self.current_path.close();
                                true
                            }
                            b'v' => {
                                if fast_len >= 4 {
                                    if let Some((cx, cy)) = self.current_path.current_point() {
                                        let tol = self.curve_tolerance();
                                        self.current_path.cubic_to(
                                            cx,
                                            cy,
                                            fast_nums[0],
                                            fast_nums[1],
                                            fast_nums[2],
                                            fast_nums[3],
                                            tol,
                                            self.limits,
                                        )?;
                                    }
                                }
                                true
                            }
                            b'y' => {
                                if fast_len >= 4 {
                                    let tol = self.curve_tolerance();
                                    let (x3, y3) = (fast_nums[2], fast_nums[3]);
                                    self.current_path.cubic_to(
                                        fast_nums[0],
                                        fast_nums[1],
                                        x3,
                                        y3,
                                        x3,
                                        y3,
                                        tol,
                                        self.limits,
                                    )?;
                                }
                                true
                            }
                            b'c' => {
                                if fast_len >= 6 {
                                    let x1 = fast_nums[0];
                                    let y1 = fast_nums[1];
                                    let x2 = fast_nums[2];
                                    let y2 = fast_nums[3];
                                    let x3 = fast_nums[4];
                                    let y3 = fast_nums[5];
                                    if let Some((x0, y0)) = self.current_path.current_point() {
                                        if (x1 - x0).abs() < 1e-12
                                            && (y1 - y0).abs() < 1e-12
                                            && (x2 - x3).abs() < 1e-12
                                            && (y2 - y3).abs() < 1e-12
                                        {
                                            self.current_path.line_to(x3, y3, self.limits)?;
                                        } else {
                                            let tol = self.curve_tolerance();
                                            self.current_path.cubic_to(
                                                x1,
                                                y1,
                                                x2,
                                                y2,
                                                x3,
                                                y3,
                                                tol,
                                                self.limits,
                                            )?;
                                        }
                                    } else {
                                        let tol = self.curve_tolerance();
                                        self.current_path.cubic_to(
                                            x1,
                                            y1,
                                            x2,
                                            y2,
                                            x3,
                                            y3,
                                            tol,
                                            self.limits,
                                        )?;
                                    }
                                }
                                true
                            }
                            b'S' => {
                                self.paint_path(false, true, FillRule::NonZero, resources)?;
                                true
                            }
                            b's' => {
                                self.current_path.close();
                                self.paint_path(false, true, FillRule::NonZero, resources)?;
                                true
                            }
                            b'f' | b'F' => {
                                self.paint_path(true, false, FillRule::NonZero, resources)?;
                                true
                            }
                            b'n' => {
                                if let Some(clip_rule) = self.pending_clip.take() {
                                    if !self.current_path.is_empty() {
                                        self.apply_clip_path_transformed(clip_rule);
                                    }
                                }
                                self.current_path.clear();
                                true
                            }
                            b'W' => {
                                self.pending_clip = Some(FillRule::NonZero);
                                true
                            }
                            b'g' => {
                                if !self.type3_d0_mode && fast_len >= 1 {
                                    self.gstate.fill_cs = self.device_cs(0, resources);
                                    self.gstate.fill_color.clear();
                                    self.gstate.fill_color.push(fast_nums[fast_len - 1]);
                                    self.gstate.fill_pattern = None;
                                }
                                true
                            }
                            b'G' => {
                                if !self.type3_d0_mode && fast_len >= 1 {
                                    self.gstate.stroke_cs = self.device_cs(0, resources);
                                    self.gstate.stroke_color.clear();
                                    self.gstate.stroke_color.push(fast_nums[fast_len - 1]);
                                    self.gstate.stroke_pattern = None;
                                }
                                true
                            }
                            b'w' => {
                                if fast_len >= 1 {
                                    self.gstate.stroke.width = fast_nums[fast_len - 1].max(0.0);
                                }
                                true
                            }
                            b'q' => {
                                self.flush_pending_clip_fill();
                                if self.gstate_stack.len() >= self.limits.max_gstate_depth {
                                    return Err(PdfError::LimitExceeded(
                                        "graphics state stack depth",
                                    ));
                                }
                                self.gstate_stack.push(self.gstate.clone());
                                true
                            }
                            b'Q' => {
                                self.flush_pending_clip_fill();
                                if let Some(prev) = self.gstate_stack.pop() {
                                    self.gstate = prev;
                                }
                                true
                            }
                            _ => false,
                        };
                        if handled {
                            self.op_count += 1;
                            if self.depth > 0 {
                                self.form_op_count += 1;
                            }
                            if self.op_count > op_limit {
                                self.flush_pending_clip_fill();
                                return Err(PdfError::LimitExceeded(
                                    "content stream operator count",
                                ));
                            }
                            fast_len = 0;
                            fast_int_mask = 0;
                            pos += 1;
                            last_safe_pos = pos;
                            continue;
                        }
                    } else if pos + 2 <= len
                        && (pos + 2 == len || is_ws_or_delim(data[pos + 2]))
                    {
                        let handled = match (b, b1) {
                            (b'r', b'e') => {
                                if fast_len >= 4 {
                                    self.current_path.rect(
                                        fast_nums[0],
                                        fast_nums[1],
                                        fast_nums[2],
                                        fast_nums[3],
                                        self.limits,
                                    )?;
                                }
                                true
                            }
                            (b'r', b'g') => {
                                if !self.type3_d0_mode && fast_len >= 3 {
                                    self.gstate.fill_cs = self.device_cs(1, resources);
                                    self.gstate.fill_color.clear();
                                    self.gstate.fill_color.extend_from_slice(&[
                                        fast_nums[0],
                                        fast_nums[1],
                                        fast_nums[2],
                                    ]);
                                    self.gstate.fill_pattern = None;
                                }
                                true
                            }
                            (b'R', b'G') => {
                                if !self.type3_d0_mode && fast_len >= 3 {
                                    self.gstate.stroke_cs = self.device_cs(1, resources);
                                    self.gstate.stroke_color.clear();
                                    self.gstate.stroke_color.extend_from_slice(&[
                                        fast_nums[0],
                                        fast_nums[1],
                                        fast_nums[2],
                                    ]);
                                    self.gstate.stroke_pattern = None;
                                }
                                true
                            }
                            (b'f', b'*') => {
                                self.paint_path(true, false, FillRule::EvenOdd, resources)?;
                                true
                            }
                            (b'B', b'T') | (b'E', b'T') if fast_len == 0 => {
                                self.text_object_op(b == b'B');
                                if b == b'B' {
                                    self.begin_text_knockout(data, pos + 2);
                                }
                                true
                            }
                            (b'T', b'd') => {
                                if fast_len >= 2 {
                                    let t = [1.0, 0.0, 0.0, 1.0, fast_nums[0], fast_nums[1]];
                                    self.text_line_matrix = mat_mul(t, self.text_line_matrix);
                                    self.text_matrix = self.text_line_matrix;
                                }
                                true
                            }
                            (b'T', b'm') => {
                                if fast_len >= 6 {
                                    let m = [
                                        fast_nums[0],
                                        fast_nums[1],
                                        fast_nums[2],
                                        fast_nums[3],
                                        fast_nums[4],
                                        fast_nums[5],
                                    ];
                                    self.text_matrix = m;
                                    self.text_line_matrix = m;
                                }
                                true
                            }
                            (b's', b'c') => {
                                if !self.type3_d0_mode {
                                    if fast_len > 0 {
                                        self.gstate.fill_color.clear();
                                        self.gstate
                                            .fill_color
                                            .extend_from_slice(&fast_nums[..fast_len]);
                                    }
                                    self.gstate.fill_pattern = None;
                                }
                                true
                            }
                            (b'W', b'*') => {
                                self.pending_clip = Some(FillRule::EvenOdd);
                                true
                            }
                            (b'c', b'm') => {
                                if fast_len >= 6 {
                                    let m = [
                                        fast_nums[0],
                                        fast_nums[1],
                                        fast_nums[2],
                                        fast_nums[3],
                                        fast_nums[4],
                                        fast_nums[5],
                                    ];
                                    if m.iter().all(|v| v.is_finite()) {
                                        self.gstate.ctm = mat_mul(m, self.gstate.ctm);
                                    }
                                }
                                true
                            }
                            _ => false,
                        };
                        if handled {
                            self.op_count += 1;
                            if self.depth > 0 {
                                self.form_op_count += 1;
                            }
                            if self.op_count > op_limit {
                                self.flush_pending_clip_fill();
                                return Err(PdfError::LimitExceeded(
                                    "content stream operator count",
                                ));
                            }
                            fast_len = 0;
                            fast_int_mask = 0;
                            pos += 2;
                            last_safe_pos = pos;
                            continue;
                        }
                    }
                }
            }

            // Slow path: general PDF token (strings, arrays, dicts, names, comments, other ops)
            let mut lex = Lexer::new(data, pos, self.limits);
            let pos_before = lex.pos;
            let Some(tok) = lex.read_content_token()? else {
                last_safe_pos = lex.pos;
                break;
            };
            match tok {
                ContentToken::Keyword(op_bytes) => {
                    self.op_count += 1;
                    if self.depth > 0 {
                        self.form_op_count += 1;
                    }
                    if self.op_count > op_limit {
                        self.flush_pending_clip_fill();
                        return Err(PdfError::LimitExceeded("content stream operator count"));
                    }
                    if op_bytes == b"BI" {
                        self.flush_pending_text();
                        self.flush_text_fill();
                        self.flush_text_knockout();
                        self.flush_cov_layer();
                        self.flush_pending_clip_fill();
                        self.handle_inline_image(&mut lex, resources)?;
                        operands.clear();
                        fast_len = 0;
                        fast_int_mask = 0;
                        pos = lex.pos;
                        last_safe_pos = pos;
                        continue;
                    }
                    if fast_len > 0 {
                        spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                        fast_len = 0;
                        fast_int_mask = 0;
                    }
                    if let Ok(op) = std::str::from_utf8(op_bytes) {
                        if matches!(op, "Tj" | "TJ" | "'" | "\"") {
                            self.prepare_text_knockout(data);
                        }
                        self.exec_op(op, operands, resources)?;
                        if op == "BT" {
                            self.begin_text_knockout(data, lex.pos);
                        }
                    }
                    operands.clear();
                    pos = lex.pos;
                    last_safe_pos = pos;
                }
                ContentToken::Int(v) => {
                    if fast_len > 0 {
                        spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                        fast_len = 0;
                        fast_int_mask = 0;
                    }
                    operands.push(PdfObject::Int(v));
                    if operands.len() > 4096 {
                        operands.drain(..2048);
                    }
                    pos = lex.pos;
                    last_safe_pos = pos;
                }
                ContentToken::Real(v) => {
                    if fast_len > 0 {
                        spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                        fast_len = 0;
                        fast_int_mask = 0;
                    }
                    operands.push(PdfObject::Real(v));
                    if operands.len() > 4096 {
                        operands.drain(..2048);
                    }
                    pos = lex.pos;
                    last_safe_pos = pos;
                }
                ContentToken::SimpleName(s) => {
                    if fast_len > 0 {
                        spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                        fast_len = 0;
                        fast_int_mask = 0;
                    }
                    operands.push(PdfObject::Name(s.to_owned()));
                    if operands.len() > 4096 {
                        operands.drain(..2048);
                    }
                    pos = lex.pos;
                    last_safe_pos = pos;
                }
                ContentToken::Token(other) => {
                    if let Token::Keyword(op) = other {
                        self.op_count += 1;
                        if self.op_count > op_limit {
                            self.flush_pending_clip_fill();
                            return Err(PdfError::LimitExceeded("content stream operator count"));
                        }
                        if fast_len > 0 {
                            spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                            fast_len = 0;
                            fast_int_mask = 0;
                        }
                        if matches!(op.as_str(), "Tj" | "TJ" | "'" | "\"") {
                            self.prepare_text_knockout(data);
                        }
                        self.exec_op(&op, operands, resources)?;
                        if op == "BT" {
                            self.begin_text_knockout(data, lex.pos);
                        }
                        operands.clear();
                        pos = lex.pos;
                        last_safe_pos = pos;
                    } else if let Ok(obj) = lex.parse_object_from_token(other, 0) {
                        if fast_len > 0 {
                            spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
                            fast_len = 0;
                            fast_int_mask = 0;
                        }
                        operands.push(obj);
                        if operands.len() > 4096 {
                            operands.drain(..2048);
                        }
                        pos = lex.pos;
                        last_safe_pos = pos;
                    } else if !eof {
                        last_safe_pos = pos_before;
                        break;
                    } else {
                        pos = lex.pos;
                        last_safe_pos = pos;
                    }
                }
            }
        }
        if fast_len > 0 {
            spill_fast_nums(&fast_nums, fast_int_mask, fast_len, operands);
        }
        Ok(last_safe_pos)
    }

    #[inline]
    fn flush_pending_clip_fill(&mut self) {
        if self.clip_batch.is_empty() && self.pending_clip_fill.is_none() {
            return;
        }
        self.flush_clip_batch(true);
    }

    fn flush_clip_batch(&mut self, flush_final_fill: bool) {
        if self.clip_batch.is_empty() && (!flush_final_fill || self.pending_clip_fill.is_none()) {
            return;
        }
        let ops = std::mem::take(&mut self.clip_batch);
        let chain = self.clip_fill_chain.take();
        if let Some(ref mut clip_arc) = self.gstate.clip {
            let shared = Arc::strong_count(clip_arc) > 1;
            if shared
                && self.gstate_stack.len() >= 1024
                && self.form_cache.clip_bytes >= 512 * 1024 * 1024
            {
                self.pending_clip_fill = None;
                return;
            }
            let chain_prev = chain
                .filter(|(_, weak)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(clip_arc)))
                .map(|(rgba, _)| rgba);
            let mut last_fill = self.pending_clip_fill.or(chain_prev);
            for op in &ops {
                match op {
                    ClipBatchOp::FillAll(rgba) => last_fill = Some(*rgba),
                    ClipBatchOp::ClearAll => last_fill = None,
                    ClipBatchOp::Intersect { .. } => {}
                }
            }
            let mask = Arc::make_mut(clip_arc);
            if shared {
                self.form_cache.clip_bytes =
                    self.form_cache.clip_bytes.saturating_add(mask.alpha.len());
            }
            mask.apply_clip_batch(
                self.pixmap,
                &ops,
                &mut self.pending_clip_fill,
                flush_final_fill,
                chain_prev,
            );
            self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
            self.clip_fill_chain = last_fill.map(|rgba| (rgba, Arc::downgrade(clip_arc)));
        } else {
            self.pending_clip_fill = None;
            self.clip_batch_bbox = [0; 4];
        }
    }

    fn exec_op(&mut self, op: &str, args: &[PdfObject], resources: &Dict) -> Result<()> {
        // Anything that may paint breaks the chain of full-clip fills; fills that do not take the
        // batched full-clip path break it in `paint_path`.
        if self.clip_fill_chain.is_some()
            && !matches!(
                op,
                "f" | "F" | "f*" | "n" | "W" | "W*" | "m" | "l" | "c" | "v" | "y" | "h" | "re" | "q" | "Q"
                    | "cm" | "gs" | "ri" | "i" | "w" | "J" | "j" | "M" | "d" | "g" | "G" | "rg" | "RG"
                    | "k" | "K" | "cs" | "CS" | "sc" | "SC" | "scn" | "SCN" | "BMC" | "BDC" | "EMC"
                    | "MP" | "DP"
            )
        {
            self.clip_fill_chain = None;
        }
        if self.cov_layer.is_some() && !op_keeps_cov_layer(op) {
            self.flush_cov_layer();
        } else if self.dot_layer.is_some() && (op == "n" || !op_keeps_cov_layer(op)) {
            self.flush_dot_layer();
        }
        // Operators that neither paint nor read the page may run before queued glyphs land.
        if !self.pending_text.is_empty()
            && !matches!(
                op,
                "Tc" | "Tw" | "Tz" | "TL" | "Tf" | "Ts" | "Td" | "TD" | "Tm" | "T*" | "Tj" | "TJ" | "'" | "\""
                    | "Tr" | "BT" | "ET" | "gs" | "g" | "G" | "rg" | "RG" | "k" | "K" | "cs" | "CS" | "sc"
                    | "SC" | "scn" | "SCN" | "w" | "J" | "j" | "M" | "d" | "ri" | "i" | "BMC" | "BDC"
                    | "EMC" | "MP" | "DP" | "BX" | "EX" | "cm" | "m" | "l" | "c" | "v" | "y" | "h" | "re"
                    | "q" | "Q" | "W" | "W*"
            )
        {
            self.flush_pending_text();
        }
        if !matches!(op, "Tc" | "Tw" | "Tz" | "TL" | "Tf" | "Ts" | "Td" | "TD" | "Tm" | "T*" | "Tj" | "TJ" | "'" | "\"") {
            self.flush_text_fill();
            // Ops that only set state can't paint between the glyphs of a knockout text object.
            if !matches!(
                op,
                "Tr" | "gs" | "g" | "G" | "rg" | "RG" | "k" | "K" | "cs" | "CS" | "sc" | "SC" | "scn" | "SCN" | "w" | "J" | "j" | "M" | "d" | "ri" | "i" | "BMC" | "BDC" | "EMC" | "MP" | "DP" | "BX" | "EX" | "cm" | "m" | "l" | "c" | "v" | "y" | "h" | "re"
            ) {
                self.flush_text_knockout();
            }
        }
        match op {
            // Marked content / Optional Content Layers (OCG / OCMD)
            "BMC" => {
                self.oc_stack.push(true);
            }
            "BDC" => {
                let mut visible = true;
                if args.len() >= 2 && args[0].as_name() == Some("OC") {
                    if let Some(prop_name) = args[1].as_name() {
                        if let Some(&cached) = self
                            .form_cache
                            .oc_cache
                            .get(&(self.res_scope, prop_name.to_owned()))
                        {
                            visible = cached;
                        } else {
                            if let Some(props) = resources
                                .get("Properties")
                                .and_then(|o| self.doc.resolve(o).ok())
                            {
                                if let Some(oc_obj) = props.dict_get(prop_name) {
                                    visible = self.doc.is_oc_visible(oc_obj);
                                }
                            }
                            if self.form_cache.oc_cache.len() < 4096 {
                                self.form_cache
                                    .oc_cache
                                    .insert((self.res_scope, prop_name.to_owned()), visible);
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
                self.type3_wx = args.first().and_then(|o| o.as_f64());
            }
            "d1" => {
                self.type3_saw_d0 = true;
                self.type3_d0_mode = true;
                self.type3_wx = args.first().and_then(|o| o.as_f64());
            }

            // Graphics state
            "q" => {
                self.flush_pending_clip_fill();
                if self.gstate_stack.len() >= self.limits.max_gstate_depth {
                    return Err(PdfError::LimitExceeded("graphics state stack depth"));
                }
                self.gstate_stack.push(self.gstate.clone());
            }
            "Q" => {
                self.flush_pending_clip_fill();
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
                            Arc::new(arr.iter().filter_map(|o| o.as_f64()).collect());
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
                        self.gstate.stroke_cs = self.device_cs(0, resources);
                        self.gstate.stroke_color.clear();
                        self.gstate.stroke_color.push(g);
                        self.gstate.stroke_pattern = None;
                    }
                }
            }
            "g" => {
                if !self.type3_d0_mode {
                    if let Some(g) = args.last().and_then(|o| o.as_f64()) {
                        self.gstate.fill_cs = self.device_cs(0, resources);
                        self.gstate.fill_color.clear();
                        self.gstate.fill_color.push(g);
                        self.gstate.fill_pattern = None;
                    }
                }
            }
            "RG" => {
                if !self.type3_d0_mode && args.len() >= 3 {
                    self.gstate.stroke_cs = self.device_cs(1, resources);
                    self.gstate.stroke_color.clear();
                    self.gstate
                        .stroke_color
                        .extend_from_slice(&[num(args, 0), num(args, 1), num(args, 2)]);
                    self.gstate.stroke_pattern = None;
                }
            }
            "rg" => {
                if !self.type3_d0_mode && args.len() >= 3 {
                    self.gstate.fill_cs = self.device_cs(1, resources);
                    self.gstate.fill_color.clear();
                    self.gstate
                        .fill_color
                        .extend_from_slice(&[num(args, 0), num(args, 1), num(args, 2)]);
                    self.gstate.fill_pattern = None;
                }
            }
            "K" => {
                if !self.type3_d0_mode && args.len() >= 4 {
                    self.gstate.stroke_cs = self.device_cs(2, resources);
                    self.gstate.stroke_color.clear();
                    self.gstate.stroke_color.extend_from_slice(&[
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                    ]);
                    self.gstate.stroke_pattern = None;
                }
            }
            "k" => {
                if !self.type3_d0_mode && args.len() >= 4 {
                    self.gstate.fill_cs = self.device_cs(2, resources);
                    self.gstate.fill_color.clear();
                    self.gstate.fill_color.extend_from_slice(&[
                        num(args, 0),
                        num(args, 1),
                        num(args, 2),
                        num(args, 3),
                    ]);
                    self.gstate.fill_pattern = None;
                }
            }
            "CS" => {
                if !self.type3_d0_mode {
                    if let Some(cs_obj) = args.last() {
                        if let Some(pat_base) = self.resolve_pattern_cs(cs_obj, resources) {
                            if let Some(base_cs) = pat_base {
                                self.gstate.stroke_color = base_cs.default_color();
                                self.gstate.stroke_cs = base_cs;
                            }
                            self.gstate.stroke_pattern = None;
                        } else {
                            let cs = match cs_obj.as_name() {
                                Some("DeviceGray") => self.device_cs(0, resources),
                                Some("DeviceRGB") => self.device_cs(1, resources),
                                Some("DeviceCMYK") => self.device_cs(2, resources),
                                _ => self.resolve_colorspace(cs_obj, resources, 0),
                            };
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
                        if let Some(pat_base) = self.resolve_pattern_cs(cs_obj, resources) {
                            if let Some(base_cs) = pat_base {
                                self.gstate.fill_color = base_cs.default_color();
                                self.gstate.fill_cs = base_cs;
                            }
                            self.gstate.fill_pattern = None;
                        } else {
                            let cs = match cs_obj.as_name() {
                                Some("DeviceGray") => self.device_cs(0, resources),
                                Some("DeviceRGB") => self.device_cs(1, resources),
                                Some("DeviceCMYK") => self.device_cs(2, resources),
                                _ => self.resolve_colorspace(cs_obj, resources, 0),
                            };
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
                        self.gstate.stroke_pattern_ctx = Some(self.capture_pattern(pat, resources));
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
                        self.gstate.fill_pattern_ctx = Some(self.capture_pattern(pat, resources));
                        self.gstate.fill_pattern = Some(pat.to_owned());
                    } else {
                        self.gstate.fill_pattern = None;
                    }
                }
            }

            // Text state & positioning
            "BT" => self.text_object_op(true),
            "ET" => self.text_object_op(false),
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
                    if let Some(name) = args[0].as_name() {
                        let af = self.resolve_named_font(name, resources);
                        self.gstate.active_font = Some(af);
                    }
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
                    let is_vert = match self.gstate.active_font.as_ref() {
                        Some(ActiveFont::Loaded(f)) => f.is_vertical,
                        _ => false,
                    };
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
                if self.text_collector.is_some() {
                    return Ok(());
                }
                self.flush_pending_clip_fill();
                if !self.is_hidden() {
                    if let Some(name) = args.last().and_then(|o| o.as_name()) {
                        self.draw_shading(name, resources);
                    }
                }
            }

            // XObjects (Form / Image)
            "Do" => {
                self.flush_pending_clip_fill();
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
        (0.05 / scale).clamp(1e-4, 2.0)
    }

    fn paint_path(
        &mut self,
        do_fill: bool,
        do_stroke: bool,
        rule: FillRule,
        resources: &Dict,
    ) -> Result<()> {
        if self.text_collector.is_some() {
            self.current_path.clear();
            self.pending_clip = None;
            return Ok(());
        }
        self.flush_pending_text();
        if self.current_path.is_empty() {
            self.pending_clip = None;
            return Ok(());
        }
        self.flush_text_knockout();
        let hidden = self.is_hidden();
        let clip_fill_chain = if do_fill || do_stroke { self.clip_fill_chain.take() } else { None };
        if self.cov_layer.is_some()
            && (do_fill || do_stroke)
            && (do_fill || self.gstate.stroke_pattern.is_some() || self.gstate.stroke.dash_array.is_empty())
        {
            self.flush_cov_only();
        }
        let mut path_dev_area: u64 = 0;
        if !hidden && (self.depth > 0 || (do_stroke && !do_fill)) && (do_fill || do_stroke) {
            if let Some(bb) = self.current_path.bounds() {
                let ctm = self.gstate.ctm;
                let pts = [
                    mat_transform_point(ctm, bb[0], bb[1]),
                    mat_transform_point(ctm, bb[2], bb[1]),
                    mat_transform_point(ctm, bb[2], bb[3]),
                    mat_transform_point(ctm, bb[0], bb[3]),
                ];
                let mut x0 = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                let mut y0 = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                let mut x1 = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                let mut y1 = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
                if do_stroke {
                    let pad = (self.gstate.stroke.width * ctm[0].hypot(ctm[1]).max(ctm[2].hypot(ctm[3]))).max(1.0);
                    x0 -= pad;
                    y0 -= pad;
                    x1 += pad;
                    y1 += pad;
                }
                let cx0 = x0.max(0.0).min(self.pixmap.width as f64);
                let cy0 = y0.max(0.0).min(self.pixmap.height as f64);
                let cx1 = x1.max(0.0).min(self.pixmap.width as f64);
                let cy1 = y1.max(0.0).min(self.pixmap.height as f64);
                if cx1 > cx0 && cy1 > cy0 {
                    path_dev_area = ((cx1 - cx0) * (cy1 - cy0)).ceil() as u64;
                    if self.depth > 0 {
                        let (fx0, fy0, fx1, fy1) = if let Some(ref c) = self.gstate.clip {
                            (
                                cx0.max(c.bx0 as f64),
                                cy0.max(c.by0 as f64),
                                cx1.min(c.bx1 as f64),
                                cy1.min(c.by1 as f64),
                            )
                        } else {
                            (cx0, cy0, cx1, cy1)
                        };
                        let clipped_area = if fx1 > fx0 && fy1 > fy0 {
                            ((fx1 - fx0) * (fy1 - fy0)).ceil() as u64
                        } else {
                            0
                        };
                        let over = self.form_cache.form_over.max(1.0);
                        let device_area = (clipped_area as f64 / (over * over)).ceil() as u64;
                        // Opaque Normal-blend paint is a cheap overwrite; blending, translucency,
                        // soft masks and group compositing cost far more per pixel.
                        let opaque = (!do_fill || self.gstate.fill_alpha >= 0.999)
                            && (!do_stroke || self.gstate.stroke_alpha >= 0.999);
                        let cheap = opaque
                            && self.gstate.blend_mode == BlendMode::Normal
                            && self.gstate.smask.is_none()
                            && self.group_alpha.is_none()
                            && !self.knockout;
                        let weight = if cheap { 1 } else { COSTLY_FORM_PIXEL_WEIGHT };
                        self.form_pixels =
                            self.form_pixels.saturating_add(device_area.max(1).saturating_mul(weight));
                    }
                }
            }
        }
        if !hidden && do_stroke && !do_fill && self.pending_clip.is_none() {
            let scale = self.gstate.ctm[0].hypot(self.gstate.ctm[1]).max(self.gstate.ctm[2].hypot(self.gstate.ctm[3]));
            if self.gstate.stroke.width * scale > 64.0 && path_dev_area > 0 {
                self.form_cache.wide_stroke_draws = self.form_cache.wide_stroke_draws.saturating_add(1);
                // Solid opaque Normal-blend strokes overwrite; translucent, blended or dashed
                // ones cost ~10x.
                let cheap = self.gstate.stroke_alpha >= 0.999
                    && self.gstate.stroke.dash_array.is_empty()
                    && self.gstate.blend_mode == BlendMode::Normal
                    && self.gstate.smask.is_none();
                let weighted = path_dev_area.saturating_mul(if cheap { 1 } else { 10 });
                self.form_cache.wide_stroke_pixels =
                    self.form_cache.wide_stroke_pixels.saturating_add(weighted);
                if self.form_cache.wide_stroke_draws >= 500
                    && self.form_cache.wide_stroke_pixels >= 4_000_000_000
                {
                    self.current_path.clear();
                    return Ok(());
                }
            }
        }

        // Zero-allocation fast path for zero-length or sub-pixel round-cap strokes
        // (`x y m h S` / `x y m x y l S`), e.g. AutoCAD hatch point clouds (`helipuerto` 26M dots):
        // bypasses path cloning, polygon approximation, and scanline edge building completely.
        if !hidden
            && !do_fill
            && do_stroke
            && self.pending_clip.is_none()
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.stroke_pattern.is_none()
            && !self.gstate.stroke_cs.is_none()
            && self.gstate.stroke.cap == LineCap::Round
            && self.gstate.stroke.dash_array.is_empty()
            && self.gstate.smask.is_none()
            && self.current_path.subpath_count() <= 8
        {
            let ctm = self.gstate.ctm;
            let sx = ctm[0].hypot(ctm[1]);
            let sy = ctm[2].hypot(ctm[3]);
            // Only use circular splat when CTM is nearly isotropic (no heavy skew/anisotropy).
            let max_s = sx.max(sy);
            let min_s = sx.min(sy);
            let dot = (ctm[0] * ctm[2] + ctm[1] * ctm[3]).abs();
            if min_s > 1e-12 && max_s <= min_s * 1.05 && dot <= 1e-3 * sx * sy {
                let scale = (sx * sy).sqrt();
                let short_thresh = 0.05 / scale;
                let all_tiny_dots = self.current_path.iter_subpaths().all(|(pts, closed)| {
                    (pts.len() == 1 && closed)
                        || (pts.len() == 2
                            && (pts[0].0 - pts[1].0).abs() <= short_thresh
                            && (pts[0].1 - pts[1].1).abs() <= short_thresh)
                });
                if all_tiny_dots {
                    let (dev_w, subpx_alpha) = if self.gstate.stroke.width <= 0.0 {
                        (1.0, 1.0f32)
                    } else {
                        let dw = self.gstate.stroke.width * scale;
                        if dw < 0.5 {
                            (0.5, (dw / 0.5).clamp(0.1, 1.0) as f32)
                        } else {
                            (dw.min(16_000.0), 1.0f32)
                        }
                    };
                    let r_dev = dev_w * 0.5;
                    // Marks at least one sample apart wide join the sample-exact dot layer.
                    let r_true = self.gstate.stroke.width * scale * 0.5;
                    if (0.0625..=2.0).contains(&r_true) {
                        self.flush_pending_clip_fill();
                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        let path = std::mem::take(&mut self.current_path);
                        let queued = self.try_dot_layer(rgb, self.gstate.stroke_alpha, |layer| {
                            for (pts, _) in path.iter_subpaths() {
                                let (ux, uy) = if pts.len() == 2 {
                                    ((pts[0].0 + pts[1].0) * 0.5, (pts[0].1 + pts[1].1) * 0.5)
                                } else {
                                    pts[0]
                                };
                                let (cx, cy) = mat_transform_point(ctm, ux, uy);
                                layer.add_disk(cx, cy, r_true);
                            }
                        });
                        self.current_path = path;
                        if queued {
                            self.current_path.clear();
                            return Ok(());
                        }
                    }
                    if r_dev <= 8.0 {
                        self.flush_pending_clip_fill();
                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        let eff_alpha = self.gstate.stroke_alpha * subpx_alpha;
                        let clip_ref = self.gstate.clip.as_deref();
                        for (pts, _) in self.current_path.iter_subpaths() {
                            let (ux, uy) = if pts.len() == 2 {
                                ((pts[0].0 + pts[1].0) * 0.5, (pts[0].1 + pts[1].1) * 0.5)
                            } else {
                                pts[0]
                            };
                            let (cx, cy) = mat_transform_point(ctm, ux, uy);
                            self.pixmap.splat_round_dot(
                                cx,
                                cy,
                                r_dev,
                                rgb,
                                eff_alpha,
                                self.gstate.blend_mode,
                                clip_ref,
                            );
                        }
                        self.current_path.clear();
                        return Ok(());
                    }
                }
            }
        }

        // Zero-allocation fast path for small axis-aligned filled rectangles (`x y w h re f` or
        // 4-corner `m l l l h f`), e.g. AutoCAD hatch squares (`helipuerto`) or 1M buildings (`abismo`).
        if !hidden
            && do_fill
            && !do_stroke
            && self.pending_clip.is_none()
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none()
            && self.gstate.smask.is_none()
            && self.current_path.subpath_count() == 1
        {
            let ctm = self.gstate.ctm;
            let axis_aligned = (ctm[1].abs() < 1e-9 && ctm[2].abs() < 1e-9)
                || (ctm[0].abs() < 1e-9 && ctm[3].abs() < 1e-9);
            if axis_aligned {
                let pts = self.current_path.subpath_points(0);
                let m = if pts.len() == 4 {
                    4
                } else if pts.len() == 5
                    && (pts[0].0 - pts[4].0).abs() < 1e-6
                    && (pts[0].1 - pts[4].1).abs() < 1e-6
                {
                    4
                } else {
                    0
                };
                if m == 4 {
                    let is_rect = (0..4).all(|i| {
                        let a = pts[i];
                        let b = pts[(i + 1) & 3];
                        (a.0 - b.0).abs() < 1e-6 || (a.1 - b.1).abs() < 1e-6
                    });
                    if is_rect {
                        let mut dx0 = f64::INFINITY;
                        let mut dy0 = f64::INFINITY;
                        let mut dx1 = f64::NEG_INFINITY;
                        let mut dy1 = f64::NEG_INFINITY;
                        for &(ux, uy) in &pts[..4] {
                            let (px, py) = mat_transform_point(ctm, ux, uy);
                            dx0 = dx0.min(px);
                            dy0 = dy0.min(py);
                            dx1 = dx1.max(px);
                            dy1 = dy1.max(py);
                        }
                        if (dx1 - dx0) <= 32.0 && (dy1 - dy0) <= 32.0 {
                            self.flush_pending_clip_fill();
                            let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                            let side = (dx1 - dx0).min(dy1 - dy0);
                            if (0.125..=2.0).contains(&side)
                                && (dx1 - dx0).max(dy1 - dy0) <= 2.0
                                && self.try_dot_layer(rgb, self.gstate.fill_alpha, |layer| {
                                    layer.add_rect(dx0, dy0, dx1, dy1)
                                })
                            {
                                self.current_path.clear();
                                return Ok(());
                            }
                            if (dx1 - dx0) < 0.35 && (dy1 - dy0) < 0.35 {
                                let cx = (dx0 + dx1) * 0.5;
                                let cy = (dy0 + dy1) * 0.5;
                                let hw = ((dx1 - dx0) * 0.5).max(0.15);
                                let hh = ((dy1 - dy0) * 0.5).max(0.15);
                                dx0 = cx - hw;
                                dx1 = cx + hw;
                                dy0 = cy - hh;
                                dy1 = cy + hh;
                            }
                            self.pixmap.splat_rect(
                                dx0,
                                dy0,
                                dx1,
                                dy1,
                                rgb,
                                self.gstate.fill_alpha,
                                self.gstate.blend_mode,
                                self.gstate.clip.as_deref(),
                            );
                            self.current_path.clear();
                            return Ok(());
                        }
                    }
                }
            }
        }

        self.flush_dot_layer();

        // Fast exact analytical box-coverage path for single-segment axis-aligned strokes
        // (e.g. table rules, underlines, and `guiones` subpixel-dashed horizontal/vertical lines).
        if !hidden
            && !do_fill
            && do_stroke
            && self.pending_clip.is_none()
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.stroke_pattern.is_none()
            && !self.gstate.stroke_cs.is_none()
            && self.gstate.smask.is_none()
            && self.gstate.stroke.cap != LineCap::Round
            && self.current_path.subpath_count() == 1
        {
            let sp_pts = self.current_path.subpath_points(0);
            if !self.current_path.subpath_closed(0) && sp_pts.len() == 2 {
                let p0 = sp_pts[0];
                let p1 = sp_pts[1];
                let ux = p1.0 - p0.0;
                let uy = p1.1 - p0.1;
                let ulen = ux.hypot(uy);
                if ulen >= 1e-9 {
                    let ctm = self.gstate.ctm;
                    let sx = ctm[0].hypot(ctm[1]);
                    let sy = ctm[2].hypot(ctm[3]);
                    let scale = (sx * sy).sqrt().max(1e-12);
                    let (q0x, q0y) = mat_transform_point(ctm, p0.0, p0.1);
                    let (q1x, q1y) = mat_transform_point(ctm, p1.0, p1.1);
                    let dev_axis = (q0x - q1x).abs() < 1e-9 || (q0y - q1y).abs() < 1e-9;
                    let (user_w, subpx_alpha) = if self.gstate.stroke.width <= 0.0 {
                        (1.0 / scale, 1.0f32)
                    } else {
                        let dw = self.gstate.stroke.width * scale;
                        if dw < 0.5 && !dev_axis {
                            (0.5 / scale, (dw / 0.5).clamp(0.1, 1.0) as f32)
                        } else {
                            (self.gstate.stroke.width.min(16_000.0 / scale), 1.0f32)
                        }
                    };
                    let dash_alpha_opt: Option<f32> = if self.gstate.stroke.dash_array.is_empty()
                        || !self.gstate.stroke.dash_array.iter().any(|&d| d > 0.0)
                    {
                        Some(1.0)
                    } else {
                        let mut pat_sum = 0.0;
                        let odd = self.gstate.stroke.dash_array.len() % 2 == 1;
                        for &d in self.gstate.stroke.dash_array.iter() {
                            pat_sum += d.max(0.0);
                        }
                        let period_u = if odd { pat_sum * 2.0 } else { pat_sum };
                        if period_u > 0.0 && period_u * scale < 0.5 {
                            let cap_ext = match self.gstate.stroke.cap {
                                LineCap::Butt => 0.0,
                                LineCap::Square | LineCap::Round => user_w,
                            };
                            let mut eff_off = 0.0;
                            let n_d = self.gstate.stroke.dash_array.len();
                            let rep = if odd { n_d * 2 } else { n_d };
                            for i in 0..rep {
                                if i % 2 == 1 {
                                    let d = self.gstate.stroke.dash_array[i % n_d].max(0.0);
                                    eff_off += (d - cap_ext).max(0.0);
                                }
                            }
                            Some(((period_u - eff_off) / period_u).clamp(0.0, 1.0) as f32)
                        } else {
                            None
                        }
                    };
                    if let Some(da) = dash_alpha_opt {
                        let half_w = user_w * 0.5;
                        let inv_l = half_w / ulen;
                        let nx = -uy * inv_l;
                        let ny = ux * inv_l;
                        let (ex, ey) = if self.gstate.stroke.cap == LineCap::Square {
                            (ux * inv_l, uy * inv_l)
                        } else {
                            (0.0, 0.0)
                        };
                        let q0 = mat_transform_point(ctm, p0.0 - ex + nx, p0.1 - ey + ny);
                        let q1 = mat_transform_point(ctm, p1.0 + ex + nx, p1.1 + ey + ny);
                        let q2 = mat_transform_point(ctm, p1.0 + ex - nx, p1.1 + ey - ny);
                        let q3 = mat_transform_point(ctm, p0.0 - ex - nx, p0.1 - ey - ny);
                        let axis_rect = ((q0.0 - q1.0).abs() < 1e-6 || (q0.1 - q1.1).abs() < 1e-6)
                            && ((q1.0 - q2.0).abs() < 1e-6 || (q1.1 - q2.1).abs() < 1e-6)
                            && ((q2.0 - q3.0).abs() < 1e-6 || (q2.1 - q3.1).abs() < 1e-6)
                            && ((q3.0 - q0.0).abs() < 1e-6 || (q3.1 - q0.1).abs() < 1e-6);
                        if axis_rect {
                            let rx0 = q0.0.min(q1.0).min(q2.0).min(q3.0);
                            let ry0 = q0.1.min(q1.1).min(q2.1).min(q3.1);
                            let rx1 = q0.0.max(q1.0).max(q2.0).max(q3.0);
                            let ry1 = q0.1.max(q1.1).max(q2.1).max(q3.1);
                            self.flush_pending_clip_fill();
                            let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                            let a = self.gstate.stroke_alpha * subpx_alpha * da;
                            if da < 0.999 && self.gstate.blend_mode == BlendMode::Normal {
                                let mut rp = Path::new();
                                rp.move_to(rx0, ry0);
                                let _ = rp.line_to(rx1, ry0, self.limits);
                                let _ = rp.line_to(rx1, ry1, self.limits);
                                let _ = rp.line_to(rx0, ry1, self.limits);
                                rp.close();
                                let clip = self.gstate.clip.clone();
                                if self.try_cov_layer_stroke(&rp, rgb, a, clip.as_deref()) {
                                    self.current_path.clear();
                                    return Ok(());
                                }
                            }
                            self.flush_cov_layer();
                            self.pixmap.splat_rect(
                                rx0,
                                ry0,
                                rx1,
                                ry1,
                                rgb,
                                self.gstate.stroke_alpha * subpx_alpha * da,
                                self.gstate.blend_mode,
                                self.gstate.clip.as_deref(),
                            );
                            self.current_path.clear();
                            return Ok(());
                        }
                    }
                }
            }
        }

        // Direct zero-`Subpath`-alloc stroke fast path for massive thin vector paths
        // (e.g. `abismo` quadtree with > 1M stroked rectangles in one path): skips building
        // millions of join/cap `Subpath` allocations and rasterizes edges directly in parallel.
        if !hidden
            && !do_fill
            && do_stroke
            && self.pending_clip.is_none()
            && self.gstate.stroke_pattern.is_none()
            && !self.gstate.stroke_cs.is_none()
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.current_path.subpath_count() >= 10_000
        {
            let ctm = self.gstate.ctm;
            let sx = ctm[0].hypot(ctm[1]);
            let sy = ctm[2].hypot(ctm[3]);
            let scale = (sx * sy).sqrt().max(1e-12);
            let (user_w, subpx_alpha) = if self.gstate.stroke.width <= 0.0 {
                (1.0 / scale, 1.0f32)
            } else {
                let dw = self.gstate.stroke.width * scale;
                if dw < 0.5 {
                    (0.5 / scale, (dw / 0.5).clamp(0.1, 1.0) as f32)
                } else {
                    (self.gstate.stroke.width.min(16_000.0 / scale), 1.0f32)
                }
            };
            let dash_alpha_opt: Option<f32> = if self.gstate.stroke.dash_array.is_empty()
                || !self.gstate.stroke.dash_array.iter().any(|&d| d > 0.0)
            {
                Some(1.0)
            } else {
                let mut pat: Vec<f64> = self
                    .gstate
                    .stroke
                    .dash_array
                    .iter()
                    .map(|&d| d.max(0.0))
                    .collect();
                if pat.len() % 2 == 1 {
                    let cp = pat.clone();
                    pat.extend(cp);
                }
                let period_u: f64 = pat.iter().sum();
                if period_u > 0.0 && period_u * scale < 0.5 {
                    let cap_ext = match self.gstate.stroke.cap {
                        LineCap::Butt => 0.0,
                        LineCap::Square | LineCap::Round => user_w,
                    };
                    let mut eff_off = 0.0;
                    for (i, &d) in pat.iter().enumerate() {
                        if i % 2 == 1 {
                            eff_off += (d - cap_ext).max(0.0);
                        }
                    }
                    Some(((period_u - eff_off) / period_u).clamp(0.0, 1.0) as f32)
                } else {
                    None
                }
            };
            if let Some(da) = dash_alpha_opt {
                if user_w * scale <= 2.5 {
                    self.flush_pending_clip_fill();
                    self.flush_cov_layer();
                    let eff_clip = self.effective_clip();
                    let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                    self.pixmap.stroke_thin_path_direct(
                        &self.current_path,
                        ctm,
                        user_w * 0.5,
                        rgb,
                        self.gstate.stroke_alpha * subpx_alpha * da,
                        self.gstate.blend_mode,
                        eff_clip.as_deref(),
                        self.knockout,
                    );
                    self.current_path.clear();
                    return Ok(());
                }
            }
        }

        // Fast zero-`dev_path`-alloc deferred opaque full-clip fill (`cebolla`):
        // check `path_covers_rect_transformed` BEFORE transforming `current_path`.
        if !hidden
            && do_fill
            && !do_stroke
            && self.pending_clip.is_none()
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none()
            && self.gstate.smask.is_none()
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.blend_mode == BlendMode::Normal
            && self.gstate.fill_alpha >= 0.999
        {
            if let Some(ref clip_arc) = self.gstate.clip {
                if self.clip_batch.is_empty() {
                    self.clip_batch_bbox = [
                        clip_arc.bx0,
                        clip_arc.by0,
                        clip_arc.bx1,
                        clip_arc.by1,
                    ];
                }
                let [bx0, by0, bx1, by1] = self.clip_batch_bbox;
                if bx0 >= bx1 || by0 >= by1 {
                    self.pending_clip_fill = None;
                    self.current_path.clear();
                    return Ok(());
                }
                if crate::raster::path_covers_rect_transformed(
                    &self.current_path,
                    self.gstate.ctm,
                    bx0 as f64,
                    by0 as f64,
                    bx1 as f64,
                    by1 as f64,
                ) {
                    let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                    let rgba = [
                        (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        255u8,
                    ];
                    self.clip_fill_chain = clip_fill_chain;
                    self.clip_batch.push(ClipBatchOp::FillAll(rgba));
                    if self.clip_batch.len() >= 8192 {
                        self.flush_clip_batch(false);
                    }
                    self.current_path.clear();
                    return Ok(());
                }
            }
        }

        // Fast zero-`dev_path`-alloc pure clip (`W n` / `W* n`)
        if !do_fill && !do_stroke {
            if let Some(clip_rule) = self.pending_clip.take() {
                self.apply_clip_path_transformed(clip_rule);
            }
            self.current_path.clear();
            return Ok(());
        }

        // Zero-heap-allocation stack rasterizer for small single-subpath filled polygons
        // (<= 32 verts, <= 16×16 device px, or off-screen): avoids 5 malloc/free per polygon (`abismo`).
        if !hidden
            && do_fill
            && !do_stroke
            && self.pending_clip.is_none()
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none()
            && self.gstate.smask.is_none()
            && self.current_path.subpath_count() == 1
            && self.current_path.subpath_points(0).len() <= 32
        {
            self.flush_pending_clip_fill();
            let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            if self.pixmap.splat_small_poly(
                self.current_path.subpath_points(0),
                self.gstate.ctm,
                rule,
                rgb,
                self.gstate.fill_alpha,
                self.gstate.blend_mode,
                self.gstate.clip.as_deref(),
            ) {
                self.current_path.clear();
                return Ok(());
            }
        }

        // Fast zero-`dev_path`-alloc path for large solid fills (`abismo`, `ovillo` with
        // thousands/millions of vertices): builds clipped device-space edges directly.
        if !hidden
            && do_fill
            && !do_stroke
            && self.pending_clip.is_none()
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none()
            && self.gstate.smask.is_none()
            && self.current_path.total_points() >= 512
        {
            self.flush_pending_clip_fill();
            let eff_clip = self.effective_clip();
            let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            self.pixmap.fill_path_transformed(
                &self.current_path,
                self.gstate.ctm,
                rule,
                rgb,
                self.gstate.fill_alpha,
                self.gstate.blend_mode,
                eff_clip.as_deref(),
                self.knockout,
                self.group_backdrop.as_deref(),
                self.group_alpha.as_deref_mut(),
                self.group_shape.as_deref_mut(),
            );
            self.current_path.clear();
            return Ok(());
        }

        let dev_path = self.current_path.transform(self.gstate.ctm);

        if !hidden && (do_fill || do_stroke) {
            let do_fill =
                do_fill && (self.gstate.fill_pattern.is_some() || !self.gstate.fill_cs.is_none());
            let do_stroke = do_stroke
                && (self.gstate.stroke_pattern.is_some() || !self.gstate.stroke_cs.is_none());

            if do_fill || do_stroke {
                self.flush_pending_clip_fill();
            }
            let eff_clip = self.effective_clip();
            // Fill + stroke (`B`/`B*`/`b`/`b*`) with alpha < 1 or non-Normal blend mode is
            // rendered as a single knockout object per ISO 32000 §11.7.4.4 (`relleno_trazo`).
            if do_fill
                && do_stroke
                && self.gstate.fill_pattern.is_none()
                && self.gstate.stroke_pattern.is_none()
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
                        (self.pixmap.width, self.pixmap.height),
                        &self.gstate.stroke,
                        self.limits,
                    ) {
                        let stroke_rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        let dash_clip = if dash_alpha < 0.999 {
                            ClipMask::full(self.pixmap.width, self.pixmap.height).map(|mut cm| {
                                let v = (dash_alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                                cm.alpha = vec![
                                    v;
                                    (self.pixmap.width as usize) * (self.pixmap.height as usize)
                                ];
                                cm.rect_f = None;
                                cm
                            })
                        } else {
                            None
                        };
                        ko.fill_path_knockout(
                            &outline,
                            FillRule::NonZero,
                            stroke_rgb,
                            self.gstate.stroke_alpha,
                            BlendMode::Normal,
                            dash_clip.as_ref(),
                            true,
                        );
                    }
                    self.pixmap.composite_over_at_ex(
                        &ko,
                        0,
                        0,
                        1.0,
                        self.gstate.blend_mode,
                        eff_clip.as_deref(),
                        self.knockout,
                        self.group_backdrop.as_deref(),
                        None,
                        self.group_alpha.as_deref_mut(),
                        self.group_shape.as_deref_mut(),
                    );
                }
            } else {
                if do_fill {
                    if let Some(pat_name) = self.gstate.fill_pattern.clone() {
                        let mut pat_clip = eff_clip
                            .as_deref()
                            .cloned()
                            .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                        if let Some(ref mut cm) = pat_clip {
                            let used_rect = if cm.is_rect_only() {
                                if let Some([rx0, ry0, rx1, ry1]) =
                                    path_as_axis_rect_transformed(&dev_path, IDENTITY_MAT)
                                {
                                    cm.intersect_axis_rect(rx0, ry0, rx1, ry1)
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if !used_rect {
                                cm.intersect_path(&dev_path, rule);
                            }
                            self.paint_pattern(&pat_name, resources, cm, self.gstate.fill_alpha, false);
                        }
                    } else {
                        let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                        self.pixmap.fill_path_ex(
                            &dev_path,
                            rule,
                            rgb,
                            self.gstate.fill_alpha,
                            self.gstate.blend_mode,
                            eff_clip.as_deref(),
                            self.knockout,
                            self.group_backdrop.as_deref(),
                            self.group_alpha.as_deref_mut(),
                            self.group_shape.as_deref_mut(),
                        );
                    }
                }
                if do_stroke {
                    let (outline, dash_alpha) = stroke_to_path(
                        &self.current_path,
                        self.gstate.ctm,
                        (self.pixmap.width, self.pixmap.height),
                        &self.gstate.stroke,
                        self.limits,
                    )?;
                    if let Some(pat_name) = self.gstate.stroke_pattern.clone() {
                        let mut pat_clip = eff_clip
                            .as_deref()
                            .cloned()
                            .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                        if let Some(ref mut cm) = pat_clip {
                            let used_rect = if cm.is_rect_only() {
                                if let Some([rx0, ry0, rx1, ry1]) =
                                    path_as_axis_rect_transformed(&outline, IDENTITY_MAT)
                                {
                                    cm.intersect_axis_rect(rx0, ry0, rx1, ry1)
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if !used_rect {
                                cm.intersect_path(&outline, FillRule::NonZero);
                            }
                            self.paint_pattern(
                                &pat_name,
                                resources,
                                cm,
                                self.gstate.stroke_alpha * dash_alpha,
                                true,
                            );
                        }
                    } else {
                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                        let clip = eff_clip.clone();
                        if dash_alpha < 0.999
                            && self.try_cov_layer_stroke(&outline, rgb, self.gstate.stroke_alpha * dash_alpha, clip.as_deref())
                        {
                            self.current_path.clear();
                            if let Some(clip_rule) = self.pending_clip.take() {
                                self.apply_clip_path(&dev_path, clip_rule);
                            }
                            return Ok(());
                        }
                        self.flush_cov_layer();
                        self.pixmap.fill_path_ex(
                            &outline,
                            FillRule::NonZero,
                            rgb,
                            self.gstate.stroke_alpha * dash_alpha,
                            self.gstate.blend_mode,
                            eff_clip.as_deref(),
                            self.knockout,
                            self.group_backdrop.as_deref(),
                            self.group_alpha.as_deref_mut(),
                            self.group_shape.as_deref_mut(),
                        );
                    }
                }
            }
        }

        if let Some(clip_rule) = self.pending_clip.take() {
            self.apply_clip_path(&dev_path, clip_rule);
            // An opaque solid fill of the path that also becomes the clip (`W f`, `W* f*`) painted
            // exactly the samples of the new clip, so it starts a chain of full-clip fills.
            if !hidden
                && do_fill
                && !do_stroke
                && clip_rule == rule
                && self.gstate.fill_pattern.is_none()
                && !self.gstate.fill_cs.is_none()
                && self.gstate.smask.is_none()
                && !self.knockout
                && self.group_alpha.is_none()
                && self.group_shape.is_none()
                && self.gstate.blend_mode == BlendMode::Normal
                && self.gstate.fill_alpha >= 0.999
            {
                if let Some(ref clip_arc) = self.gstate.clip {
                    let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                    let rgba = [
                        (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        255u8,
                    ];
                    self.clip_fill_chain = Some((rgba, Arc::downgrade(clip_arc)));
                }
            }
        }
        self.current_path.clear();
        Ok(())
    }

    fn apply_clip_path_transformed(&mut self, rule: FillRule) {
        if self.text_collector.is_some() {
            return;
        }
        let w = self.pixmap.width as usize;
        let h = self.pixmap.height as usize;
        if self.clip_batch.is_empty() {
            if let Some([rx0, ry0, rx1, ry1]) =
                path_as_axis_rect_transformed(&self.current_path, self.gstate.ctm)
            {
                if self.gstate.clip.is_none() {
                    if rx0 <= 0.0 && ry0 <= 0.0 && rx1 >= w as f64 && ry1 >= h as f64 {
                        return;
                    }
                    let mask = ClipMask::from_rect(
                        self.pixmap.width,
                        self.pixmap.height,
                        rx0,
                        ry0,
                        rx1,
                        ry1,
                    );
                    self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
                    self.gstate.clip = Some(Arc::new(mask));
                    return;
                } else if self.gstate.clip.as_ref().is_some_and(|c| c.is_rect_only()) {
                    if let Some(ref mut clip_arc) = self.gstate.clip {
                        let mask = Arc::make_mut(clip_arc);
                        mask.intersect_axis_rect(rx0, ry0, rx1, ry1);
                        self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
                        return;
                    }
                }
            }
        }
        if self.gstate.clip.is_none() {
            let Some(mask) = ClipMask::full(self.pixmap.width, self.pixmap.height) else {
                return;
            };
            self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
            self.gstate.clip = Some(Arc::new(mask));
        } else if self.clip_batch.is_empty() {
            if let Some(ref mask) = self.gstate.clip {
                self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
            }
        }
        let [bx0, by0, bx1, by1] = self.clip_batch_bbox;
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        match ClipMask::build_batch_intersect_transformed(
            &self.current_path,
            self.gstate.ctm,
            rule,
            w,
            h,
            by0,
            by1,
        ) {
            Some(op) => {
                if let ClipBatchOp::Intersect {
                    py_min,
                    py_max,
                    px_min,
                    px_max,
                    ..
                } = &op
                {
                    let nx0 = bx0.max(*px_min);
                    let nx1 = bx1.min(*px_max);
                    let ny0 = by0.max(*py_min);
                    let ny1 = by1.min(*py_max);
                    if nx0 >= nx1 || ny0 >= ny1 {
                        self.clip_batch.push(ClipBatchOp::ClearAll);
                        self.clip_batch_bbox = [0; 4];
                        self.flush_clip_batch(false);
                        return;
                    }
                    self.clip_batch_bbox = [nx0, ny0, nx1, ny1];
                }
                self.clip_batch.push(op);
                if self.clip_batch.len() >= 8192 {
                    self.flush_clip_batch(false);
                }
            }
            None => {
                self.clip_batch.push(ClipBatchOp::ClearAll);
                self.clip_batch_bbox = [0; 4];
                self.flush_clip_batch(false);
            }
        }
    }

    fn apply_clip_path(&mut self, dev_path: &Path, rule: FillRule) {
        if self.text_collector.is_some() {
            return;
        }
        let w = self.pixmap.width as usize;
        let h = self.pixmap.height as usize;
        if self.clip_batch.is_empty() {
            if let Some([rx0, ry0, rx1, ry1]) =
                path_as_axis_rect_transformed(dev_path, IDENTITY_MAT)
            {
                if self.gstate.clip.is_none() {
                    if rx0 <= 0.0 && ry0 <= 0.0 && rx1 >= w as f64 && ry1 >= h as f64 {
                        return;
                    }
                    let mask = ClipMask::from_rect(
                        self.pixmap.width,
                        self.pixmap.height,
                        rx0,
                        ry0,
                        rx1,
                        ry1,
                    );
                    self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
                    self.gstate.clip = Some(Arc::new(mask));
                    return;
                } else if self.gstate.clip.as_ref().is_some_and(|c| c.is_rect_only()) {
                    if let Some(ref mut clip_arc) = self.gstate.clip {
                        let mask = Arc::make_mut(clip_arc);
                        mask.intersect_axis_rect(rx0, ry0, rx1, ry1);
                        self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
                        return;
                    }
                }
            }
        }
        if self.gstate.clip.is_none() {
            let Some(mask) = ClipMask::full(self.pixmap.width, self.pixmap.height) else {
                return;
            };
            self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
            self.gstate.clip = Some(Arc::new(mask));
        } else if self.clip_batch.is_empty() {
            if let Some(ref mask) = self.gstate.clip {
                self.clip_batch_bbox = [mask.bx0, mask.by0, mask.bx1, mask.by1];
            }
        }
        let [bx0, by0, bx1, by1] = self.clip_batch_bbox;
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        match ClipMask::build_batch_intersect(dev_path, rule, w, h, by0, by1) {
            Some(op) => {
                if let ClipBatchOp::Intersect {
                    py_min,
                    py_max,
                    px_min,
                    px_max,
                    ..
                } = &op
                {
                    let nx0 = bx0.max(*px_min);
                    let nx1 = bx1.min(*px_max);
                    let ny0 = by0.max(*py_min);
                    let ny1 = by1.min(*py_max);
                    if nx0 >= nx1 || ny0 >= ny1 {
                        self.clip_batch.push(ClipBatchOp::ClearAll);
                        self.clip_batch_bbox = [0; 4];
                        self.flush_clip_batch(false);
                        return;
                    }
                    self.clip_batch_bbox = [nx0, ny0, nx1, ny1];
                }
                self.clip_batch.push(op);
                if self.clip_batch.len() >= 8192 {
                    self.flush_clip_batch(false);
                }
            }
            None => {
                self.clip_batch.push(ClipBatchOp::ClearAll);
                self.clip_batch_bbox = [0; 4];
                self.flush_clip_batch(false);
            }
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
        if let Some(tk) = d.get("TK").and_then(|o| o.as_bool()) {
            self.gstate.text_knockout = tk;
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
                        Arc::new(arr.iter().filter_map(|o| o.as_f64()).collect());
                }
                if let Some(phase) = dash[1].as_f64() {
                    self.gstate.stroke.dash_phase = phase;
                }
            }
        }
        if let Some(font_obj) = d.get("Font") {
            if let Ok(PdfObject::Array(arr)) = self.doc.resolve(font_obj) {
                if !arr.is_empty() {
                    let af = if arr[0].as_ref().is_none() {
                        let key = format!("\0gs:{name}");
                        if let Some(cached) = self
                            .named_font_cache
                            .get(&self.res_scope)
                            .and_then(|m| m.get(&key))
                        {
                            cached.clone()
                        } else {
                            let loaded = self.resolve_font_object(&arr[0], resources);
                            let map = self.named_font_cache.entry(self.res_scope).or_default();
                            if map.len() < 16_384 {
                                map.insert(key, loaded.clone());
                            }
                            loaded
                        }
                    } else {
                        self.resolve_font_object(&arr[0], resources)
                    };
                    self.gstate.active_font = Some(af);
                    if let Some(sz) = arr.get(1).and_then(|o| o.as_f64()) {
                        self.gstate.font_size = sz;
                    }
                }
            }
        }
        if let Some(smask_obj) = d.get("SMask") {
            let sm_ref = smask_obj.as_ref();
            let resolved = self.doc.resolve(smask_obj).unwrap_or(PdfObject::Null);
            if resolved.as_name() == Some("None") || resolved.is_null() {
                self.gstate.smask = None;
            } else if let Some(sm_dict) = resolved.as_dict() {
                self.gstate.smask = self.render_soft_mask(sm_dict, sm_ref, resources);
            }
        }
    }

    fn render_soft_mask(
        &mut self,
        sm_dict: &Dict,
        sm_ref: Option<ObjRef>,
        parent_res: &Dict,
    ) -> Option<Arc<ClipMask>> {
        if self.text_collector.is_some() {
            return None;
        }
        let w = self.pixmap.width;
        let h = self.pixmap.height;
        let ctm_bits = [
            self.gstate.ctm[0].to_bits(),
            self.gstate.ctm[1].to_bits(),
            self.gstate.ctm[2].to_bits(),
            self.gstate.ctm[3].to_bits(),
            self.gstate.ctm[4].to_bits(),
            self.gstate.ctm[5].to_bits(),
        ];
        let subtype = sm_dict.get("S").and_then(|o| o.as_name()).unwrap_or("Alpha");
        let is_lum = subtype == "Luminosity";
        let cache_ref = sm_ref.or_else(|| {
            if sm_dict.get("BC").is_none() && sm_dict.get("TR").is_none() {
                sm_dict.get("G").and_then(|o| o.as_ref())
            } else {
                None
            }
        });
        let cache_scope = if sm_ref.is_none() && is_lum {
            self.res_scope ^ 0x8000_0000_0000_0000
        } else {
            self.res_scope
        };
        if let Some(r) = cache_ref {
            if let Some(cached) = self
                .form_cache
                .smask_cache
                .get(&(r, w, h, cache_scope, ctm_bits))
            {
                return Some(Arc::clone(cached));
            }
        }
        if self.depth >= MAX_FORM_DEPTH
            || self.smask_calls >= MAX_SMASK_CALLS
            || self.smask_depth >= 16
        {
            return None;
        }
        self.smask_calls += 1;
        let g_obj = sm_dict.get("G")?;
        let g_ref = g_obj.as_ref();
        let PdfObject::Stream(g_stm) = self.doc.resolve(g_obj).ok()? else {
            return None;
        };
        let g_data = self.doc.decode_stream(&g_stm, g_ref).ok()?;
        let own_g_res = g_stm
            .dict
            .get("Resources")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned());
        let sm_scope = if own_g_res.is_some() {
            let s = *self.next_scope;
            *self.next_scope = self.next_scope.wrapping_add(1);
            s
        } else {
            self.res_scope
        };
        let g_res = own_g_res.unwrap_or_else(|| parent_res.clone());
        let g_mat = g_stm
            .dict
            .get("Matrix")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or(IDENTITY_MAT);

        let group_cs = g_stm
            .dict
            .get("Group")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|g| g.dict_get("CS").cloned())
            .map(|cs_obj| self.resolve_colorspace(&cs_obj, &g_res, 0))
            .unwrap_or(ColorSpace::DeviceRGB);

        // Optional /BC backdrop color (defaults to white for DeviceCMYK luminosity, black otherwise).
        let bc_rgb = sm_dict
            .get("BC")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| a.to_vec()))
            .map(|a| {
                let vals: Vec<f64> = a.iter().filter_map(|v| v.as_f64()).collect();
                group_cs.to_rgb(&vals)
            });

        let ctm = mat_mul(g_mat, self.gstate.ctm);
        let bbox_opt = g_stm
            .dict
            .get("BBox")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_rect(&o));

        // Bound the temporary SMask group pixmap to the transformed /BBox ROI so small soft masks
        // on 4000px pages (`1811795`) don't allocate and scan a 47 MB full-page buffer.
        let (gx0, gy0, gx1, gy1) = if let Some(bb) = bbox_opt {
            let corners = [
                mat_transform_point(ctm, bb[0], bb[1]),
                mat_transform_point(ctm, bb[2], bb[1]),
                mat_transform_point(ctm, bb[2], bb[3]),
                mat_transform_point(ctm, bb[0], bb[3]),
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
            let x0 = (min_x.floor() as isize).clamp(0, w as isize) as u32;
            let y0 = (min_y.floor() as isize).clamp(0, h as isize) as u32;
            let x1 = (max_x.ceil() as isize).clamp(x0 as isize, w as isize) as u32;
            let y1 = (max_y.ceil() as isize).clamp(y0 as isize, h as isize) as u32;
            (x0, y0, x1, y1)
        } else {
            (0, 0, w, h)
        };
        let gw = gx1 - gx0;
        let gh = gy1 - gy0;

        let tr_func = sm_dict.get("TR").and_then(|o| self.load_function(o));
        let bc = bc_rgb.unwrap_or([0.0, 0.0, 0.0]);
        let bg_m = {
            let mut m = if is_lum { lum(bc) } else { 0.0 };
            if let Some(ref f) = tr_func {
                if let Ok(out) = f.eval_with_limits(&[m as f64], self.limits) {
                    if let Some(&v) = out.first() {
                        m = v.clamp(0.0, 1.0) as f32;
                    }
                }
            }
            (m * 255.0 + 0.5).clamp(0.0, 255.0) as u8
        };
        if gw == 0 || gh == 0 {
            let clip_arc = Arc::new(if bg_m == 0 {
                ClipMask::from_rect(w, h, 0.0, 0.0, 0.0, 0.0)
            } else if bg_m == 255 {
                ClipMask::full(w, h)?
            } else {
                let n = (w as usize) * (h as usize);
                ClipMask::from_alpha(w, h, vec![bg_m; n])
            });
            if let Some(r) = sm_ref {
                if self.form_cache.smask_cache.len() < 16 {
                    self.form_cache
                        .smask_cache
                        .insert((r, w, h, self.res_scope, ctm_bits), Arc::clone(&clip_arc));
                }
            }
            return Some(clip_arc);
        }
        let n = (w as usize) * (h as usize);
        let mut mask = vec![bg_m; n];

        let mut group_pix = Pixmap::new_transparent(gw, gh)?;
        let shift = [1.0, 0.0, 0.0, 1.0, -(gx0 as f64), -(gy0 as f64)];
        let shifted_ctm = mat_mul(ctm, shift);
        let bbox_clip = bbox_opt.and_then(|bb| {
            let mut bp = Path::new();
            let _ = bp.rect(bb[0], bb[1], bb[2] - bb[0], bb[3] - bb[1], self.limits);
            let dev_bp = bp.transform(shifted_ctm);
            if let Some([rx0, ry0, rx1, ry1]) =
                path_as_axis_rect_transformed(&dev_bp, IDENTITY_MAT)
            {
                if rx0 <= 0.0 && ry0 <= 0.0 && rx1 >= gw as f64 && ry1 >= gh as f64 {
                    return None;
                }
                return Some(ClipMask::from_rect(gw, gh, rx0, ry0, rx1, ry1));
            }
            let mut cm = ClipMask::full(gw, gh)?;
            cm.intersect_path(&dev_bp, FillRule::NonZero);
            Some(cm)
        });
        self.depth += 1;
        let mut sub = Interpreter {
            doc: self.doc,
            pixmap: &mut group_pix,
            initial_ctm: mat_mul(self.initial_ctm, shift),
            gstate: GraphicsState {
                ctm: shifted_ctm,
                clip: bbox_clip.map(Arc::new),
                ..Default::default()
            },
            gstate_stack: Vec::new(),
            current_path: Path::new(),
            pending_clip: None,
            pending_clip_fill: None,
            clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
            text_matrix: IDENTITY_MAT,
            text_line_matrix: IDENTITY_MAT,
            font_cache: self.font_cache,
            named_font_cache: self.named_font_cache,
            res_scope: sm_scope,
            next_scope: self.next_scope,
            form_cache: self.form_cache,
            smask_img_cache: self.smask_img_cache,
            limits: self.limits,
            op_count: self.op_count,
            form_op_count: self.form_op_count,
            form_calls: self.form_calls,
            form_pixels: self.form_pixels,
            smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
            glyph_draws: self.glyph_draws,
            text_steps: self.text_steps,
            image_pixels_decoded: self.image_pixels_decoded,
            depth: self.depth,
            pattern_depth: self.pattern_depth,
            in_pattern_mean: self.in_pattern_mean,
            in_compat: false,
            text_clip_path: Path::new(),
            text_fill_path: None,
            text_backdrop: None,
            ko_spare: None,
            text_ko_scan: None,
            text_width_table: None,
            oc_stack: Vec::new(),
            type3_d0_mode: false,
            type3_saw_d0: false,
            type3_wx: None,
            knockout: false,
            group_backdrop: None,
            group_alpha: None,
            group_shape: None,
            active_forms: self.active_forms.clone(),
            active_patterns: self.active_patterns.clone(),
            active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
        };
        sub.smask_depth += 1;
        let _ = sub.execute_stream(&g_data, &g_res);
        self.op_count = sub.op_count;
        self.form_op_count = sub.form_op_count;
        self.form_calls = sub.form_calls;
        self.form_pixels = sub.form_pixels;
        self.smask_calls = sub.smask_calls;
        self.glyph_draws = sub.glyph_draws;
        self.depth -= 1;

        let w_u = w as usize;
        let gw_u = gw as usize;
        let gx0_u = gx0 as usize;
        let gy0_u = gy0 as usize;
        let limits = self.limits;
        let convert_row = |dy: usize, full_row: &mut [u8]| {
            let src_row = &group_pix.data[dy * gw_u * 4..(dy + 1) * gw_u * 4];
            let dst_row = &mut full_row[gx0_u..gx0_u + gw_u];
            for (dx, px) in src_row.chunks_exact(4).enumerate() {
                let a = px[3] as f32 / 255.0;
                if a == 0.0 {
                    continue;
                }
                let mut m = if is_lum {
                    let r = (px[0] as f32 / 255.0) * a + bc[0] * (1.0 - a);
                    let g = (px[1] as f32 / 255.0) * a + bc[1] * (1.0 - a);
                    let b = (px[2] as f32 / 255.0) * a + bc[2] * (1.0 - a);
                    lum([r, g, b])
                } else {
                    a
                };
                if let Some(ref f) = tr_func {
                    if let Ok(out) = f.eval_with_limits(&[m as f64], limits) {
                        if let Some(&v) = out.first() {
                            m = v.clamp(0.0, 1.0) as f32;
                        }
                    }
                }
                dst_row[dx] = (m * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        };
        if (gw as usize) * (gh as usize) >= 65_536 {
            use rayon::prelude::*;
            mask[gy0_u * w_u..(gy0_u + gh as usize) * w_u]
                .par_chunks_mut(w_u)
                .enumerate()
                .for_each(|(dy, row)| convert_row(dy, row));
        } else {
            for (dy, row) in mask[gy0_u * w_u..(gy0_u + gh as usize) * w_u]
                .chunks_mut(w_u)
                .enumerate()
            {
                convert_row(dy, row);
            }
        }
        let (rx0, ry0, rx1, ry1) = if bg_m == 0 {
            (gx0_u, gy0_u, gx0_u + gw_u, gy0_u + gh as usize)
        } else {
            (0, 0, w_u, h as usize)
        };
        let clip_arc = Arc::new(ClipMask::from_alpha_roi(w, h, mask, rx0, ry0, rx1, ry1));
        if let Some(r) = cache_ref {
            if self.form_cache.smask_cache.len() < 16 {
                self.form_cache
                    .smask_cache
                    .insert((r, w, h, cache_scope, ctm_bits), Arc::clone(&clip_arc));
            }
        }
        Some(clip_arc)
    }

    fn capture_pattern(&self, name: &str, resources: &Dict) -> Arc<PatternCtx> {
        let obj = resources
            .get("Pattern")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|m| m.dict_get(name).cloned());
        Arc::new(PatternCtx {
            obj,
            anchor_rel: IDENTITY_MAT,
        })
    }

    fn paint_pattern(
        &mut self,
        name: &str,
        resources: &Dict,
        mask: &ClipMask,
        paint_alpha: f32,
        is_stroke: bool,
    ) {
        if self.pattern_depth >= MAX_PATTERN_DEPTH {
            return;
        }
        let ctx = if is_stroke {
            self.gstate.stroke_pattern_ctx.clone()
        } else {
            self.gstate.fill_pattern_ctx.clone()
        };
        let anchor_ctm = ctx
            .as_ref()
            .map_or(self.initial_ctm, |c| mat_mul(c.anchor_rel, self.initial_ctm));
        let Some(pat_obj) = ctx.and_then(|c| c.obj.clone()).or_else(|| {
            resources
                .get("Pattern")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|m| m.dict_get(name).cloned())
        }) else {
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
                            let eff_ctm = mat_mul(pmat, anchor_ctm);
                            if self.knockout || self.group_alpha.is_some() || self.group_shape.is_some() {
                                if let Some(mut tmp) =
                                    Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
                                {
                                    sh.render(
                                        &mut tmp,
                                        eff_ctm,
                                        1.0,
                                        BlendMode::Normal,
                                        Some(mask),
                                        self.limits,
                                    );
                                    self.pixmap.composite_over_at_ex(
                                        &tmp,
                                        0,
                                        0,
                                        paint_alpha,
                                        self.gstate.blend_mode,
                                        None,
                                        self.knockout,
                                        self.group_backdrop.as_deref(),
                                        None,
                                        self.group_alpha.as_deref_mut(),
                                        self.group_shape.as_deref_mut(),
                                    );
                                }
                            } else {
                                sh.render(
                                    self.pixmap,
                                    eff_ctm,
                                    paint_alpha,
                                    self.gstate.blend_mode,
                                    Some(mask),
                                    self.limits,
                                );
                            }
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
                let bb_x0 = bbox[0].min(bbox[2]);
                let bb_x1 = bbox[0].max(bbox[2]);
                let bb_y0 = bbox[1].min(bbox[3]);
                let bb_y1 = bbox[1].max(bbox[3]);
                let x_step = stm
                    .dict
                    .get("XStep")
                    .and_then(|o| o.as_f64())
                    .unwrap_or((bb_x1 - bb_x0).max(1.0))
                    .abs()
                    .max(1e-3);
                let y_step = stm
                    .dict
                    .get("YStep")
                    .and_then(|o| o.as_f64())
                    .unwrap_or((bb_y1 - bb_y0).max(1.0))
                    .abs()
                    .max(1e-3);
                let own_pat_res = stm
                    .dict
                    .get("Resources")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| o.as_dict().cloned());
                let pat_scope = if own_pat_res.is_some() {
                    let s = *self.next_scope;
                    *self.next_scope = self.next_scope.wrapping_add(1);
                    s
                } else {
                    self.res_scope
                };
                let pat_res = own_pat_res.unwrap_or_else(|| resources.clone());
                if let (Some((mx0, my0, mx1, my1)), Ok(pat_bytes)) =
                    (mask.non_zero_bounds(), self.doc.decode_stream(stm, pat_ref))
                {
                    let roi_w = mx1 - mx0;
                    let roi_h = my1 - my0;
                    // ISO 32000 §8.7.3.1: tiling pattern /Matrix maps to initial user space.
                    let base_ctm = mat_mul(pmat, anchor_ctm);
                    if let Some(inv) = mat_invert(base_ctm) {
                        let corners = [
                            mat_transform_point(inv, mx0 as f64, my0 as f64),
                            mat_transform_point(inv, mx1 as f64, my0 as f64),
                            mat_transform_point(inv, mx1 as f64, my1 as f64),
                            mat_transform_point(inv, mx0 as f64, my1 as f64),
                        ];
                        let min_x = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                        let max_x = corners.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                        let min_y = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                        let max_y = corners.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);

                        let ix0 = ((min_x - bb_x1) / x_step).floor() as i64;
                        let ix1 = ((max_x - bb_x0) / x_step).ceil() as i64;
                        let iy0 = ((min_y - bb_y1) / y_step).floor() as i64;
                        let iy1 = ((max_y - bb_y0) / y_step).ceil() as i64;
                        let nx = (ix1 - ix0 + 1).max(0) as u64;
                        let ny = (iy1 - iy0 + 1).max(0) as u64;

                        let saved_cs = self.gstate.fill_cs.clone();
                        let saved_col = self.gstate.fill_color.clone();
                        let saved_scs = self.gstate.stroke_cs.clone();
                        let saved_scol = self.gstate.stroke_color.clone();

                        let bb_w = (bb_x1 - bb_x0).max(1e-9);
                        let bb_h = (bb_y1 - bb_y0).max(1e-9);
                        let step_x_px = base_ctm[0].hypot(base_ctm[1]) * x_step;
                        let step_y_px = base_ctm[2].hypot(base_ctm[3]) * y_step;
                        let max_step = step_x_px.max(step_y_px);
                        let color_key = if paint_type == 2 {
                            let (pcs, pcol) = if is_stroke {
                                (&saved_scs, &saved_scol)
                            } else {
                                (&saved_cs, &saved_col)
                            };
                            hash_f64_slice(pcol, pcs.to_rgb(pcol)[0].to_bits() as u64)
                        } else {
                            0u64
                        };

                        // Subpixel DC mean-color fast path: when each pattern period is smaller than
                        // ~0.45 device pixels (or while integrating a parent subpixel pattern's DC
                        // mean), integrate one cell at 128x128 and memoize by `(ObjRef, color_key)`.
                        let over = self.form_cache.form_over.max(1.0);
                        let dev_step = max_step / over;
                        if dev_step < 16.0 {
                            self.form_cache.fine_patterns += 1;
                        }
                        if (self.in_pattern_mean && max_step < 16.0) || (dev_step < 0.65 && nx.saturating_mul(ny) >= 4) {
                            let cached_mean = pat_ref.and_then(|r| {
                                self.form_cache.pattern_mean.get(&(r, color_key)).copied()
                            });
                            let mean_rgba = if let Some(m) = cached_mean {
                                m
                            } else {
                                const MW: u32 = 128;
                                const MH: u32 = 128;
                                let mut computed = [0.0f32; 4];
                                if let Some(mut mean_pix) = Pixmap::new_transparent(MW, MH) {
                                    let wrap_period = bb_w > x_step + 1e-4 || bb_h > y_step + 1e-4;
                                    let (pw_dom, ph_dom) = if wrap_period { (x_step, y_step) } else { (bb_w, bb_h) };
                                    let n_kx = if wrap_period { (bb_w / x_step).ceil().min(8.0) as i32 } else { 1 };
                                    let n_ky = if wrap_period { (bb_h / y_step).ceil().min(8.0) as i32 } else { 1 };
                                    for ky in 0..n_ky {
                                        for kx in 0..n_kx {
                                            let ox = kx as f64 * x_step;
                                            let oy = ky as f64 * y_step;
                                            let mean_ctm = [
                                                MW as f64 / pw_dom,
                                                0.0,
                                                0.0,
                                                -(MH as f64 / ph_dom),
                                                -(bb_x0 + ox) * (MW as f64 / pw_dom),
                                                (bb_y0 + oy + ph_dom) * (MH as f64 / ph_dom),
                                            ];
                                            let mut gs = GraphicsState {
                                                ctm: mean_ctm,
                                                clip: None,
                                                fill_alpha: 1.0,
                                                stroke_alpha: 1.0,
                                                blend_mode: BlendMode::Normal,
                                                ..Default::default()
                                            };
                                            if paint_type == 2 {
                                                let (pcs, pcol) = if is_stroke {
                                                    (&saved_scs, &saved_scol)
                                                } else {
                                                    (&saved_cs, &saved_col)
                                                };
                                                gs.fill_cs = pcs.clone();
                                                gs.fill_color = pcol.clone();
                                                gs.stroke_cs = pcs.clone();
                                                gs.stroke_color = pcol.clone();
                                            }
                                            let mut sub = Interpreter {
                                                doc: self.doc,
                                                pixmap: &mut mean_pix,
                                                initial_ctm: mean_ctm,
                                                gstate: gs,
                                                gstate_stack: Vec::new(),
                                                current_path: Path::new(),
                                                pending_clip: None,
                                                pending_clip_fill: None,
                                                clip_fill_chain: None,
                                                clip_batch: Vec::new(),
                                                clip_batch_bbox: [0; 4],
                                                text_matrix: IDENTITY_MAT,
                                                text_line_matrix: IDENTITY_MAT,
                                                font_cache: self.font_cache,
                                                named_font_cache: self.named_font_cache,
                                                res_scope: pat_scope,
                                                next_scope: self.next_scope,
                                                form_cache: self.form_cache,
                                                smask_img_cache: self.smask_img_cache,
                                                limits: self.limits,
                                                op_count: self.op_count,
                                                form_op_count: self.form_op_count,
                                                form_calls: self.form_calls,
                                                form_pixels: self.form_pixels,
                                                smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                                glyph_draws: self.glyph_draws,
                                                text_steps: self.text_steps,
                                                image_pixels_decoded: self.image_pixels_decoded,
                                                depth: self.depth + 1,
                                                pattern_depth: self.pattern_depth,
                                                in_pattern_mean: true,
                                                in_compat: false,
                                                text_clip_path: Path::new(),
                                                text_fill_path: None,
                                                text_backdrop: None,
                                                ko_spare: None,
                                                text_ko_scan: None,
                                                text_width_table: None,
                                                oc_stack: Vec::new(),
                                                type3_d0_mode: paint_type == 2,
                                                type3_saw_d0: false,
                                                type3_wx: None,
                                                knockout: false,
                                                group_backdrop: None,
                                                group_alpha: None,
                                                group_shape: None,
                                                active_forms: self.active_forms.clone(),
                                                active_patterns: self.active_patterns.clone(),
                                                active_type3: self.active_type3.clone(),
                                                text_collector: None,
                                                cov_layer: None,
                                                dot_layer: None,
                                                pending_text: Vec::new(),
                                                pending_text_clip: None,
                                                pending_text_ko: false,
                                            };
                                            let _ = sub.execute_stream(&pat_bytes, &pat_res);
                                            self.op_count = sub.op_count;
                                            self.form_op_count = sub.form_op_count;
                                            self.form_calls = sub.form_calls;
                                            self.form_pixels = sub.form_pixels;
                                            self.smask_calls = sub.smask_calls;
                                            self.glyph_draws = sub.glyph_draws;
                                        }
                                    }
                                    computed = mean_pix.mean_rgba();
                                    if !wrap_period {
                                        let area_ratio = ((bb_w * bb_h) / (x_step * y_step)).clamp(0.0, 1.0) as f32;
                                        computed[3] = (computed[3] * area_ratio).clamp(0.0, 1.0);
                                    }
                                }
                                if let Some(r) = pat_ref {
                                    if self.form_cache.pattern_mean.len() < 1024 {
                                        self.form_cache.pattern_mean.insert((r, color_key), computed);
                                    }
                                }
                                computed
                            };
                            if self.knockout
                                || self.group_alpha.is_some()
                                || self.group_shape.is_some()
                            {
                                if let Some(mut tmp) =
                                    Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
                                {
                                    tmp.fill_mask_solid(
                                        mask,
                                        [mean_rgba[0], mean_rgba[1], mean_rgba[2]],
                                        mean_rgba[3],
                                        BlendMode::Normal,
                                    );
                                    self.pixmap.composite_over_at_ex(
                                        &tmp,
                                        0,
                                        0,
                                        paint_alpha,
                                        self.gstate.blend_mode,
                                        None,
                                        self.knockout,
                                        self.group_backdrop.as_deref(),
                                        None,
                                        self.group_alpha.as_deref_mut(),
                                        self.group_shape.as_deref_mut(),
                                    );
                                }
                            } else {
                                self.pixmap.fill_mask_solid(
                                    mask,
                                    [mean_rgba[0], mean_rgba[1], mean_rgba[2]],
                                    paint_alpha * mean_rgba[3],
                                    self.gstate.blend_mode,
                                );
                            }
                            if pat_ref.is_some() {
                                self.active_patterns.pop();
                            }
                            self.pattern_depth -= 1;
                            return;
                        }

                        // Fast exact integer-step axis-aligned tile path: render cell (0,0) once.
                        if base_ctm[1].abs() < 1e-6 && base_ctm[2].abs() < 1e-6 {
                            let sx_px = base_ctm[0] * x_step;
                            let sy_px = base_ctm[3] * y_step;
                            let sx_int = sx_px.round();
                            let sy_int = sy_px.round();
                            let step_w = sx_int.abs() as i64;
                            let step_h = sy_int.abs() as i64;
                            let b_corners = [
                                mat_transform_point(base_ctm, bb_x0, bb_y0),
                                mat_transform_point(base_ctm, bb_x1, bb_y0),
                                mat_transform_point(base_ctm, bb_x1, bb_y1),
                                mat_transform_point(base_ctm, bb_x0, bb_y1),
                            ];
                            let bx0 = b_corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min).floor() as i64;
                            let bx1 = b_corners.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max).ceil() as i64;
                            let by0 = b_corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min).floor() as i64;
                            let by1 = b_corners.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max).ceil() as i64;
                            let tw = (bx1 - bx0).max(0) as u32;
                            let th = (by1 - by0).max(0) as u32;
                            let fast_ok = step_w >= 1
                                && step_h >= 1
                                && (sx_px - sx_int).abs() * (nx as f64) < 0.1
                                && (sy_px - sy_int).abs() * (ny as f64) < 0.1
                                && tw >= 1
                                && th >= 1
                                && tw <= 2048
                                && th <= 2048
                                && (tw as u64) * (th as u64) <= 2_097_152;
                            if fast_ok {
                                let tile_key_hash = hash_f64_slice(&base_ctm, color_key ^ 0x5A17_F00Du64);
                                let need_tile_shape =
                                    self.knockout || self.group_shape.is_some();
                                let tile_cached = pat_ref.and_then(|r| {
                                    self.form_cache
                                        .pattern_tile
                                        .get(&(r, tw, th, tile_key_hash))
                                        .filter(|(_, sh)| !need_tile_shape || sh.is_some())
                                        .cloned()
                                });
                                let tile_arc = if let Some(t) = tile_cached {
                                    Some(t)
                                } else if let Some(mut tile_pix) = Pixmap::new_transparent(tw, th) {
                                    let tile_ctm = mat_mul(
                                        base_ctm,
                                        [1.0, 0.0, 0.0, 1.0, -(bx0 as f64), -(by0 as f64)],
                                    );
                                    let mut bp = Path::new();
                                    let _ = bp.rect(bb_x0, bb_y0, bb_x1 - bb_x0, bb_y1 - bb_y0, self.limits);
                                    let dev_bp = bp.transform(tile_ctm);
                                    let tile_clip_opt = if let Some([rx0, ry0, rx1, ry1]) =
                                        path_as_axis_rect_transformed(&dev_bp, IDENTITY_MAT)
                                    {
                                        if rx0 <= 0.0
                                            && ry0 <= 0.0
                                            && rx1 >= tw as f64
                                            && ry1 >= th as f64
                                        {
                                            None
                                        } else {
                                            Some(Arc::new(ClipMask::from_rect(tw, th, rx0, ry0, rx1, ry1)))
                                        }
                                    } else {
                                        ClipMask::full(tw, th).map(|mut tc| {
                                            tc.intersect_path(&dev_bp, FillRule::NonZero);
                                            Arc::new(tc)
                                        })
                                    };

                                    let mut gs = GraphicsState {
                                        ctm: tile_ctm,
                                        clip: tile_clip_opt,
                                        fill_alpha: 1.0,
                                        stroke_alpha: 1.0,
                                        blend_mode: BlendMode::Normal,
                                        ..Default::default()
                                    };
                                    if paint_type == 2 {
                                        let (pcs, pcol) = if is_stroke {
                                            (&saved_scs, &saved_scol)
                                        } else {
                                            (&saved_cs, &saved_col)
                                        };
                                        gs.fill_cs = pcs.clone();
                                        gs.fill_color = pcol.clone();
                                        gs.stroke_cs = pcs.clone();
                                        gs.stroke_color = pcol.clone();
                                    }
                                    let mut sub = Interpreter {
                                        doc: self.doc,
                                        pixmap: &mut tile_pix,
                                        initial_ctm: tile_ctm,
                                        gstate: gs,
                                        gstate_stack: Vec::new(),
                                        current_path: Path::new(),
                                        pending_clip: None,
                                        pending_clip_fill: None,
                                        clip_fill_chain: None,
                                        clip_batch: Vec::new(),
                                        clip_batch_bbox: [0; 4],
                                        text_matrix: IDENTITY_MAT,
                                        text_line_matrix: IDENTITY_MAT,
                                        font_cache: self.font_cache,
                                        named_font_cache: self.named_font_cache,
                                        res_scope: pat_scope,
                                        next_scope: self.next_scope,
                                        form_cache: self.form_cache,
                                        smask_img_cache: self.smask_img_cache,
                                        limits: self.limits,
                                        op_count: self.op_count,
                                        form_op_count: self.form_op_count,
                                        form_calls: self.form_calls,
form_pixels: self.form_pixels,
                                        smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                        glyph_draws: self.glyph_draws,
                                        text_steps: self.text_steps,
                                        image_pixels_decoded: self.image_pixels_decoded,
                                        depth: self.depth + 1,
                                        pattern_depth: self.pattern_depth,
                                        in_pattern_mean: self.in_pattern_mean,
                                        in_compat: false,
                                        text_clip_path: Path::new(),
                                        text_fill_path: None,
                                        text_backdrop: None,
                                        ko_spare: None,
                                        text_ko_scan: None,
                                        text_width_table: None,
                                        oc_stack: Vec::new(),
                                        type3_d0_mode: paint_type == 2,
                                        type3_saw_d0: false,
                                        type3_wx: None,
                                        knockout: false,
                                        group_backdrop: None,
                                        group_alpha: None,
                                        group_shape: if need_tile_shape {
                                            Some(vec![0u8; (tw as usize) * (th as usize)])
                                        } else {
                                            None
                                        },
                                        active_forms: self.active_forms.clone(),
                                        active_patterns: self.active_patterns.clone(),
                                        active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                                    };
                                    let _ = sub.execute_stream(&pat_bytes, &pat_res);
                                    self.op_count = sub.op_count;
                                    self.form_op_count = sub.form_op_count;
                                    self.form_calls = sub.form_calls;
        self.form_pixels = sub.form_pixels;
                                    self.smask_calls = sub.smask_calls;
                                    self.glyph_draws = sub.glyph_draws;
                                    let sh_arc = sub.group_shape.map(Arc::new);
                                    let arc = Arc::new(tile_pix);
                                    if let Some(r) = pat_ref {
                                        if self.form_cache.pattern_tile.len() < 128
                                            && (tw as u64) * (th as u64) <= 1_048_576
                                        {
                                            self.form_cache.pattern_tile.insert(
                                                (r, tw, th, tile_key_hash),
                                                (Arc::clone(&arc), sh_arc.clone()),
                                            );
                                        }
                                    }
                                    Some((arc, sh_arc))
                                } else {
                                    None
                                };

                                if let Some((tile_pix, tile_shape)) = tile_arc {
                                    if (tw as i64) <= step_w && (th as i64) <= step_h {
                                        if !self.knockout
                                            && self.group_alpha.is_none()
                                            && self.group_shape.is_none()
                                            && self.gstate.blend_mode == BlendMode::Normal
                                        {
                                            self.pixmap.composite_tiled_integer_over(
                                                &tile_pix,
                                                bx0,
                                                by0,
                                                step_w,
                                                step_h,
                                                mx0,
                                                my0,
                                                mx1,
                                                my1,
                                                paint_alpha,
                                                mask,
                                            );
                                            if pat_ref.is_some() {
                                                self.active_patterns.pop();
                                            }
                                            self.pattern_depth -= 1;
                                            return;
                                        }
                                        if let Some(mut temp_pix) =
                                            Pixmap::new_transparent(roi_w, roi_h)
                                        {
                                            let mut temp_shape = tile_shape.as_ref().map(|_| {
                                                vec![0u8; (roi_w as usize) * (roi_h as usize)]
                                            });
                                            let step_w_u = step_w as usize;
                                            let tx_start =
                                                (mx0 as i64 - bx0).rem_euclid(step_w) as usize;
                                            let tw_u = tw as usize;
                                            for y in 0..roi_h {
                                                let dy = my0 as i64 + y as i64;
                                                let ty = (dy - by0).rem_euclid(step_h) as u32;
                                                if ty >= th {
                                                    continue;
                                                }
                                                let dst_row = y as usize * roi_w as usize;
                                                let src_row = ty as usize * tw_u;
                                                let mut tx = tx_start;
                                                for x in 0..roi_w as usize {
                                                    if tx < tw_u {
                                                        let soff = (src_row + tx) * 4;
                                                        if tile_pix.data[soff + 3] != 0 {
                                                            let doff = (dst_row + x) * 4;
                                                            temp_pix.data[doff..doff + 4]
                                                                .copy_from_slice(
                                                                    &tile_pix.data[soff..soff + 4],
                                                                );
                                                        }
                                                        if let (Some(ts), Some(ref mut tsh)) =
                                                            (tile_shape.as_deref(), temp_shape.as_mut())
                                                        {
                                                            let sv = ts[src_row + tx];
                                                            if sv != 0 {
                                                                tsh[dst_row + x] = sv;
                                                            }
                                                        }
                                                    }
                                                    tx += 1;
                                                    if tx == step_w_u {
                                                        tx = 0;
                                                    }
                                                }
                                            }
                                            self.pixmap.composite_over_at_ex(
                                                &temp_pix,
                                                mx0,
                                                my0,
                                                paint_alpha,
                                                self.gstate.blend_mode,
                                                Some(mask),
                                                self.knockout,
                                                self.group_backdrop.as_deref(),
                                                temp_shape.as_deref(),
                                                self.group_alpha.as_deref_mut(),
                                                self.group_shape.as_deref_mut(),
                                            );
                                            if pat_ref.is_some() {
                                                self.active_patterns.pop();
                                            }
                                            self.pattern_depth -= 1;
                                            return;
                                        }
                                    } else if nx.saturating_mul(ny) <= 16_384 {
                                        if let Some(mut temp_pix) =
                                            Pixmap::new_transparent(roi_w, roi_h)
                                        {
                                            for iy in iy0..=iy1 {
                                                for ix in ix0..=ix1 {
                                                    let dx =
                                                        bx0 + ix * (sx_int as i64) - mx0 as i64;
                                                    let dy =
                                                        by0 + iy * (sy_int as i64) - my0 as i64;
                                                    temp_pix.blit_over_signed(&tile_pix, dx, dy);
                                                }
                                            }
                                            self.pixmap.composite_over_at_ex(
                                                &temp_pix,
                                                mx0,
                                                my0,
                                                paint_alpha,
                                                self.gstate.blend_mode,
                                                Some(mask),
                                                self.knockout,
                                                self.group_backdrop.as_deref(),
                                                None,
                                                self.group_alpha.as_deref_mut(),
                                                self.group_shape.as_deref_mut(),
                                            );
                                            if pat_ref.is_some() {
                                                self.active_patterns.pop();
                                            }
                                            self.pattern_depth -= 1;
                                            return;
                                        }
                                    }
                                }
                            }
                        }

                        // Rotated / fractional-step single-tile path: render cell (0,0) once in
                        // pattern-aligned coordinates (supersampled when small) and sample modulo
                        // (XStep, YStep) across `mask`. Avoids O(nx*ny) cell rasterizations (`babel`,
                        // `7384872` 4K fractional-step background tiles).
                        // When the BBox is larger than the step the copies overlap, so the tile
                        // spans one period and accumulates every copy that reaches into it, in
                        // painting order (ISO 32000 §8.7.3.1: each copy shows its whole BBox).
                        let wrap_x = bb_w > x_step + 1e-4;
                        let wrap_y = bb_h > y_step + 1e-4;
                                                                        let mut copies_x = if wrap_x { (bb_w / x_step - 1e-9).ceil() as i64 } else { 1 };
                        let mut copies_y = if wrap_y { (bb_h / y_step - 1e-9).ceil() as i64 } else { 1 };
                        // Past this many copies only the topmost (last painted) ones are kept.
                        const MAX_WRAP_COPIES: i64 = 16_384;
                        copies_x = copies_x.clamp(1, MAX_WRAP_COPIES);
                        copies_y = copies_y.clamp(1, (MAX_WRAP_COPIES / copies_x).max(1));
                        // Texels per pixmap pixel: enough for the samples per *device* pixel
                        // that a period of this size needs (`over` already counts the
                        // oversampling of enclosing tiles), so nested sub-pixel levels are
                        // area-averaged instead of aliased, and each nesting level shrinks.
                        let rotated = base_ctm[1].abs() > 1e-6 || base_ctm[2].abs() > 1e-6;
                        let dev_samples = if dev_step < 16.0 {
                            16.0
                        } else if rotated {
                            // A rotated tile resampled near 1:1 is blurred by the bilinear filter.
                            4.0
                        } else if dev_step < 64.0 {
                            2.0
                        } else {
                            1.0
                        };
                        let ss = (dev_samples / over).ceil().max(1.0);
                        let max_dim = if ss <= 1.0 { 1536 } else { 512 };
                        let scale_x = base_ctm[0].hypot(base_ctm[1]);
                        let scale_y = base_ctm[2].hypot(base_ctm[3]);
                        // A tile that cannot hold the wanted resolution would be blurred when
                        // resampled; few large cells are drawn directly instead (fallback below).
                        let tile_too_coarse = (scale_x * bb_w.min(x_step) * ss).max(scale_y * bb_h.min(y_step) * ss) > max_dim as f64
                            && nx.saturating_mul(ny) <= 4096;
                        if max_step <= 2048.0
                            && !tile_too_coarse
                            && nx.saturating_mul(ny) >= 4
                        {
                            // The tile spans one whole period (XStep x YStep, the cell clipped to
                            // its BBox) so it wraps seamlessly and can be box-filtered in place.
                            let tw = ((scale_x * x_step * ss).ceil() as u32).clamp(4, max_dim);
                            let th = ((scale_y * y_step * ss).ceil() as u32).clamp(4, max_dim);
                            let dens_x = tw as f64 / (scale_x * x_step).max(1e-9);
                            let dens_y = th as f64 / (scale_y * y_step).max(1e-9);
                            let tile_over = over * dens_x.min(dens_y).max(1.0);
                            // Texels per pixmap pixel above 1: pre-average the tile over one pixel
                            // footprint (a fraction of it per axis when rotated, then sampled KxK so
                            // the rotated pixel square is followed) so drawing it is an area average,
                            // not a point sample of sub-pixel detail.
                            let prefilter = dens_x.max(dens_y) > 1.5;
                            // Rotated tiles holding finer nested patterns need more samples; that is
                            // only known after rendering, so the cache is probed for both variants.
                            let sample_options: &[usize] = if prefilter && rotated { &[4, 1] } else { &[1] };
                            let tile_key_for = |k: usize| {
                                hash_f64_slice(&[tile_over, dens_x, dens_y, k as f64], color_key)
                            };
                            let need_tile_shape = self.knockout || self.group_shape.is_some();
                            let tile_cached = pat_ref.and_then(|r| {
                                sample_options.iter().find_map(|&k| {
                                    self.form_cache
                                        .pattern_tile
                                        .get(&(r, tw, th, tile_key_for(k)))
                                        .filter(|(_, sh)| !need_tile_shape || sh.is_some())
                                        .map(|(t, sh)| (Arc::clone(t), sh.clone(), k))
                                })
                            });
                            let fine_before = self.form_cache.fine_patterns;
                            let tile_arc = if let Some(t) = tile_cached {
                                Some(t)
                            } else if let Some(mut tile_pix) = Pixmap::new_transparent(tw, th) {
                                let tile_ctm = [
                                    tw as f64 / x_step,
                                    0.0,
                                    0.0,
                                    -(th as f64 / y_step),
                                    -bb_x0 * (tw as f64 / x_step),
                                    (bb_y0 + y_step) * (th as f64 / y_step),
                                ];
                                let mut tile_shape_acc = if need_tile_shape {
                                    Some(vec![0u8; (tw as usize) * (th as usize)])
                                } else {
                                    None
                                };
                                for cy in (1 - copies_y)..=0 {
                                for cx in (1 - copies_x)..=0 {
                                let copy_ctm = mat_mul(
                                    [1.0, 0.0, 0.0, 1.0, cx as f64 * x_step, cy as f64 * y_step],
                                    tile_ctm,
                                );
                                let copy_clip = {
                                    let (ax, ay) = mat_transform_point(copy_ctm, bb_x0, bb_y0);
                                    let (bx, by) = mat_transform_point(copy_ctm, bb_x1, bb_y1);
                                    let (rx0, rx1) = (ax.min(bx), ax.max(bx));
                                    let (ry0, ry1) = (ay.min(by), ay.max(by));
                                    if rx1 <= 0.0 || ry1 <= 0.0 || rx0 >= tw as f64 || ry0 >= th as f64 {
                                        continue;
                                    }
                                    if rx0 <= 1e-6 && ry0 <= 1e-6 && rx1 >= tw as f64 - 1e-6 && ry1 >= th as f64 - 1e-6 {
                                        None
                                    } else {
                                        Some(Arc::new(ClipMask::from_rect(tw, th, rx0, ry0, rx1, ry1)))
                                    }
                                };
                                let mut gs = GraphicsState {
                                    ctm: copy_ctm,
                                    clip: copy_clip,
                                    fill_alpha: 1.0,
                                    stroke_alpha: 1.0,
                                    blend_mode: BlendMode::Normal,
                                    ..Default::default()
                                };
                                if paint_type == 2 {
                                    let (pcs, pcol) = if is_stroke {
                                        (&saved_scs, &saved_scol)
                                    } else {
                                        (&saved_cs, &saved_col)
                                    };
                                    gs.fill_cs = pcs.clone();
                                    gs.fill_color = pcol.clone();
                                    gs.stroke_cs = pcs.clone();
                                    gs.stroke_color = pcol.clone();
                                }
                                let saved_over = self.form_cache.form_over;
                                self.form_cache.form_over = tile_over;
                                let mut sub = Interpreter {
                                    doc: self.doc,
                                    pixmap: &mut tile_pix,
                                    initial_ctm: copy_ctm,
                                    gstate: gs,
                                    gstate_stack: Vec::new(),
                                    current_path: Path::new(),
                                    pending_clip: None,
                                    pending_clip_fill: None,
                                    clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
                                    text_matrix: IDENTITY_MAT,
                                    text_line_matrix: IDENTITY_MAT,
                                    font_cache: self.font_cache,
                                    named_font_cache: self.named_font_cache,
                                    res_scope: pat_scope,
                                    next_scope: self.next_scope,
                                    form_cache: self.form_cache,
                                    smask_img_cache: self.smask_img_cache,
                                    limits: self.limits,
                                    op_count: self.op_count,
                                    form_op_count: self.form_op_count,
                                    form_calls: self.form_calls,
form_pixels: self.form_pixels,
                                    smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                    glyph_draws: self.glyph_draws,
                                    text_steps: self.text_steps,
                                    image_pixels_decoded: self.image_pixels_decoded,
                                    depth: self.depth + 1,
                                    pattern_depth: self.pattern_depth,
                                    in_pattern_mean: self.in_pattern_mean,
                                    in_compat: false,
                                    text_clip_path: Path::new(),
                                    text_fill_path: None,
                                    text_backdrop: None,
                                    ko_spare: None,
                                    text_ko_scan: None,
                                    text_width_table: None,
                                    oc_stack: Vec::new(),
                                    type3_d0_mode: paint_type == 2,
                                    type3_saw_d0: false,
                                    type3_wx: None,
                                    knockout: false,
                                    group_backdrop: None,
                                    group_alpha: None,
                                    group_shape: tile_shape_acc.take(),
                                    active_forms: self.active_forms.clone(),
                                    active_patterns: self.active_patterns.clone(),
                                    active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                                };
                                let _ = sub.execute_stream(&pat_bytes, &pat_res);
                                sub.form_cache.form_over = saved_over;
                                self.op_count = sub.op_count;
                                self.form_op_count = sub.form_op_count;
                                self.form_calls = sub.form_calls;
        self.form_pixels = sub.form_pixels;
                                self.smask_calls = sub.smask_calls;
                                self.glyph_draws = sub.glyph_draws;
                                tile_shape_acc = sub.group_shape;
                                if self.op_count > self.limits.max_content_ops {
                                    break;
                                }
                                }
                                if self.op_count > self.limits.max_content_ops {
                                    break;
                                }
                                }
                                let mut tile_shape = tile_shape_acc;
                                let tile_samples = if sample_options.len() > 1
                                    && self.form_cache.fine_patterns == fine_before
                                {
                                    sample_options[1]
                                } else {
                                    sample_options[0]
                                };
                                if prefilter {
                                    let k = tile_samples as f64;
                                    tile_pix.periodic_box_filter(dens_x / k, dens_y / k);
                                    if let Some(ts) = tile_shape.as_mut() {
                                        if let Some(mut sp) = Pixmap::new_transparent(tw, th) {
                                            for (i, &v) in ts.iter().enumerate() {
                                                sp.data[i * 4 + 3] = v;
                                            }
                                            sp.periodic_box_filter(dens_x / k, dens_y / k);
                                            for (i, v) in ts.iter_mut().enumerate() {
                                                *v = sp.data[i * 4 + 3];
                                            }
                                        }
                                    }
                                }
                                let sh_arc = tile_shape.map(Arc::new);
                                let arc = Arc::new(tile_pix);
                                if let Some(r) = pat_ref {
                                    if self.form_cache.pattern_tile.len() < 128 {
                                        self.form_cache.pattern_tile.insert(
                                            (r, tw, th, tile_key_for(tile_samples)),
                                            (Arc::clone(&arc), sh_arc.clone()),
                                        );
                                    }
                                }
                                Some((arc, sh_arc, tile_samples))
                            } else {
                                None
                            };
                            if let Some((tile_pix, tile_shape, tile_samples)) = tile_arc {
                                if self.knockout
                                    || self.group_alpha.is_some()
                                    || self.group_shape.is_some()
                                {
                                    if let Some(mut tmp) = Pixmap::new_transparent(
                                        self.pixmap.width,
                                        self.pixmap.height,
                                    ) {
                                        tmp.draw_tiled_pixmap(
                                            &tile_pix,
                                            [bb_x0, bb_y0, bb_x0 + x_step, bb_y0 + y_step],
                                            x_step,
                                            y_step,
                                            base_ctm,
                                            1.0,
                                            BlendMode::Normal,
                                            mask,
                                            tile_samples,
                                        );
                                        let tmp_shape: Option<Vec<u8>> = tile_shape.as_deref().and_then(|ts| {
                                            let w = self.pixmap.width as usize;
                                            let h = self.pixmap.height as usize;
                                            if ts.iter().all(|&v| v == 255) {
                                                let mut sh = vec![0u8; w * h];
                                                let mr = mask.clip_ref(0, 0, w, h);
                                                for y in 0..h {
                                                    let row = y * w;
                                                    for x in 0..w {
                                                        sh[row + x] = mr.at(row, x, y);
                                                    }
                                                }
                                                Some(sh)
                                            } else if let Some(mut sh_tile) = Pixmap::new_transparent(tw, th) {
                                                for (i, &v) in ts.iter().enumerate() {
                                                    sh_tile.data[i * 4 + 3] = v;
                                                }
                                                if let Some(mut sh_pix) = Pixmap::new_transparent(
                                                    self.pixmap.width,
                                                    self.pixmap.height,
                                                ) {
                                                    sh_pix.draw_tiled_pixmap(
                                                        &sh_tile,
                                                        [bb_x0, bb_y0, bb_x0 + x_step, bb_y0 + y_step],
                                                        x_step,
                                                        y_step,
                                                        base_ctm,
                                                        1.0,
                                                        BlendMode::Normal,
                                                        mask,
                                                        tile_samples,
                                                    );
                                                    Some(
                                                        sh_pix
                                                            .data
                                                            .chunks_exact(4)
                                                            .map(|c| c[3])
                                                            .collect(),
                                                    )
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            }
                                        });
                                        self.pixmap.composite_over_at_ex(
                                            &tmp,
                                            0,
                                            0,
                                            paint_alpha,
                                            self.gstate.blend_mode,
                                            None,
                                            self.knockout,
                                            self.group_backdrop.as_deref(),
                                            tmp_shape.as_deref(),
                                            self.group_alpha.as_deref_mut(),
                                            self.group_shape.as_deref_mut(),
                                        );
                                    }
                                } else {
                                    self.pixmap.draw_tiled_pixmap(
                                        &tile_pix,
                                        [bb_x0, bb_y0, bb_x0 + x_step, bb_y0 + y_step],
                                        x_step,
                                        y_step,
                                        base_ctm,
                                        paint_alpha,
                                        self.gstate.blend_mode,
                                        mask,
                                        tile_samples,
                                    );
                                }
                                if pat_ref.is_some() {
                                    self.active_patterns.pop();
                                }
                                self.pattern_depth -= 1;
                                return;
                            }
                        }

                        // General fallback path (large zoomed-in cells or overlapping BBox > Step).
                        if nx.saturating_mul(ny) <= 16_384 {
                            if let Some(mut temp_pix) = Pixmap::new_transparent(roi_w, roi_h) {
                                let shift = [1.0, 0.0, 0.0, 1.0, -(mx0 as f64), -(my0 as f64)];
                                let roi_base_ctm = mat_mul(base_ctm, shift);
                                let mut bp = Path::new();
                                let _ = bp.rect(bb_x0, bb_y0, bb_x1 - bb_x0, bb_y1 - bb_y0, self.limits);

                                let mut overdraw_px: u64 = 0;
                                // Cells that cannot overlap are each drawn on their own and summed: the
                                // anti-aliased edges they share then add up to full coverage, where
                                // painting one over the other would leave a lighter seam (conflation).
                                let disjoint = !wrap_x && !wrap_y;
                                'pat_fallback: for iy in iy0..=iy1 {
                                    for ix in ix0..=ix1 {
                                        let t = [
                                            1.0,
                                            0.0,
                                            0.0,
                                            1.0,
                                            ix as f64 * x_step,
                                            iy as f64 * y_step,
                                        ];
                                        let mut cell_ctm = mat_mul(t, roi_base_ctm);
                                        let mut dev_bp = bp.transform(cell_ctm);
                                        let (mut lx, mut ly, mut lw, mut lh) = (0u32, 0u32, roi_w, roi_h);
                                        if let Some(bb) = dev_bp.bounds() {
                                            if bb[2] <= 0.0
                                                || bb[0] >= roi_w as f64
                                                || bb[3] <= 0.0
                                                || bb[1] >= roi_h as f64
                                            {
                                                continue;
                                            }
                                            let cx0 = bb[0].max(0.0);
                                            let cy0 = bb[1].max(0.0);
                                            let cx1 = bb[2].min(roi_w as f64);
                                            let cy1 = bb[3].min(roi_h as f64);
                                            overdraw_px = overdraw_px.saturating_add(
                                                ((cx1 - cx0) * (cy1 - cy0)).ceil() as u64,
                                            );
                                            if overdraw_px > 24_000_000 {
                                                break 'pat_fallback;
                                            }
                                            if disjoint {
                                                lx = cx0.floor() as u32;
                                                ly = cy0.floor() as u32;
                                                lw = (cx1.ceil() as u32).min(roi_w).saturating_sub(lx).max(1);
                                                lh = (cy1.ceil() as u32).min(roi_h).saturating_sub(ly).max(1);
                                                let local = [1.0, 0.0, 0.0, 1.0, -(lx as f64), -(ly as f64)];
                                                cell_ctm = mat_mul(cell_ctm, local);
                                                dev_bp = bp.transform(cell_ctm);
                                            }
                                        } else {
                                            continue;
                                        }
                                        let cell_clip_opt = if crate::raster::path_covers_rect(
                                            &dev_bp,
                                            0.0,
                                            0.0,
                                            lw as f64,
                                            lh as f64,
                                        ) {
                                            None
                                        } else if let Some(mut cell_clip) = ClipMask::full(lw, lh) {
                                            cell_clip.intersect_path(&dev_bp, FillRule::NonZero);
                                            Some(Arc::new(cell_clip))
                                        } else {
                                            continue;
                                        };

                                        let mut gs = GraphicsState {
                                            ctm: cell_ctm,
                                            clip: cell_clip_opt,
                                            fill_alpha: 1.0,
                                            stroke_alpha: 1.0,
                                            blend_mode: BlendMode::Normal,
                                            ..Default::default()
                                        };
                                        if paint_type == 2 {
                                            let (pcs, pcol) = if is_stroke {
                                                (&saved_scs, &saved_scol)
                                            } else {
                                                (&saved_cs, &saved_col)
                                            };
                                            gs.fill_cs = pcs.clone();
                                            gs.fill_color = pcol.clone();
                                            gs.stroke_cs = pcs.clone();
                                            gs.stroke_color = pcol.clone();
                                        }
                                        let mut cell_pix = if disjoint { Pixmap::new_transparent(lw, lh) } else { None };
                                        if disjoint && cell_pix.is_none() {
                                            continue;
                                        }
                                        let target = match cell_pix.as_mut() {
                                            Some(p) => p,
                                            None => &mut temp_pix,
                                        };
                                        let mut sub = Interpreter {
                                            doc: self.doc,
                                            pixmap: target,
                                            initial_ctm: cell_ctm,
                                            gstate: gs,
                                            gstate_stack: Vec::new(),
                                            current_path: Path::new(),
                                            pending_clip: None,
                                            pending_clip_fill: None,
                                            clip_fill_chain: None,
                                            clip_batch: Vec::new(),
                                            clip_batch_bbox: [0; 4],
                                            text_matrix: IDENTITY_MAT,
                                            text_line_matrix: IDENTITY_MAT,
                                            font_cache: self.font_cache,
                                            named_font_cache: self.named_font_cache,
                                            res_scope: pat_scope,
                                            next_scope: self.next_scope,
                                            form_cache: self.form_cache,
                                            smask_img_cache: self.smask_img_cache,
                                            limits: self.limits,
                                            op_count: self.op_count,
                                            form_op_count: self.form_op_count,
                                            form_calls: self.form_calls,
form_pixels: self.form_pixels,
                                            smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                            glyph_draws: self.glyph_draws,
                                            text_steps: self.text_steps,
                                            image_pixels_decoded: self.image_pixels_decoded,
                                            depth: self.depth + 1,
                                            pattern_depth: self.pattern_depth,
                                            in_pattern_mean: self.in_pattern_mean,
                                            in_compat: false,
                                            text_clip_path: Path::new(),
                                            text_fill_path: None,
                                            text_backdrop: None,
                                            ko_spare: None,
                                            text_ko_scan: None,
                                            text_width_table: None,
                                            oc_stack: Vec::new(),
                                            type3_d0_mode: paint_type == 2,
                                            type3_saw_d0: false,
                                            type3_wx: None,
                                            knockout: false,
                                            group_backdrop: None,
                                            group_alpha: None,
                                            group_shape: None,
                                            active_forms: self.active_forms.clone(),
                                            active_patterns: self.active_patterns.clone(),
                                            active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                                        };
                                        let _ = sub.execute_stream(&pat_bytes, &pat_res);
                                        self.op_count = sub.op_count;
                                        self.form_op_count = sub.form_op_count;
                                        self.form_calls = sub.form_calls;
        self.form_pixels = sub.form_pixels;
                                        self.smask_calls = sub.smask_calls;
                                        self.glyph_draws = sub.glyph_draws;
                                        if let Some(cp) = cell_pix.as_ref() {
                                            temp_pix.add_disjoint_at(cp, lx, ly, 1);
                                        }
                                        if self.op_count > self.limits.max_content_ops {
                                            break;
                                        }
                                    }
                                    if self.op_count > self.limits.max_content_ops {
                                        break;
                                    }
                                }

                                self.pixmap.composite_over_at_ex(
                                    &temp_pix,
                                    mx0,
                                    my0,
                                    paint_alpha,
                                    self.gstate.blend_mode,
                                    Some(mask),
                                    self.knockout,
                                    self.group_backdrop.as_deref(),
                                    None,
                                    self.group_alpha.as_deref_mut(),
                                    self.group_shape.as_deref_mut(),
                                );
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

    /// If `cs_obj` refers to a `/Pattern` color space (directly or via `/Resources /ColorSpace`),
    /// returns `Some(Some(base_cs))` for `[/Pattern /BaseCS]` or `Some(None)` for unparameterized `/Pattern`.
    fn resolve_pattern_cs(
        &mut self,
        cs_obj: &PdfObject,
        resources: &Dict,
    ) -> Option<Option<ColorSpace>> {
        let resolved = match cs_obj {
            PdfObject::Name(n) if n == "Pattern" => return Some(None),
            PdfObject::Name(n) => {
                let cs_map = resources
                    .get("ColorSpace")
                    .and_then(|o| self.doc.resolve(o).ok())?;
                let entry = cs_map.dict_get(n)?;
                self.doc.resolve(entry).ok()?
            }
            other => self.doc.resolve(other).ok()?,
        };
        if resolved.as_name() == Some("Pattern") {
            return Some(None);
        }
        if let Some(arr) = resolved.as_array() {
            if arr.first().and_then(|o| o.as_name()) == Some("Pattern") {
                if let Some(base) = arr.get(1) {
                    return Some(Some(self.resolve_colorspace(base, resources, 0)));
                }
                return Some(None);
            }
        }
        None
    }

    fn resolve_colorspace(&mut self, obj: &PdfObject, resources: &Dict, depth: usize) -> ColorSpace {
        if depth > self.limits.max_recursion_depth {
            return ColorSpace::DeviceRGB;
        }
        let resolved = match obj {
            PdfObject::Name(n) => match n.as_str() {
                "DeviceGray" => return ColorSpace::DeviceGray,
                "DeviceRGB" => return ColorSpace::DeviceRGB,
                "DeviceCMYK" => return ColorSpace::DeviceCMYK,
                other => {
                    // ISO 32000 §8.6.2: short names like /G, /RGB, /CMYK are only abbreviations
                    // in inline images; in content streams check /Resources /ColorSpace first.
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
                    return match other {
                        "G" => ColorSpace::DeviceGray,
                        "CMYK" => ColorSpace::DeviceCMYK,
                        _ => ColorSpace::DeviceRGB,
                    };
                }
            },
            other => self.doc.resolve(other).unwrap_or(PdfObject::Null),
        };

        if let PdfObject::Name(_) = &resolved {
            return self.resolve_colorspace(&resolved, resources, depth + 1);
        }

        if let Some(arr) = resolved.as_array() {
            let cs_name = arr.first().and_then(|o| o.as_name()).unwrap_or("");
            match cs_name {
                "DeviceGray" | "G" => return ColorSpace::DeviceGray,
                "DeviceRGB" | "RGB" => return ColorSpace::DeviceRGB,
                "DeviceCMYK" | "CMYK" => return ColorSpace::DeviceCMYK,
                "ICCBased" => {
                    if let Some(stm_obj) = arr.get(1) {
                        let stm_ref = stm_obj.as_ref();
                        if let Some(r) = stm_ref {
                            if let Some(cached) = self.form_cache.icc_cache.get(&r) {
                                return cached.clone();
                            }
                        }
                        if let Ok(stm) = self.doc.resolve(stm_obj) {
                            let n = stm.dict_get("N").and_then(|o| o.as_int()).unwrap_or(3);
                            let mut out_cs = None;
                            if (n == 1 || n == 3) && stm.as_stream().is_some() {
                                if let Some(s) = stm.as_stream() {
                                    if let Ok(icc_bytes) = self.doc.decode_stream(s, stm_ref) {
                                        if let Some(icc_cs) =
                                            crate::color::parse_icc_profile(&icc_bytes, n)
                                        {
                                            out_cs = Some(icc_cs);
                                        }
                                    }
                                }
                            }
                            let res_cs = out_cs.unwrap_or_else(|| match n {
                                1 => ColorSpace::DeviceGray,
                                4 => ColorSpace::DeviceCMYK,
                                _ => ColorSpace::DeviceRGB,
                            });
                            if let Some(r) = stm_ref {
                                if self.form_cache.icc_cache.len() < 64 {
                                    self.form_cache.icc_cache.insert(r, res_cs.clone());
                                }
                            }
                            return res_cs;
                        }
                    }
                    return ColorSpace::DeviceRGB;
                }
                "CalGray" => {
                    let gamma = arr
                        .get(1)
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| o.dict_get("Gamma").cloned())
                        .and_then(|o| o.as_f64())
                        .unwrap_or(1.0);
                    return ColorSpace::CalGray { gamma };
                }
                "CalRGB" => {
                    let d = arr.get(1).and_then(|o| self.doc.resolve(o).ok());
                    let white_point = d
                        .as_ref()
                        .and_then(|o| o.dict_get("WhitePoint"))
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| {
                            let a = o.as_array()?;
                            Some([
                                a.first()?.as_f64()?,
                                a.get(1)?.as_f64()?,
                                a.get(2)?.as_f64()?,
                            ])
                        })
                        .unwrap_or([0.95047, 1.0, 1.08883]);
                    let gamma = d
                        .as_ref()
                        .and_then(|o| o.dict_get("Gamma"))
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| {
                            let a = o.as_array()?;
                            Some([
                                a.first().and_then(|v| v.as_f64()).unwrap_or(1.0),
                                a.get(1).and_then(|v| v.as_f64()).unwrap_or(1.0),
                                a.get(2).and_then(|v| v.as_f64()).unwrap_or(1.0),
                            ])
                        })
                        .unwrap_or([1.0, 1.0, 1.0]);
                    let matrix = d
                        .as_ref()
                        .and_then(|o| o.dict_get("Matrix"))
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| {
                            let a = o.as_array()?;
                            if a.len() < 9 {
                                return None;
                            }
                            let mut m = [0.0f64; 9];
                            for i in 0..9 {
                                m[i] = a[i].as_f64()?;
                            }
                            Some(m)
                        })
                        .unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
                    return ColorSpace::CalRGB {
                        white_point,
                        gamma,
                        matrix,
                    };
                }
                "Lab" => {
                    let d = arr.get(1).and_then(|o| self.doc.resolve(o).ok());
                    let white_point = d
                        .as_ref()
                        .and_then(|o| o.dict_get("WhitePoint"))
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| {
                            let a = o.as_array()?;
                            Some([
                                a.first()?.as_f64()?,
                                a.get(1)?.as_f64()?,
                                a.get(2)?.as_f64()?,
                            ])
                        })
                        .unwrap_or([0.95047, 1.0, 1.08883]);
                    let range = d
                        .as_ref()
                        .and_then(|o| o.dict_get("Range"))
                        .and_then(|o| self.doc.resolve(o).ok())
                        .and_then(|o| {
                            let a = o.as_array()?;
                            Some([
                                a.first().and_then(|v| v.as_f64()).unwrap_or(-100.0),
                                a.get(1).and_then(|v| v.as_f64()).unwrap_or(100.0),
                                a.get(2).and_then(|v| v.as_f64()).unwrap_or(-100.0),
                                a.get(3).and_then(|v| v.as_f64()).unwrap_or(100.0),
                            ])
                        })
                        .unwrap_or([-100.0, 100.0, -100.0, 100.0]);
                    return ColorSpace::Lab { white_point, range };
                }
                "Indexed" | "I" => {
                    if arr.len() >= 4 {
                        let base = Box::new(self.resolve_base_colorspace(&arr[1], resources, depth + 1));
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
                        let is_none = self
                            .doc
                            .resolve(&arr[1])
                            .ok()
                            .and_then(|o| o.as_name().map(|s| s == "None"))
                            .unwrap_or(false);
                        let alternate =
                            Box::new(self.resolve_base_colorspace(&arr[2], resources, depth + 1));
                        let tint = self.load_function(&arr[3]);
                        return ColorSpace::Separation {
                            is_none,
                            alternate,
                            tint_transform: tint,
                        };
                    }
                }
                "DeviceN" => {
                    if arr.len() >= 4 {
                        let names = self
                            .doc
                            .resolve(&arr[1])
                            .ok()
                            .and_then(|o| o.as_array().map(|a| a.to_vec()))
                            .unwrap_or_default();
                        let n_components = names.len().max(1);
                        let all_none = !names.is_empty()
                            && names.iter().all(|o| o.as_name() == Some("None"));
                        let alternate =
                            Box::new(self.resolve_base_colorspace(&arr[2], resources, depth + 1));
                        let tint = self.load_function(&arr[3]);
                        return ColorSpace::DeviceN {
                            n_components,
                            all_none,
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

    fn resolve_named_font(&mut self, name: &str, resources: &Dict) -> ActiveFont {
        if let Some(af) = self
            .named_font_cache
            .get(&self.res_scope)
            .and_then(|m| m.get(name))
        {
            return af.clone();
        }
        let af = match resources.get("Font") {
            Some(PdfObject::Dict(d)) => match d.get(name) {
                Some(obj) => self.resolve_font_object(obj, resources),
                None => ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name(name))),
            },
            Some(o) => match self
                .doc
                .resolve(o)
                .ok()
                .and_then(|m| m.dict_get(name).cloned())
            {
                Some(obj) => self.resolve_font_object(&obj, resources),
                None => ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name(name))),
            },
            None => ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name(name))),
        };
        let map = self.named_font_cache.entry(self.res_scope).or_default();
        if map.len() < 16_384 {
            map.insert(name.to_owned(), af.clone());
        }
        af
    }

    fn resolve_font_object(&mut self, obj: &PdfObject, resources: &Dict) -> ActiveFont {
        let obj_ref = obj.as_ref();
        if let Some(r) = obj_ref {
            if let Some(cached) = self.font_cache.get(&r) {
                return ActiveFont::Loaded(cached.clone());
            }
        }
        let owned_resolved;
        let fdict = match obj {
            PdfObject::Dict(d) => d,
            other => {
                let Ok(r) = self.doc.resolve(other) else {
                    return ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name(
                        "Helvetica",
                    )));
                };
                owned_resolved = r;
                let Some(d) = owned_resolved.as_dict() else {
                    return ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name(
                        "Helvetica",
                    )));
                };
                d
            }
        };
        let subtype = fdict.get("Subtype").and_then(|o| o.as_name()).unwrap_or("");
        if subtype == "Type3" {
            return ActiveFont::Type3 {
                dict: Arc::new(fdict.clone()),
                resources: Arc::new(resources.clone()),
                obj: obj_ref,
            };
        }
        let prefetched = obj_ref.and_then(|r| self.form_cache.font_prefetch.get(&r)).cloned();
        let fl = self.font_load();
        let arc = match prefetched {
            Some(cell) => cell.get_or_load(|| Arc::new(fl.load_font_dict(fdict))),
            None => Arc::new(fl.load_font_dict(fdict)),
        };
        if let Some(r) = obj_ref {
            self.font_cache.insert(r, arc.clone());
        }
        ActiveFont::Loaded(arc)
    }

    fn font_load(&self) -> FontLoad<'a> {
        FontLoad { doc: self.doc, limits: self.limits }
    }


    fn flush_cov_layer(&mut self) {
        self.flush_cov_only();
        self.flush_dot_layer();
    }

    fn flush_cov_only(&mut self) {
        if let Some(layer) = self.cov_layer.as_mut() {
            layer.flush_into(self.pixmap);
        }
    }

    fn flush_dot_layer(&mut self) {
        if let Some(layer) = self.dot_layer.as_mut() {
            layer.flush_into(self.pixmap);
        }
    }

    /// Queues tiny opaque marks in the dot layer when the paint allows it (Normal blend, opaque,
    /// no soft mask or group state); `add` draws them. Returns `false`, having flushed the layer,
    /// when the marks must be painted individually.
    fn try_dot_layer(&mut self, rgb: [f32; 3], alpha: f32, add: impl FnOnce(&mut DotLayer)) -> bool {
        let ok = alpha >= 1.0
            && self.gstate.blend_mode == BlendMode::Normal
            && self.gstate.smask.is_none()
            && !self.knockout
            && self.group_backdrop.is_none()
            && self.group_alpha.is_none()
            && self.group_shape.is_none();
        if !ok {
            self.flush_dot_layer();
            return false;
        }
        let (w, h) = (self.pixmap.width, self.pixmap.height);
        if self.dot_layer.as_ref().is_some_and(|l| !l.fits(w, h)) {
            self.flush_dot_layer();
            self.dot_layer = None;
        }
        if self.dot_layer.is_none() {
            match DotLayer::new(w, h) {
                Some(l) => self.dot_layer = Some(Box::new(l)),
                None => return false,
            }
        }
        let clip = self.gstate.clip.clone();
        let Some(layer) = self.dot_layer.as_mut() else {
            return false;
        };
        if !layer.accepts(rgb, clip.as_ref()) {
            layer.flush_into(self.pixmap);
        }
        layer.set_paint(rgb, clip.as_ref());
        add(layer);
        true
    }

    /// Sub-pixel dashed strokes are translucent strips that typically tile an area; summing them
    /// in a coverage layer keeps the seams between abutting strips from showing the backdrop.
    fn try_cov_layer_stroke(
        &mut self,
        outline: &Path,
        rgb: [f32; 3],
        alpha: f32,
        clip: Option<&ClipMask>,
    ) -> bool {
        // Undashed strokes flush the layer in `paint_path`, so only dashed ones can share it.
        if self.gstate.stroke.dash_array.is_empty()
            || self.gstate.blend_mode != BlendMode::Normal
            || self.knockout
            || self.group_backdrop.is_some()
            || self.group_alpha.is_some()
            || self.group_shape.is_some()
            || outline.total_points() > CoverageLayer::MAX_EDGES
        {
            return false;
        }
        if self.cov_layer.is_none() {
            match CoverageLayer::new(self.pixmap.width, self.pixmap.height) {
                Some(l) => self.cov_layer = Some(Box::new(l)),
                None => return false,
            }
        }
        let Some(layer) = self.cov_layer.as_mut() else {
            return false;
        };
        if layer.add_path(outline, FillRule::NonZero, rgb, alpha, clip) {
            return true;
        }
        layer.flush_into(self.pixmap);
        layer.add_path(outline, FillRule::NonZero, rgb, alpha, clip)
    }

    /// Starts keeping the backdrop of the text object that begins at `data[pos..]` when its glyphs
    /// may have to knock each other out (§9.3.8): only translucent fills need it, so a text object
    /// that starts opaque and never runs `gs` paints its glyphs directly.
    fn begin_text_knockout(&mut self, data: &[u8], pos: usize) {
        let translucent = self.gstate.text_knockout
            && self.gstate.blend_mode == BlendMode::Normal
            && (self.gstate.fill_alpha < 1.0 || self.gstate.smask.is_some());
        if translucent {
            self.text_backdrop = Some(self.new_text_knockout());
        } else {
            self.text_ko_scan = Some((data.as_ptr() as usize, data.len(), pos));
        }
    }

    /// Before a text-showing operator: the backdrop is only needed once a glyph paints, so the
    /// scan of the text object for `gs`/`BI`/nested `BT` waits until then.
    fn prepare_text_knockout(&mut self, data: &[u8]) {
        let Some((ptr, len, pos)) = self.text_ko_scan else { return };
        if self.text_glyphs_culled() {
            return;
        }
        self.text_ko_scan = None;
        let same_slice = data.as_ptr() as usize == ptr && data.len() == len;
        if !same_slice || text_object_may_set_gstate(data, pos) {
            self.text_backdrop = Some(self.new_text_knockout());
        }
    }

    /// Whether `draw_text_bytes` would only advance past the glyphs (too small to see).
    fn text_glyphs_culled(&self) -> bool {
        if matches!(self.gstate.active_font, Some(ActiveFont::Type3 { .. }))
            || self.text_collector.is_some()
            || self.gstate.text_render_mode != 0
            || self.is_hidden()
        {
            return false;
        }
        let ctm = &self.gstate.ctm;
        let ctm_scale = (ctm[0].hypot(ctm[1]) * ctm[2].hypot(ctm[3])).sqrt();
        let tm = &self.text_matrix;
        let tm_scale = (tm[0].hypot(tm[1]) * tm[2].hypot(tm[3])).sqrt();
        (self.gstate.font_size.abs() * tm_scale * ctm_scale).max(0.0) < 0.5
    }

    /// `BT` (`begin`) or `ET`, including what `exec_op` flushes before them.
    fn text_object_op(&mut self, begin: bool) {
        self.flush_text_fill();
        self.flush_text_knockout();
        if let Some(ko) = self.text_backdrop.take() {
            self.ko_spare = Some(ko);
        }
        self.text_ko_scan = None;
        if begin {
            self.flush_pending_clip_fill();
            self.text_matrix = IDENTITY_MAT;
            self.text_line_matrix = IDENTITY_MAT;
            self.text_clip_path.clear();
            self.text_fill_path = Some(Path::new());
        } else {
            self.text_fill_path = None;
            if !self.text_clip_path.is_empty() {
                let cp = std::mem::take(&mut self.text_clip_path);
                self.apply_clip_path(&cp, FillRule::NonZero);
            }
        }
    }

    fn new_text_knockout(&mut self) -> Box<TextKnockout> {
        match self.ko_spare.take() {
            Some(mut ko) => {
                ko.reset();
                ko
            }
            None => Box::default(),
        }
    }

    fn flush_text_knockout(&mut self) {
        if self.pending_text_ko {
            self.flush_pending_text();
        }
        if let Some(ko) = self.text_backdrop.as_deref_mut() {
            ko.flush(self.pixmap);
        }
    }

    fn flush_text_fill(&mut self) {
        let Some(path) = self.text_fill_path.as_mut().filter(|path| !path.is_empty()) else {
            return;
        };
        let path = std::mem::take(path);
        let clip = self.effective_clip();
        self.pixmap.fill_path_ex(
            &path,
            FillRule::NonZero,
            self.gstate.fill_cs.to_rgb(&self.gstate.fill_color),
            self.gstate.fill_alpha,
            self.gstate.blend_mode,
            clip.as_deref(),
            self.knockout,
            self.group_backdrop.as_deref(),
            self.group_alpha.as_deref_mut(),
            self.group_shape.as_deref_mut(),
        );
    }

    fn draw_text_bytes(&mut self, bytes: &[u8], resources: &Dict) -> Result<()> {
        self.flush_pending_clip_fill();
        let active = match self.gstate.active_font.clone() {
            Some(af) => af,
            None => ActiveFont::Loaded(Arc::new(LoadedFont::from_standard_name("Helvetica"))),
        };
        let font = match active {
            ActiveFont::Type3 {
                dict,
                resources: font_res,
                obj,
            } => {
                self.flush_pending_text();
                self.flush_text_fill();
                self.flush_text_knockout();
                // Type 3 fonts can have arbitrary /FontMatrix scales (e.g. [1 0 0 1 0 0] with
                // 0.12 Tf), so never apply LoadedFont subpixel culling before dispatching them.
                return self.draw_type3_text(&dict, obj, bytes, &font_res);
            }
            ActiveFont::Loaded(f) => f,
        };
        let tfs = self.gstate.font_size;
        let trm_mode = self.gstate.text_render_mode;
        let hidden = self.is_hidden();
        let ctm_scale = (self.gstate.ctm[0].hypot(self.gstate.ctm[1])
            * self.gstate.ctm[2].hypot(self.gstate.ctm[3]))
        .sqrt();
        let tm_scale = (self.text_matrix[0].hypot(self.text_matrix[1])
            * self.text_matrix[2].hypot(self.text_matrix[3]))
        .sqrt();
        let glyph_px_est = (tfs.abs() * tm_scale * ctm_scale).max(0.0);
        // Sub-half-pixel visible non-clipping text (`< 0.5 px` tall, e.g. deep zoom labels in
        // `abismo`): skip immediately before incrementing `text_steps` or touching clip state.
        // Note: hidden OCG text MUST still advance `self.text_matrix` (`capa_texto`).
        let is_vert = font.is_vertical;
        let th = self.gstate.horiz_scale / 100.0;
        let tr = self.gstate.text_rise;
        if self.text_collector.is_none() && !hidden && glyph_px_est < 0.5 && trm_mode == 0 {
            // Unseen glyphs still advance the text position (ISO 32000 §9.4.4).
            if !is_vert && !font.is_cid && font.code_byte_lens.is_empty() {
                let mut table = self
                    .text_width_table
                    .take()
                    .filter(|(f, _)| Arc::ptr_eq(f, &font))
                    .unwrap_or_else(|| (Arc::clone(&font), Box::new([f64::NAN; 256])));
                for &b in bytes {
                    let code = u32::from(b);
                    let mut width = table.1[b as usize];
                    if width.is_nan() {
                        width = font.advance_width_with_len(code, 1, font.decode_code_with_len(code, 1));
                        table.1[b as usize] = width;
                    }
                    let space_adj = if b == 0x20 { self.gstate.word_space } else { 0.0 };
                    let tx = (width / 1000.0 * tfs + self.gstate.char_space + space_adj) * th;
                    self.text_matrix = mat_mul([1.0, 0.0, 0.0, 1.0, tx, 0.0], self.text_matrix);
                }
                self.text_width_table = Some(table);
                return Ok(());
            }
            let mut i = 0;
            while i < bytes.len() {
                let (code, adv_bytes) = font.next_code(bytes, i);
                i += adv_bytes;
                let ch = font.decode_code_with_len(code, adv_bytes);
                let width = font.advance_width_with_len(code, adv_bytes, ch);
                let space_adj = if adv_bytes == 1 && code == 0x20 {
                    self.gstate.word_space
                } else {
                    0.0
                };
                let advance = if is_vert {
                    let [w1y, _, _] = font.vertical_metrics(code, adv_bytes, width);
                    let ty = (w1y / 1000.0) * tfs + self.gstate.char_space + space_adj;
                    [1.0, 0.0, 0.0, 1.0, 0.0, ty]
                } else {
                    let tx = (width / 1000.0 * tfs + self.gstate.char_space + space_adj) * th;
                    [1.0, 0.0, 0.0, 1.0, tx, 0.0]
                };
                self.text_matrix = mat_mul(advance, self.text_matrix);
            }
            return Ok(());
        }

        if self.text_collector.is_some() {
            let mut i = 0;
            while i < bytes.len() {
                self.text_steps += 1;
                if self.text_steps >= 200_000 {
                    break;
                }
                let (code, adv_bytes) = font.next_code(bytes, i);
                i += adv_bytes;
                let ch = font.decode_code_with_len(code, adv_bytes);
                let width = font.advance_width_with_len(code, adv_bytes, ch);
                let w0 = width / 1000.0;
                let vertical = is_vert.then(|| font.vertical_metrics(code, adv_bytes, width));
                let mut t_state = [tfs * th, 0.0, 0.0, tfs, 0.0, tr];
                if let Some([_, vx, vy]) = vertical {
                    t_state[4] = -(vx / 1000.0) * tfs * th;
                    t_state[5] = tr - (vy / 1000.0) * tfs;
                }
                let trm = mat_mul(mat_mul(t_state, self.text_matrix), self.gstate.ctm);
                if !hidden {
                    let gw = if w0 > 0.01 { w0 } else { 0.5 };
                    let c0 = mat_transform_point(trm, 0.0, -0.22);
                    let c1 = mat_transform_point(trm, gw, -0.22);
                    let c2 = mat_transform_point(trm, gw, 0.85);
                    let c3 = mat_transform_point(trm, 0.0, 0.85);
                    let x0 = c0.0.min(c1.0).min(c2.0).min(c3.0);
                    let y0 = c0.1.min(c1.1).min(c2.1).min(c3.1);
                    let x1 = c0.0.max(c1.0).max(c2.0).max(c3.0);
                    let y1 = c0.1.max(c1.1).max(c2.1).max(c3.1);
                    let base0 = mat_transform_point(trm, 0.0, 0.0);
                    let base1 = mat_transform_point(trm, gw, 0.0);
                    let font_h = (trm[2].hypot(trm[3])).max(trm[0].hypot(trm[1])).max(2.0);
                    if let Some(ref mut col) = self.text_collector {
                        col.push_char(ch, x0, y0, x1, y1, base0.1, base0.0, base1.0, font_h);
                    }
                }
                let space_adj = if adv_bytes == 1 && code == 0x20 {
                    self.gstate.word_space
                } else {
                    0.0
                };
                let advance = if let Some([w1y, _, _]) = vertical {
                    let ty = (w1y / 1000.0) * tfs + self.gstate.char_space + space_adj;
                    [1.0, 0.0, 0.0, 1.0, 0.0, ty]
                } else {
                    let tx = (w0 * tfs + self.gstate.char_space + space_adj) * th;
                    [1.0, 0.0, 0.0, 1.0, tx, 0.0]
                };
                self.text_matrix = mat_mul(advance, self.text_matrix);
            }
            return Ok(());
        }

        let eff_clip = if !hidden && trm_mode != 3 {
            self.effective_clip()
        } else {
            None
        };
        let skip_tiny = glyph_px_est < 0.05 && trm_mode == 0;
        let pw = self.pixmap.width as f64;
        let ph = self.pixmap.height as f64;
        let pad = glyph_px_est.max(4.0) * 3.0;
        let glyph_limit = MAX_GLYPH_DRAWS;
        let step_limit = 200_000usize;

        let simple_fill_text = trm_mode == 0
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none();
        // Glyphs of a knockout text object (§9.3.8) are each composited over the text object's
        // initial backdrop: `text_backdrop` keeps it wherever earlier glyphs painted.
        let text_ko = simple_fill_text
            && self.gstate.text_knockout
            && self.text_backdrop.is_some()
            && self.gstate.blend_mode == BlendMode::Normal
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none();
        let ko_translucent =
            text_ko && (self.gstate.fill_alpha < 1.0 || self.gstate.smask.is_some());
        if !ko_translucent {
            // Queued translucent glyphs and pending opaque knockout glyphs never coexist, so the
            // pending ones can stay queued here.
            if let Some(ko) = self.text_backdrop.as_deref_mut() {
                ko.flush(self.pixmap);
            }
        }
        let batch_fill = simple_fill_text
            && !text_ko
            && self.gstate.text_knockout
            && self.text_fill_path.is_some()
            && (self.gstate.fill_alpha < 1.0 || self.gstate.smask.is_some());
        let can_glyph_cache = simple_fill_text
            && !batch_fill
            && !self.knockout
            && self.gstate.blend_mode == BlendMode::Normal
            && self.group_alpha.is_none()
            && self.group_shape.is_none();
        let can_stroke_text_cache = matches!(trm_mode, 1 | 2)
            && !self.knockout
            && self.gstate.blend_mode == BlendMode::Normal
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.fill_pattern.is_none()
            && self.gstate.stroke_pattern.is_none()
            && self.gstate.stroke.dash_array.is_empty();
        let cached_fill_rgb = if (simple_fill_text || (can_stroke_text_cache && trm_mode == 2))
            && !self.gstate.fill_cs.is_none()
        {
            self.gstate.fill_cs.to_rgb(&self.gstate.fill_color)
        } else {
            [0.0; 3]
        };
        let cached_stroke_rgb = if can_stroke_text_cache && !self.gstate.stroke_cs.is_none() {
            self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color)
        } else {
            [0.0; 3]
        };
        #[inline]
        fn norm_f32_bits(v: f64) -> u32 {
            let f = v as f32;
            if f == 0.0 { 0 } else { f.to_bits() }
        }
        let cached_text_stroke = if can_stroke_text_cache {
            let mut ts = self.gstate.stroke.clone();
            let t_scale = (self.gstate.ctm[0].hypot(self.gstate.ctm[1])
                * self.gstate.ctm[2].hypot(self.gstate.ctm[3]))
            .sqrt()
            .max(1e-6);
            ts.width *= t_scale;
            let cap_bits = match ts.cap {
                LineCap::Butt => 0u64,
                LineCap::Round => 1,
                LineCap::Square => 2,
            };
            let join_bits = match ts.join {
                LineJoin::Miter => 0u64,
                LineJoin::Round => 1,
                LineJoin::Bevel => 2,
            };
            let style_tag = ((norm_f32_bits(ts.width) as u64) << 32)
                ^ ((norm_f32_bits(ts.miter_limit) as u64) << 4)
                ^ (cap_bits << 2)
                ^ join_bits;
            Some((ts, style_tag))
        } else {
            None
        };

        // Glyph paints of the cached stroke path, kept in painting order so the coverage of a
        // run of small fills can be computed in parallel before compositing.
        let opaque_ko = text_ko && !ko_translucent;
        let batchable = (can_glyph_cache && !text_ko) || can_stroke_text_cache || (can_glyph_cache && opaque_ko);
        let same_clip = match (&self.pending_text_clip, &eff_clip) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !batchable || !same_clip || self.pending_text_ko != opaque_ko {
            self.flush_pending_text();
        }
        let mut text_ops = std::mem::take(&mut self.pending_text);
        let mut i = 0;
        while i < bytes.len() {
            self.text_steps += 1;
            if self.glyph_draws >= glyph_limit || self.text_steps >= step_limit {
                break;
            }
            let (code, adv_bytes) = font.next_code(bytes, i);
            i += adv_bytes;
            let ch = font.decode_code_with_len(code, adv_bytes);
            let width = font.advance_width_with_len(code, adv_bytes, ch);
            let w0 = width / 1000.0;
            let vertical = is_vert.then(|| font.vertical_metrics(code, adv_bytes, width));
            let mut t_state = [tfs * th, 0.0, 0.0, tfs, 0.0, tr];
            if let Some([_, vx, vy]) = vertical {
                t_state[4] = -(vx / 1000.0) * tfs * th;
                t_state[5] = tr - (vy / 1000.0) * tfs;
            }
            let trm = mat_mul(mat_mul(t_state, self.text_matrix), self.gstate.ctm);
            let on_screen = trm[4] >= -pad && trm[4] <= pw + pad && trm[5] >= -pad && trm[5] <= ph + pad;

            if !hidden && !skip_tiny && trm_mode != 3 && (on_screen || matches!(trm_mode, 4..=7)) {
                self.glyph_draws += 1;
                if ko_translucent {
                    if let Some(ko) = self.text_backdrop.as_deref_mut() {
                        let lin = [trm[0], trm[1], trm[2], trm[3]];
                        let key = (font.font_id, code, adv_bytes as u8, lin.map(norm_f32_bits), 0, 0);
                        ko.push_glyph(
                            self.pixmap,
                            key,
                            || font.glyph_outline_with_len(code, adv_bytes, ch, self.limits),
                            lin,
                            (trm[4], trm[5]),
                            cached_fill_rgb,
                            self.gstate.fill_alpha,
                            eff_clip.clone(),
                        );
                    }
                } else if can_glyph_cache && trm[4].is_finite() && trm[5].is_finite() {
                    let fx = trm[4].floor();
                    let fy = trm[5].floor();
                    let sub_x = ((trm[4] - fx) * 4.0).floor().clamp(0.0, 3.0) as u8;
                    let sub_y = ((trm[5] - fy) * 4.0).floor().clamp(0.0, 3.0) as u8;
                    let gkey: GlyphMaskKey = (
                        font.font_id,
                        code,
                        adv_bytes as u8,
                        [
                            norm_f32_bits(trm[0]),
                            norm_f32_bits(trm[1]),
                            norm_f32_bits(trm[2]),
                            norm_f32_bits(trm[3]),
                        ],
                        sub_x,
                        sub_y,
                    );
                    if !text_ko {
                        if let Some(mask) = self.form_cache.glyph_masks.get(&gkey) {
                            if text_ops.is_empty() {
                                self.pixmap.blit_glyph_mask(
                                    mask,
                                    fx as i32,
                                    fy as i32,
                                    cached_fill_rgb,
                                    self.gstate.fill_alpha,
                                    eff_clip.as_deref(),
                                );
                            } else {
                                text_ops.push(TextOp::Blit(
                                    mask.clone(),
                                    fx as i32,
                                    fy as i32,
                                    cached_fill_rgb,
                                    self.gstate.fill_alpha,
                                ));
                            }
                        } else {
                            text_ops.push(TextOp::NewMask(
                                gkey,
                                font.glyph_outline_with_len(code, adv_bytes, ch, self.limits),
                                trm,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                            ));
                            if text_ops.len() >= 256 {
                                self.flush_text_ops(&mut text_ops, eff_clip.as_deref());
                            }
                        }
                    } else {
                        // Knockout text: masks are rasterised in parallel at flush time, where each
                        // glyph's backdrop is saved right before it is painted.
                        if let Some(mask) = self.form_cache.glyph_masks.get(&gkey) {
                            text_ops.push(TextOp::Blit(
                                mask.clone(),
                                fx as i32,
                                fy as i32,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                            ));
                        } else {
                            text_ops.push(TextOp::NewMask(
                                gkey,
                                font.glyph_outline_with_len(code, adv_bytes, ch, self.limits),
                                trm,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                            ));
                        }
                        if text_ops.len() >= 256 {
                            self.flush_text_ops_ex(&mut text_ops, eff_clip.as_deref(), true);
                        }
                    }
                } else if let Some((ref text_stroke, style_tag)) = cached_text_stroke.as_ref().filter(|_| trm[4].is_finite() && trm[5].is_finite()) {
                    let fx = trm[4].floor();
                    let fy = trm[5].floor();
                    let sub_x = ((trm[4] - fx) * 4.0).floor().clamp(0.0, 3.0) as u8;
                    let sub_y = ((trm[5] - fy) * 4.0).floor().clamp(0.0, 3.0) as u8;
                    let lin_bits = [
                        norm_f32_bits(trm[0]),
                        norm_f32_bits(trm[1]),
                        norm_f32_bits(trm[2]),
                        norm_f32_bits(trm[3]),
                    ];
                    let mut outline_opt: Option<Arc<Path>> = None;
                    if trm_mode == 2 && !self.gstate.fill_cs.is_none() {
                        let fkey: GlyphMaskKey =
                            (font.font_id, code, adv_bytes as u8, lin_bits, sub_x, sub_y);
                        if let Some(mask) = self.form_cache.glyph_masks.get(&fkey) {
                            text_ops.push(TextOp::Blit(
                                mask.clone(),
                                fx as i32,
                                fy as i32,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                            ));
                        } else {
                            let outline =
                                font.glyph_outline_with_len(code, adv_bytes, ch, self.limits);
                            text_ops.push(TextOp::NewMask(
                                fkey,
                                Arc::clone(&outline),
                                trm,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                            ));
                            outline_opt = Some(outline);
                        }
                    }
                    if !self.gstate.stroke_cs.is_none() {
                        let spkey: GlyphStrokePathKey =
                            (font.font_id, code, adv_bytes as u8, lin_bits, *style_tag);
                        let stroked_opt = if let Some((st_arc, da)) =
                            self.form_cache.glyph_stroke_paths.get(&spkey)
                        {
                            Some((Arc::clone(st_arc), *da))
                        } else {
                            let outline = outline_opt.unwrap_or_else(|| {
                                font.glyph_outline_with_len(code, adv_bytes, ch, self.limits)
                            });
                            if outline.is_empty() {
                                let empty = Arc::new(Path::new());
                                if self.form_cache.glyph_stroke_paths.len() < 4096 {
                                    self.form_cache
                                        .glyph_stroke_paths
                                        .insert(spkey, (Arc::clone(&empty), 1.0));
                                }
                                Some((empty, 1.0))
                            } else {
                                let lin_ctm = [trm[0], trm[1], trm[2], trm[3], 0.0, 0.0];
                                let lin_outline = outline.transform(lin_ctm);
                                if let Ok((st, da)) = stroke_to_path(
                                    &lin_outline,
                                    IDENTITY_MAT,
                                    (self.pixmap.width, self.pixmap.height),
                                    text_stroke,
                                    self.limits,
                                ) {
                                    let arc = Arc::new(st);
                                    if self.form_cache.glyph_stroke_paths.len() >= 4096 {
                                        self.form_cache.glyph_stroke_paths.clear();
                                    }
                                    self.form_cache
                                        .glyph_stroke_paths
                                        .insert(spkey, (Arc::clone(&arc), da));
                                    Some((arc, da))
                                } else {
                                    None
                                }
                            }
                        };
                        if let Some((st_arc, da)) = stroked_opt {
                            if !st_arc.is_empty() {
                                let shift = [1.0, 0.0, 0.0, 1.0, trm[4], trm[5]];
                                text_ops.push(TextOp::Fill(
                                    st_arc,
                                    shift,
                                    cached_stroke_rgb,
                                    self.gstate.stroke_alpha * da,
                                ));
                            }
                        }
                    }
                    if text_ops.len() >= 256 {
                        self.flush_text_ops(&mut text_ops, eff_clip.as_deref());
                    }
                } else {
                    self.flush_text_ops_ex(&mut text_ops, eff_clip.as_deref(), text_ko);
                    let giant_skip = if glyph_px_est > 256.0 {
                        let px_est = ((self.pixmap.width as u64) * (self.pixmap.height as u64))
                            .min((glyph_px_est * glyph_px_est) as u64);
                        self.form_cache.glyph_pixels =
                            self.form_cache.glyph_pixels.saturating_add(px_est);
                        self.glyph_draws >= 100 && self.form_cache.glyph_pixels >= 50_000_000
                    } else {
                        false
                    };
                    if !giant_skip {
                        let outline = font.glyph_outline_with_len(code, adv_bytes, ch, self.limits);
                        if !outline.is_empty() {
                        if batch_fill {
                            if let Some(path) = &mut self.text_fill_path {
                                if path.total_points().saturating_add(outline.total_points()) > self.limits.max_path_points {
                                    return Err(PdfError::LimitExceeded("text fill path points"));
                                }
                                path.append(&outline.transform(trm));
                            }
                        } else if simple_fill_text {
                            self.pixmap.fill_path_transformed(
                                &outline,
                                trm,
                                FillRule::NonZero,
                                cached_fill_rgb,
                                self.gstate.fill_alpha,
                                self.gstate.blend_mode,
                                eff_clip.as_deref(),
                                self.knockout,
                                self.group_backdrop.as_deref(),
                                self.group_alpha.as_deref_mut(),
                                self.group_shape.as_deref_mut(),
                            );
                        } else {
                            let dev_outline = outline.transform(trm);
                            let do_fill = matches!(trm_mode, 0 | 2 | 4 | 6)
                                && (self.gstate.fill_pattern.is_some()
                                    || !self.gstate.fill_cs.is_none());
                            let do_stroke = matches!(trm_mode, 1 | 2 | 5 | 6)
                                && (self.gstate.stroke_pattern.is_some()
                                    || !self.gstate.stroke_cs.is_none());
                            let do_clip = matches!(trm_mode, 4..=7);
                            if do_fill {
                                if let Some(pat_name) = self.gstate.fill_pattern.clone() {
                                    let mut pat_clip = eff_clip
                                        .as_deref()
                                        .cloned()
                                        .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                                    if let Some(ref mut cm) = pat_clip {
                                        cm.intersect_path(&dev_outline, FillRule::NonZero);
                                        self.paint_pattern(&pat_name, resources, cm, self.gstate.fill_alpha, false);
                                    }
                                } else {
                                    let rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
                                    self.pixmap.fill_path_ex(
                                        &dev_outline,
                                        FillRule::NonZero,
                                        rgb,
                                        self.gstate.fill_alpha,
                                        self.gstate.blend_mode,
                                        eff_clip.as_deref(),
                                        self.knockout,
                                        self.group_backdrop.as_deref(),
                                        self.group_alpha.as_deref_mut(),
                                        self.group_shape.as_deref_mut(),
                                    );
                                }
                            }
                            if do_stroke {
                                // ISO 32000 §9.3.6: text stroke width is in user space (`ctm`), NOT multiplied
                                // by font size (`Tfs`). Transform `dev_outline` with IDENTITY_MAT and scaled width.
                                let mut text_stroke = self.gstate.stroke.clone();
                                let t_scale = (self.gstate.ctm[0].hypot(self.gstate.ctm[1])
                                    * self.gstate.ctm[2].hypot(self.gstate.ctm[3]))
                                .sqrt()
                                .max(1e-6);
                                text_stroke.width *= t_scale;
                                if let Ok((st, da)) = stroke_to_path(
                                    &dev_outline,
                                    IDENTITY_MAT,
                                    (self.pixmap.width, self.pixmap.height),
                                    &text_stroke,
                                    self.limits,
                                ) {
                                    if let Some(pat_name) = self.gstate.stroke_pattern.clone() {
                                        let mut pat_clip = eff_clip
                                            .as_deref()
                                            .cloned()
                                            .or_else(|| ClipMask::full(self.pixmap.width, self.pixmap.height));
                                        if let Some(ref mut cm) = pat_clip {
                                            cm.intersect_path(&st, FillRule::NonZero);
                                            self.paint_pattern(
                                                &pat_name,
                                                resources,
                                                cm,
                                                self.gstate.stroke_alpha * da,
                                                true,
                                            );
                                        }
                                    } else {
                                        let rgb = self.gstate.stroke_cs.to_rgb(&self.gstate.stroke_color);
                                        self.pixmap.fill_path_ex(
                                            &st,
                                            FillRule::NonZero,
                                            rgb,
                                            self.gstate.stroke_alpha * da,
                                            self.gstate.blend_mode,
                                            eff_clip.as_deref(),
                                            self.knockout,
                                            self.group_backdrop.as_deref(),
                                            self.group_alpha.as_deref_mut(),
                                            self.group_shape.as_deref_mut(),
                                        );
                                    }
                                }
                            }
                            if do_clip {
                                self.text_clip_path.append(&dev_outline);
                            }
                        }
                    }
                    }
                }
            }

            // ISO 32000 §9.3.3: word spacing (`Tw`) applies ONLY to single-byte code 0x20,
            // never to multi-byte character codes (e.g. 0x0020 in composite Type0 fonts).
            let space_adj = if adv_bytes == 1 && code == 0x20 {
                self.gstate.word_space
            } else {
                0.0
            };
            let advance = if let Some([w1y, _, _]) = vertical {
                let ty = (w1y / 1000.0) * tfs + self.gstate.char_space + space_adj;
                [1.0, 0.0, 0.0, 1.0, 0.0, ty]
            } else {
                let tx = (w0 * tfs + self.gstate.char_space + space_adj) * th;
                [1.0, 0.0, 0.0, 1.0, tx, 0.0]
            };
            self.text_matrix = mat_mul(advance, self.text_matrix);
        }
        self.pending_text_ko = opaque_ko && !text_ops.is_empty();
        if text_ops.is_empty() {
            self.pending_text_clip = None;
        } else {
            self.pending_text_clip = eff_clip;
        }
        self.pending_text = text_ops;
        Ok(())
    }

    fn flush_pending_text(&mut self) {
        if self.pending_text.is_empty() {
            return;
        }
        let mut ops = std::mem::take(&mut self.pending_text);
        let clip = self.pending_text_clip.take();
        let ko = std::mem::replace(&mut self.pending_text_ko, false);
        self.flush_text_ops_ex(&mut ops, clip.as_deref(), ko);
        self.pending_text = ops;
    }

    /// Paints `ops` in order; glyph masks and the coverage of small path fills are computed in
    /// parallel first.
    fn flush_text_ops(&mut self, ops: &mut Vec<TextOp>, clip: Option<&ClipMask>) {
        self.flush_text_ops_ex(ops, clip, false);
    }

    /// `knockout_text`: save each glyph's area into the text knockout backdrop before painting it.
    fn flush_text_ops_ex(&mut self, ops: &mut Vec<TextOp>, clip: Option<&ClipMask>, knockout_text: bool) {
        use rayon::prelude::*;
        if ops.is_empty() {
            return;
        }
        let pixmap: &Pixmap = self.pixmap;
        // A glyph repeated in one batch is rasterised once; later copies use the cached mask.
        let mut seen = std::collections::HashSet::new();
        let repeat: Vec<bool> = ops
            .iter()
            .map(|op| matches!(op, TextOp::NewMask(key, ..) if !seen.insert(*key)))
            .collect();
        let work = ops.iter().filter(|op| !matches!(op, TextOp::Blit(..))).count();
        let prepare = |(op, &repeat): (&TextOp, &bool)| match op {
            _ if repeat => PreparedTextOp::None,
            TextOp::Fill(path, ctm, _, alpha) => PreparedTextOp::Fill(
                pixmap.prepare_small_fill(path, *ctm, FillRule::NonZero, *alpha, clip),
            ),
            TextOp::NewMask(key, outline, trm, _, _) => PreparedTextOp::Mask(
                CachedGlyphMask::rasterize(outline, [trm[0], trm[1], trm[2], trm[3]], key.4, key.5),
            ),
            TextOp::Blit(..) => PreparedTextOp::None,
        };
        let prepared: Vec<PreparedTextOp> = if work >= 2 {
            ops.par_iter().zip(repeat.par_iter()).map(prepare).collect()
        } else {
            ops.iter().zip(repeat.iter()).map(prepare).collect()
        };
        for (op, prep) in ops.drain(..).zip(prepared) {
            let (path, ctm, rgb, alpha) = match (op, prep) {
                (TextOp::Blit(mask, fx, fy, rgb, alpha), _) => {
                    if knockout_text {
                        save_mask_backdrop(self.text_backdrop.as_deref_mut(), self.pixmap, &mask, fx as f64, fy as f64);
                    }
                    self.pixmap.blit_glyph_mask(&mask, fx, fy, rgb, alpha, clip);
                    continue;
                }
                (TextOp::Fill(_, _, rgb, alpha), PreparedTextOp::Fill(prep))
                    if !matches!(prep, PreparedFill::Direct) =>
                {
                    self.pixmap.composite_prepared(&prep, rgb, alpha, clip);
                    continue;
                }
                (TextOp::Fill(path, ctm, rgb, alpha), _) => (path, ctm, rgb, alpha),
                (TextOp::NewMask(key, _, trm, rgb, alpha), PreparedTextOp::Mask(Some(mask))) => {
                    if knockout_text {
                        save_mask_backdrop(
                            self.text_backdrop.as_deref_mut(),
                            self.pixmap,
                            &mask,
                            trm[4].floor(),
                            trm[5].floor(),
                        );
                    }
                    self.pixmap.blit_glyph_mask(
                        &mask,
                        trm[4].floor() as i32,
                        trm[5].floor() as i32,
                        rgb,
                        alpha,
                        clip,
                    );
                    let entry_bytes = mask.alpha.len() + 64;
                    if self.form_cache.glyph_masks.len() >= 8192
                        || self.form_cache.glyph_masks_bytes + entry_bytes > 12 * 1024 * 1024
                    {
                        self.form_cache.glyph_masks.clear();
                        self.form_cache.glyph_masks_bytes = 0;
                    }
                    self.form_cache.glyph_masks_bytes += entry_bytes;
                    self.form_cache.glyph_masks.insert(key, Arc::new(mask));
                    continue;
                }
                (TextOp::NewMask(key, outline, trm, rgb, alpha), PreparedTextOp::None) => {
                    let mask = match self.form_cache.glyph_masks.get(&key) {
                        Some(m) => Some(Arc::clone(m)),
                        None => CachedGlyphMask::rasterize(&outline, [trm[0], trm[1], trm[2], trm[3]], key.4, key.5)
                            .map(Arc::new),
                    };
                    match mask {
                        Some(mask) => {
                            let (fx, fy) = (trm[4].floor(), trm[5].floor());
                            if knockout_text {
                                save_mask_backdrop(self.text_backdrop.as_deref_mut(), self.pixmap, &mask, fx, fy);
                            }
                            self.pixmap.blit_glyph_mask(&mask, fx as i32, fy as i32, rgb, alpha, clip);
                            continue;
                        }
                        None => (outline, trm, rgb, alpha),
                    }
                }
                (TextOp::NewMask(_, outline, trm, rgb, alpha), _) => (outline, trm, rgb, alpha),
            };
            if !path.is_empty() {
                if knockout_text {
                    if let Some(b) = path.transform(ctm).bounds() {
                        if let Some(t) = self.text_backdrop.as_deref_mut() {
                            t.tiles_mut().save(self.pixmap, b);
                        }
                    }
                }
                self.pixmap.fill_path_transformed(
                    &path,
                    ctm,
                    FillRule::NonZero,
                    rgb,
                    alpha,
                    BlendMode::Normal,
                    clip,
                    self.knockout,
                    self.group_backdrop.as_deref(),
                    self.group_alpha.as_deref_mut(),
                    self.group_shape.as_deref_mut(),
                );
            }
        }
    }

    fn type3_font(&mut self, fdict: &Dict, obj: Option<ObjRef>) -> Option<Arc<Type3Font>> {
        if let Some(f) = obj.and_then(|r| self.form_cache.type3_fonts.get(&r)) {
            return Some(Arc::clone(f));
        }
        let font_mat = fdict
            .get("FontMatrix")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| parse_matrix(&o))
            .unwrap_or([0.001, 0.0, 0.0, 0.001, 0.0, 0.0]);
        let own_font_res = fdict
            .get("Resources")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned());
        let own_res = own_font_res.map(|d| {
            let s = *self.next_scope;
            *self.next_scope = self.next_scope.wrapping_add(1);
            (Arc::new(d), s)
        });
        let char_procs = fdict
            .get("CharProcs")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_dict().cloned())?;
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

        // Build code -> glyph name map from /Encoding (name or /BaseEncoding) + /Differences
        let mut code_names: HashMap<u8, String> = HashMap::new();
        if let Some(enc_obj) = fdict.get("Encoding") {
            if let Ok(enc) = self.doc.resolve(enc_obj) {
                let base_enc = match &enc {
                    PdfObject::Name(n) => Some(n.as_str()),
                    PdfObject::Dict(d) => d.get("BaseEncoding").and_then(|o| o.as_name()),
                    _ => None,
                };
                match base_enc {
                    Some("WinAnsiEncoding") => {
                        for b in 0..=255u8 {
                            if let Some(n) = win_ansi_name(b) {
                                code_names.insert(b, n.to_string());
                            }
                        }
                    }
                    Some("MacRomanEncoding") | Some("StandardEncoding") => {
                        for b in 0..=255u8 {
                            if let Some(n) = standard_encoding_name(b) {
                                code_names.insert(b, n.to_string());
                            }
                        }
                    }
                    _ => {}
                }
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

        let font = Arc::new(Type3Font {
            font_mat,
            own_res,
            char_procs,
            first_char,
            widths,
            code_names,
        });
        if let Some(r) = obj {
            if self.form_cache.type3_fonts.len() < 4096 {
                self.form_cache.type3_fonts.insert(r, Arc::clone(&font));
            }
        }
        Some(font)
    }

    fn type3_proc(&mut self, stm: &PdfStream, proc_ref: Option<ObjRef>) -> Option<Arc<Vec<u8>>> {
        if let Some(d) = proc_ref.and_then(|r| self.form_cache.type3_procs.get(&r)) {
            return Some(Arc::clone(d));
        }
        let data = Arc::new(self.doc.decode_stream(stm, proc_ref).ok()?);
        if let Some(r) = proc_ref {
            let cache = &mut *self.form_cache;
            if cache.type3_procs_bytes + data.len() <= TYPE3_PROC_BYTES {
                cache.type3_procs_bytes += data.len();
                cache.type3_procs.insert(r, Arc::clone(&data));
            }
        }
        Some(data)
    }

    fn type3_shape(&mut self, r: ObjRef, data: &[u8]) -> Option<Arc<Type3Shape>> {
        if let Some(sh) = self.form_cache.type3_shapes.get(&r) {
            return sh.clone();
        }
        let sh = Type3Shape::parse(data).map(Arc::new);
        if self.form_cache.type3_shapes.len() < 65_536 {
            self.form_cache.type3_shapes.insert(r, sh.clone());
        }
        sh
    }

    /// Paints a `d1` glyph through the glyph mask cache. Returns `false`, having painted nothing,
    /// when the glyph is too large for a cached mask.
    fn draw_type3_shape(
        &mut self,
        shape: &Type3Shape,
        r: ObjRef,
        glyph_ctm: [f64; 6],
        rgb: [f32; 3],
        clip: Option<&ClipMask>,
    ) -> bool {
        self.op_count = self.op_count.saturating_add(shape.segs.len() + 2);
        if shape.segs.is_empty() {
            return true;
        }
        if !glyph_ctm.iter().all(|v| v.is_finite()) {
            return false;
        }
        #[inline]
        fn bits(v: f64) -> u32 {
            let f = v as f32;
            if f == 0.0 { 0 } else { f.to_bits() }
        }
        let fx = glyph_ctm[4].floor();
        let fy = glyph_ctm[5].floor();
        if fx.abs() > 1e9 || fy.abs() > 1e9 {
            return false;
        }
        let sub_x = ((glyph_ctm[4] - fx) * 4.0).floor().clamp(0.0, 3.0) as u8;
        let sub_y = ((glyph_ctm[5] - fy) * 4.0).floor().clamp(0.0, 3.0) as u8;
        // Keys of ordinary glyphs carry a font id below 2^63 and a code length of 1..=4.
        let key: GlyphMaskKey = (
            (1u64 << 63) | ((r.num as u64) << 16) | r.gen as u64,
            0,
            0x80 | (shape.rule == FillRule::EvenOdd) as u8,
            [glyph_ctm[0], glyph_ctm[1], glyph_ctm[2], glyph_ctm[3]].map(bits),
            sub_x,
            sub_y,
        );
        let mask = match self.form_cache.glyph_masks.get(&key) {
            Some(m) => Arc::clone(m),
            None => {
                let sx = glyph_ctm[0].hypot(glyph_ctm[1]);
                let sy = glyph_ctm[2].hypot(glyph_ctm[3]);
                let tol = (0.1 / (sx * sy).sqrt().max(1e-6)).clamp(1e-4, 2.0);
                let mut path = Path::new();
                for seg in &shape.segs {
                    let res = match *seg {
                        Type3Seg::Move(x, y) => {
                            path.move_to(x, y);
                            Ok(())
                        }
                        Type3Seg::Line(x, y) => path.line_to(x, y, self.limits),
                        Type3Seg::Curve(c) => {
                            path.cubic_to(c[0], c[1], c[2], c[3], c[4], c[5], tol, self.limits)
                        }
                        Type3Seg::Close => {
                            path.close();
                            Ok(())
                        }
                        Type3Seg::Rect(q) => path.rect(q[0], q[1], q[2], q[3], self.limits),
                    };
                    if res.is_err() {
                        return false;
                    }
                }
                let lin_ctm = [
                    glyph_ctm[0],
                    glyph_ctm[1],
                    glyph_ctm[2],
                    glyph_ctm[3],
                    (sub_x as f64 + 0.5) * 0.25,
                    (sub_y as f64 + 0.5) * 0.25,
                ];
                let Some(mask) = CachedGlyphMask::rasterize_ctm_rule(&path, lin_ctm, shape.rule) else {
                    return false;
                };
                let entry_bytes = mask.alpha.len() + 64;
                let cache = &mut *self.form_cache;
                if cache.glyph_masks.len() >= 8192 || cache.glyph_masks_bytes + entry_bytes > 12 * 1024 * 1024 {
                    cache.glyph_masks.clear();
                    cache.glyph_masks_bytes = 0;
                }
                cache.glyph_masks_bytes += entry_bytes;
                let mask = Arc::new(mask);
                cache.glyph_masks.insert(key, Arc::clone(&mask));
                mask
            }
        };
        self.pixmap.blit_glyph_mask(&mask, fx as i32, fy as i32, rgb, self.gstate.fill_alpha, clip);
        true
    }

    fn draw_type3_text(
        &mut self,
        fdict: &Dict,
        obj: Option<ObjRef>,
        bytes: &[u8],
        page_res: &Dict,
    ) -> Result<()> {
        if self.depth >= MAX_FORM_DEPTH {
            return Ok(());
        }
        let Some(font) = self.type3_font(fdict, obj) else {
            return Ok(());
        };
        let font_mat = font.font_mat;
        let (font_res, type3_scope) = match &font.own_res {
            Some((d, s)) => (&**d, *s),
            None => (page_res, self.res_scope),
        };
        let char_procs = &font.char_procs;
        let first_char = font.first_char;
        let widths = &font.widths;
        let code_names = &font.code_names;

        let tfs = self.gstate.font_size;
        let th = self.gstate.horiz_scale / 100.0;
        let tr = self.gstate.text_rise;
        // `d1` glyphs painted with an opaque-compositing-equivalent state go through the glyph
        // mask cache instead of a sub-interpreter per glyph.
        let shape_fast = !self.knockout
            && self.gstate.blend_mode == BlendMode::Normal
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && self.gstate.fill_pattern.is_none()
            && !self.gstate.fill_cs.is_none()
            && !self.is_hidden()
            && self.gstate.text_render_mode != 3;
        let (shape_rgb, shape_clip) = if shape_fast {
            (self.gstate.fill_cs.to_rgb(&self.gstate.fill_color), self.effective_clip())
        } else {
            ([0.0f32; 3], None)
        };

        for &b in bytes {
            let mut proc_wx: Option<f64> = None;
            // ISO 32000 §9.3.6: only rendering mode 3 (invisible) has any effect on Type 3 text.
            if !self.is_hidden() && self.gstate.text_render_mode != 3 {
                if let Some(gname) = code_names.get(&b) {
                    // Cycle protection (`type3_propia`): key on the glyph procedure itself so that
                    // a glyph of the same name in another Type 3 font can still be drawn from here.
                    let proc_key = match char_procs.get(gname).and_then(|o| o.as_ref()) {
                        Some(r) => format!("{} {} R", r.num, r.gen),
                        None => gname.clone(),
                    };
                    if self.active_type3.contains(&proc_key) {
                        continue;
                    }
                    if let Some(proc_obj) = char_procs.get(gname) {
                        let proc_ref = proc_obj.as_ref();
                        if let Ok(PdfObject::Stream(stm)) = self.doc.resolve(proc_obj) {
                            if let Some(data) = self.type3_proc(&stm, proc_ref) {
                                let t_state = [tfs * th, 0.0, 0.0, tfs, 0.0, tr];
                                let glyph_to_user =
                                    mat_mul(mat_mul(font_mat, t_state), self.text_matrix);
                                let glyph_ctm = mat_mul(glyph_to_user, self.gstate.ctm);
                                let shape = match proc_ref {
                                    Some(r) if shape_fast => self.type3_shape(r, &data).map(|sh| (r, sh)),
                                    _ => None,
                                };
                                if let Some((_, shape)) = shape.filter(|(r, sh)| {
                                    self.draw_type3_shape(
                                        sh,
                                        *r,
                                        glyph_ctm,
                                        shape_rgb,
                                        shape_clip.as_deref(),
                                    )
                                }) {
                                    proc_wx = Some(shape.wx);
                                } else {
                                self.active_type3.push(proc_key);
                                // ISO 32000 §9.6.5: Type 3 charprocs inherit graphics state stroke
                                // parameters (line width, cap, join, miter, dash) from user space;
                                // rescale from user space into glyph space so final width matches.
                                let g_scale = (glyph_to_user[0].hypot(glyph_to_user[1])
                                    + glyph_to_user[2].hypot(glyph_to_user[3]))
                                    * 0.5;
                                let inv_scale = if g_scale.is_finite() && g_scale > 1e-9 {
                                    1.0 / g_scale
                                } else {
                                    1.0
                                };
                                let mut t3_stroke = self.gstate.stroke.clone();
                                t3_stroke.width *= inv_scale;
                                if !t3_stroke.dash_array.is_empty() {
                                    let scaled: Vec<f64> =
                                        t3_stroke.dash_array.iter().map(|d| d * inv_scale).collect();
                                    t3_stroke.dash_array = Arc::new(scaled);
                                }
                                t3_stroke.dash_phase *= inv_scale;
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
                                        stroke: t3_stroke,
                                        ..Default::default()
                                    },
                                    gstate_stack: Vec::new(),
                                    current_path: Path::new(),
                                    pending_clip: None,
            pending_clip_fill: None,
            clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
                                    text_matrix: IDENTITY_MAT,
                                    text_line_matrix: IDENTITY_MAT,
                                    font_cache: self.font_cache,
                                    named_font_cache: self.named_font_cache,
                                    res_scope: type3_scope,
                                    next_scope: self.next_scope,
                                    form_cache: self.form_cache,
                                    smask_img_cache: self.smask_img_cache,
                                    limits: self.limits,
                                    op_count: self.op_count,
                                    form_op_count: self.form_op_count,
                                    form_calls: self.form_calls,
form_pixels: self.form_pixels,
                                    smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                    glyph_draws: self.glyph_draws,
                                    text_steps: self.text_steps,
                                    image_pixels_decoded: self.image_pixels_decoded,
                                    depth: self.depth + 1,
                                    pattern_depth: self.pattern_depth,
            in_pattern_mean: self.in_pattern_mean,
                                    in_compat: false,
                                    text_clip_path: Path::new(),
                                    text_fill_path: None,
                                    text_backdrop: None,
                                    ko_spare: None,
                                    text_ko_scan: None,
                                    text_width_table: None,
                                    oc_stack: Vec::new(),
                                    type3_d0_mode: false,
                                    type3_saw_d0: false,
                                    type3_wx: None,
                                    knockout: self.knockout,
                                    group_backdrop: self.group_backdrop.clone(),
                                    group_alpha: self.group_alpha.take(),
                                    group_shape: self.group_shape.take(),
                                    active_forms: self.active_forms.clone(),
                                    active_patterns: self.active_patterns.clone(),
                                    active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                                };
                                let _ = sub.execute_stream(&data, font_res);
                                proc_wx = sub.type3_wx;
                                self.op_count = sub.op_count;
                                self.form_op_count = sub.form_op_count;
                                self.form_calls = sub.form_calls;
        self.form_pixels = sub.form_pixels;
                                self.smask_calls = sub.smask_calls;
                                self.glyph_draws = sub.glyph_draws;
                                self.group_alpha = sub.group_alpha;
                                self.group_shape = sub.group_shape;
                                self.active_type3.pop();
                                }
                            }
                        }
                    }
                }
            }
            let w0 = (b as usize)
                .checked_sub(first_char)
                .and_then(|idx| widths.get(idx))
                .copied()
                .or(proc_wx)
                .unwrap_or(500.0);
            let space_adj = if b == 0x20 { self.gstate.word_space } else { 0.0 };
            let tx = (w0 * font_mat[0] * tfs + self.gstate.char_space + space_adj) * th;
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
        let Some(mut sh) = self.parse_shading(dict, sh_ref, resources) else {
            return;
        };
        sh.clear_background();
        let eff_clip = self.effective_clip();
        if self.knockout || self.group_alpha.is_some() || self.group_shape.is_some() {
            if let Some(mut tmp) = Pixmap::new_transparent(self.pixmap.width, self.pixmap.height) {
                sh.render(
                    &mut tmp,
                    self.gstate.ctm,
                    1.0,
                    BlendMode::Normal,
                    eff_clip.as_deref(),
                    self.limits,
                );
                self.pixmap.composite_over_at_ex(
                    &tmp,
                    0,
                    0,
                    self.gstate.fill_alpha,
                    self.gstate.blend_mode,
                    None,
                    self.knockout,
                    self.group_backdrop.as_deref(),
                    None,
                    self.group_alpha.as_deref_mut(),
                    self.group_shape.as_deref_mut(),
                );
            }
        } else {
            sh.render(
                self.pixmap,
                self.gstate.ctm,
                self.gstate.fill_alpha,
                self.gstate.blend_mode,
                eff_clip.as_deref(),
                self.limits,
            );
        }
    }

    fn parse_shading(
        &mut self,
        dict: &Dict,
        obj_ref: Option<ObjRef>,
        resources: &Dict,
    ) -> Option<Shading> {
        let stype = dict.get("ShadingType")?.as_int()?;
        let cs = if let Some(o) = dict.get("ColorSpace") {
            self.resolve_colorspace(o, resources, 0)
        } else {
            ColorSpace::DeviceRGB
        };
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
            if stype == 5 {
                let vpr = dict
                    .get("VerticesPerRow")
                    .and_then(|o| o.as_int())
                    .unwrap_or(2) as usize;
                return Some(Shading::LatticeMesh {
                    data,
                    bp_coord,
                    bp_comp,
                    verts_per_row: vpr,
                    decode,
                    color_space: cs,
                    function: func,
                    bbox,
                    background,
                });
            }
            let max_tris = 500_000;
            if stype == 4
                && (func.is_some()
                    || matches!(
                        cs,
                        ColorSpace::Separation { .. } | ColorSpace::DeviceN { .. } | ColorSpace::Lab { .. }
                    ))
            {
                let n_comp = if func.is_some() { 1 } else { cs.n_components() };
                let triangles = parse_type4_mesh_parametric(
                    &data, bp_coord, bp_comp, bp_flag, &decode, n_comp, max_tris,
                );
                return Some(Shading::ParametricMesh {
                    triangles,
                    n_comp,
                    color_space: cs,
                    function: func,
                    bbox,
                    background,
                });
            }
            let triangles = match stype {
                4 => parse_type4_mesh(&data, bp_coord, bp_comp, bp_flag, &decode, &cs, func.as_ref(), max_tris),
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
                if func.input_arity() != 2 {
                    return None;
                }
                // ISO 32000 Table 79: Type 1 /Domain is [xmin xmax ymin ymax], NOT a rectangle [llx lly urx ury].
                let d4 = dict
                    .get("Domain")
                    .and_then(|o| self.doc.resolve(o).ok())
                    .and_then(|o| {
                        let arr = o.as_array()?;
                        if arr.len() < 4 {
                            return None;
                        }
                        let a = arr[0].as_f64()?;
                        let b = arr[1].as_f64()?;
                        let c = arr[2].as_f64()?;
                        let d = arr[3].as_f64()?;
                        (a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite())
                            .then_some([a.min(b), a.max(b), c.min(d), c.max(d)])
                    })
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
                if func.input_arity() != 1 {
                    return None;
                }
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
                if func.input_arity() != 1 {
                    return None;
                }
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

    /// True when every XObject in `res` is a transparency-group form, i.e. the group's
    /// content is built by placing other groups (nested-group DAGs such as fractals).
    /// Whether `res` has an ExtGState with a non-Normal blend mode or a soft mask: blending
    /// a group's resampled average is then not the average of the blended group (§11.3.5).
    fn res_blends_nonlinearly(&self, res: Option<&Dict>) -> bool {
        let Some(gs) = res
            .and_then(|r| r.get("ExtGState"))
            .and_then(|o| self.doc.resolve(o).ok())
        else {
            return false;
        };
        let Some(gs) = gs.as_dict() else {
            return false;
        };
        gs.len() <= 64
            && gs.values().any(|v| {
                self.doc.resolve(v).ok().is_some_and(|o| {
                    o.as_dict().is_some_and(|d| {
                        d.get("BM").is_some_and(|bm| {
                            let name = match bm {
                                PdfObject::Array(a) => a.first().and_then(|n| n.as_name()),
                                other => other.as_name(),
                            };
                            !matches!(name, Some("Normal") | Some("Compatible") | None)
                        }) || d.get("SMask").is_some_and(|m| m.as_name() != Some("None"))
                    })
                })
            })
    }

    fn places_only_group_forms(&self, res: Option<&Dict>) -> bool {
        let Some(xo) = res
            .and_then(|r| r.get("XObject"))
            .and_then(|o| self.doc.resolve(o).ok())
        else {
            return false;
        };
        let Some(xo) = xo.as_dict() else {
            return false;
        };
        !xo.is_empty()
            && xo.len() <= 64
            && xo.values().all(|v| {
                self.doc.resolve(v).ok().is_some_and(|o| {
                    o.as_stream().is_some_and(|st| {
                        st.dict.get("Subtype").and_then(|t| t.as_name()) == Some("Form")
                            && st.dict.contains_key("Group")
                    })
                })
            })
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
        if let Some(r) = xo_ref {
            if let Some(cached) = self.form_cache.forms.get(&r) {
                let oc_obj = cached.oc.clone();
                if let Some(ref oc) = oc_obj {
                    if !self.doc.is_oc_visible(oc) {
                        return Ok(());
                    }
                }
                if self.is_hidden() {
                    return Ok(());
                }
                return self.draw_form_xobject(None, Some(r), resources);
            }
        }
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
            "Form" => {
                if self.is_hidden() {
                    Ok(())
                } else {
                    self.draw_form_xobject(Some(&stm), xo_ref, resources)
                }
            }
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

    #[inline(never)]
    fn draw_form_xobject(
        &mut self,
        stm: Option<&PdfStream>,
        obj_ref: Option<ObjRef>,
        parent_resources: &Dict,
    ) -> Result<()> {
        if self.depth == 64 {
            return std::thread::scope(|s| {
                let handle = std::thread::Builder::new()
                    .stack_size(8 * 1024 * 1024)
                    .spawn_scoped(s, || {
                        self.depth += 1;
                        let res = self.draw_form_xobject(stm, obj_ref, parent_resources);
                        self.depth -= 1;
                        res
                    });
                match handle {
                    Ok(h) => h.join().unwrap_or(Ok(())),
                    Err(_) => Ok(()),
                }
            });
        }
        if self.depth >= MAX_FORM_DEPTH
            || self.form_calls >= MAX_FORM_CALLS
            || (self.form_calls >= 200 && self.form_pixels >= MAX_FORM_PIXELS)
        {
            return Ok(());
        }
        if let Some(r) = obj_ref {
            if self.active_forms.contains(&r) {
                return Ok(()); // Cycle protection (`form_doble`)
            }
            self.active_forms.push(r);
        }
        self.form_calls += 1;

        let saved = Box::new(self.gstate.clone());
        let saved_stack_len = self.gstate_stack.len();
        let saved_path = std::mem::take(&mut self.current_path);
        let saved_pending_clip = self.pending_clip.take();
        let saved_initial_ctm = self.initial_ctm;
        let saved_scope = self.res_scope;
        // Large compressed forms are streamed in O(1) RAM; uncompressed ones up to
        // `MAX_CACHED_FORM_BYTES` are read once and cached for reuse.
        let stream_large_form = stm.is_some_and(|s| {
            s.data_len >= 16 * 1024 * 1024
                && self.is_streamable_content(s)
                && !(obj_ref.is_some()
                    && s.data_len <= MAX_CACHED_FORM_BYTES
                    && extract_filters(&self.doc.resolve_stream_filter_dict(&s.dict)).0.is_empty())
        });
        let (form_mat, bbox_opt, form_res_opt, group_dict, data, form_scope): (
            [f64; 6],
            Option<[f64; 4]>,
            Option<Arc<Dict>>,
            Option<Dict>,
            Option<Arc<FormBody>>,
            u64,
        ) = if let Some(r) = obj_ref {
            if let Some(cached) = self.form_cache.forms.get(&r) {
                (
                    cached.matrix,
                    cached.bbox,
                    cached.resources.clone(),
                    cached.group.clone(),
                    Some(cached.data.clone()),
                    cached.scope,
                )
            } else {
                let stm = stm.expect("stm required when not cached");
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
                let fs = if fr.is_some() {
                    let s = *self.next_scope;
                    *self.next_scope = self.next_scope.wrapping_add(1);
                    s
                } else {
                    saved_scope
                };
                if stream_large_form {
                    (fm, bb, fr, gd, None, fs)
                } else {
                    let decoded = FormBody::new(self.doc.decode_stream(stm, Some(r))?);
                    // Repeated uses share one decoded copy instead of re-reading (and
                    // re-inflating) the stream each time; large bodies count against a budget.
                    let big = decoded.len() > SMALL_FORM_BYTES;
                    if self.form_cache.forms.len() < 1024
                        && (!big
                            || (decoded.len() <= MAX_CACHED_FORM_BYTES
                                && self.form_cache.forms_big_bytes + decoded.len()
                                    <= MAX_CACHED_FORMS_BIG_BYTES))
                    {
                        if big {
                            self.form_cache.forms_big_bytes += decoded.len();
                        }
                        self.form_cache.forms.insert(
                            r,
                            CachedForm {
                                data: Arc::clone(&decoded),
                                bbox: bb,
                                matrix: fm,
                                resources: fr.clone(),
                                group: gd.clone(),
                                oc: stm.dict.get("OC").cloned(),
                                scope: fs,
                            },
                        );
                    }
                    (fm, bb, fr, gd, Some(decoded), fs)
                }
            }
        } else {
            let stm = stm.expect("stm required when obj_ref is None");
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
            let fs = if fr.is_some() {
                let s = *self.next_scope;
                *self.next_scope = self.next_scope.wrapping_add(1);
                s
            } else {
                saved_scope
            };
            if stream_large_form {
                (fm, bb, fr, gd, None, fs)
            } else {
                let decoded = FormBody::new(self.doc.decode_stream(stm, None)?);
                (fm, bb, fr, gd, Some(decoded), fs)
            }
        };

        self.gstate.ctm = mat_mul(form_mat, self.gstate.ctm);
        let form_initial_ctm = self.gstate.ctm;
        // Inherited pattern colours stay anchored where they were selected (§8.7.3.1).
        for ctx in [&mut self.gstate.fill_pattern_ctx, &mut self.gstate.stroke_pattern_ctx] {
            if let Some(c) = ctx.as_ref() {
                if let Some(r) = c.rebased(saved_initial_ctm, form_initial_ctm) {
                    *ctx = Some(r);
                }
            }
        }
        self.initial_ctm = form_initial_ctm;
        self.res_scope = form_scope;

        if self.text_collector.is_some() {
            let form_res: &Dict = form_res_opt.as_deref().unwrap_or(parent_resources);
            self.depth += 1;
            if let Some(ref bytes) = data {
                let _ = self.execute_stream(bytes, form_res);
            } else if let Some(s) = stm {
                let _ = self.execute_page_contents(&[(s.clone(), obj_ref)], form_res);
            }
            self.depth -= 1;
            if obj_ref.is_some() {
                self.active_forms.pop();
            }
            self.gstate = *saved;
            self.gstate_stack.truncate(saved_stack_len);
            self.current_path = saved_path;
            self.pending_clip = saved_pending_clip;
            self.initial_ctm = saved_initial_ctm;
            self.res_scope = saved_scope;
            return Ok(());
        }

        // Pre-clip viewport & active-clip culling on transformed BBox (avoids ClipMask clones
        // and recursion for completely off-screen Form XObjects).
        if let Some(bbox) = bbox_opt {
            let bc = [
                mat_transform_point(self.gstate.ctm, bbox[0], bbox[1]),
                mat_transform_point(self.gstate.ctm, bbox[2], bbox[1]),
                mat_transform_point(self.gstate.ctm, bbox[2], bbox[3]),
                mat_transform_point(self.gstate.ctm, bbox[0], bbox[3]),
            ];
            let dx0 = bc.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
            let dy0 = bc.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
            let dx1 = bc.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let dy1 = bc.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
            let (vx0, vy0, vx1, vy1) = if let Some(ref cm) = self.gstate.clip {
                (cm.bx0 as f64, cm.by0 as f64, cm.bx1 as f64, cm.by1 as f64)
            } else {
                (0.0, 0.0, self.pixmap.width as f64, self.pixmap.height as f64)
            };
            if dx1 <= vx0 || dx0 >= vx1 || dy1 <= vy0 || dy0 >= vy1 {
                if obj_ref.is_some() {
                    self.active_forms.pop();
                }
                self.gstate = *saved;
                self.gstate_stack.truncate(saved_stack_len);
                self.current_path = saved_path;
                self.pending_clip = saved_pending_clip;
                self.initial_ctm = saved_initial_ctm;
                self.res_scope = saved_scope;
                return Ok(());
            }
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

        // Exact isolated transparency group DAG memoization (ISO 32000 §11.4.4):
        // an isolated Form XObject with its own `/Resources` and `/BBox` depends only on its
        // own contents (and inherited stroke/fill defaults), never on the caller's backdrop,
        // blend mode, alpha, or soft mask. Caching its rasterized Pixmap turns exponential
        // Fast cached pixmap path:
        // 1) Isolated transparency groups (e.g. `fractal` 5^N DAGs), OR
        // 2) Non-group Normal-blend self-contained Form XObjects (e.g. `pergamino` shared border
        //    `/nf`, repeated page headers/logos in `internet`), since Porter-Duff SrcOver is
        //    associative when no non-Normal blend modes or SMasks are used inside the form.
        let non_group_cacheable = !has_group
            && saved.blend_mode == BlendMode::Normal
            && saved.fill_alpha >= 0.999
            && saved.stroke_alpha >= 0.999
            && saved.smask.is_none()
            && data
                .as_ref()
                .is_some_and(|b| b.len() >= 1024 && b.uses_only_builtin_names())
            && form_res_owned.is_none();
        let can_cache_form = ((has_group
            && is_isolated
            && (form_res_owned.is_some()
                || data
                    .as_ref()
                    .is_some_and(|b| b.uses_only_builtin_names())))
            || non_group_cacheable)
            && !self.knockout
            && self.group_alpha.is_none()
            && self.group_shape.is_none()
            && data.is_some();
        if can_cache_form {
            if let (Some(r), Some(bbox)) = (obj_ref, bbox_opt) {
                let bx0 = bbox[0].min(bbox[2]);
                let by0 = bbox[1].min(bbox[3]);
                let bx1 = bbox[0].max(bbox[2]);
                let by1 = bbox[1].max(bbox[3]);
                let bw = bx1 - bx0;
                let bh = by1 - by0;
                if bw > 1e-6 && bh > 1e-6 {
                    let cur_over = self.form_cache.form_over.max(1.0);
                    let oversample = !non_group_cacheable
                        && (self.form_cache.in_oversampled_group
                            || (data.as_deref().is_some_and(|d| d.only_places_forms())
                                && self.places_only_group_forms(form_res_owned.as_deref())));
                    let ctm = self.gstate.ctm;
                    let axis_aligned_pos =
                        ctm[1].abs() < 1e-6 && ctm[2].abs() < 1e-6 && ctm[0] > 0.0 && ctm[3] < 0.0;
                    // Snap axis-aligned group textures to the target's pixel grid so drawing
                    // them back is a 1:1 copy instead of a blurring sub-pixel resample.
                    let align = !non_group_cacheable && !oversample && axis_aligned_pos;
                    let orig_bbox = [bx0, by0, bx1, by1];
                    let mut sub_px = [0.0f64; 2];
                    let (bx0, by0, bx1, by1) = if align {
                        let dx0 = ctm[0] * bx0 + ctm[4];
                        let dx1 = ctm[0] * bx1 + ctm[4];
                        let dy0 = ctm[3] * by1 + ctm[5];
                        let dy1 = ctm[3] * by0 + ctm[5];
                        let ix0 = (dx0 + 1e-6).floor();
                        let iy0 = (dy0 + 1e-6).floor();
                        let ix1 = (dx1 - 1e-6).ceil().max(ix0 + 1.0);
                        let iy1 = (dy1 - 1e-6).ceil().max(iy0 + 1.0);
                        sub_px = [dx0 - ix0, dy0 - iy0];
                        (
                            (ix0 - ctm[4]) / ctm[0],
                            (iy1 - ctm[5]) / ctm[3],
                            (ix1 - ctm[4]) / ctm[0],
                            (iy0 - ctm[5]) / ctm[3],
                        )
                    } else {
                        (bx0, by0, bx1, by1)
                    };
                    let bw = bx1 - bx0;
                    let bh = by1 - by0;
                    let px = ctm[0].hypot(ctm[1]) * bw;
                    let py = ctm[2].hypot(ctm[3]) * bh;
                    let blends = oversample && self.res_blends_nonlinearly(form_res_owned.as_deref());
                    let (over_k, min_tex, group_max_dim) = if blends {
                        (FORM_GROUP_BLEND_OVERSAMPLE, FORM_GROUP_BLEND_MIN_TEX, FORM_GROUP_BLEND_MAX_DIM)
                    } else {
                        (FORM_GROUP_OVERSAMPLE, FORM_GROUP_MIN_TEX, FORM_GROUP_MAX_DIM)
                    };
                    let over = if oversample {
                        (over_k / cur_over)
                            .max(min_tex / px.max(py).max(1e-9))
                            .clamp(1.0, FORM_GROUP_MAX_OVER)
                    } else {
                        1.0
                    };
                    let max_dim = if non_group_cacheable {
                        1536.0
                    } else if oversample {
                        group_max_dim
                    } else {
                        1024.0
                    };
                    // A group too big for full oversampling still gets as much as fits.
                    let over = if oversample && px.max(py) * over > max_dim {
                        (max_dim / px.max(py).max(1e-9)).min(over).max(1.0)
                    } else {
                        over
                    };
                    let sx = px * over;
                    let sy = py * over;
                    if sx <= max_dim && sy <= max_dim {
                        let quant = |v: f64| -> u32 {
                            if (non_group_cacheable && axis_aligned_pos) || align {
                                v.round().clamp(2.0, max_dim) as u32
                            } else {
                                let q = v.ceil().clamp(2.0, max_dim) as u32;
                                if q <= 32 {
                                    q
                                } else {
                                    ((q + 7) & !7).min(max_dim as u32)
                                }
                            }
                        };
                        let tw = quant(sx);
                        let th = quant(sy);
                        let mut sh = hash_f64_slice(&saved.fill_color, 0x1234_5678);
                        sh = hash_f64_slice(&saved.stroke_color, sh);
                        sh = hash_f64_slice(&[saved.stroke.width], sh);
                        for (pat, ctx) in [
                            (&saved.fill_pattern, &self.gstate.fill_pattern_ctx),
                            (&saved.stroke_pattern, &self.gstate.stroke_pattern_ctx),
                        ] {
                            if let (Some(name), Some(c)) = (pat, ctx) {
                                let mut nb: Vec<f64> = name.bytes().map(f64::from).collect();
                                if let Some(r) = c.obj.as_ref().and_then(|o| o.as_ref()) {
                                    nb.extend([f64::from(r.num), f64::from(r.gen)]);
                                }
                                sh = hash_f64_slice(&c.anchor_rel, hash_f64_slice(&nb, sh ^ 0x9A77));
                            }
                        }
                        if align {
                            sh = hash_f64_slice(
                                &[(sub_px[0] * 16.0).round(), (sub_px[1] * 16.0).round()],
                                sh ^ 0xA11C,
                            );
                        }
                        let cache_key = (r, tw, th, is_knockout, sh);
                        let cached_arc = if let Some((pix, frac)) = self.form_cache.form_pix.get(&cache_key) {
                            Some((Arc::clone(pix), *frac))
                        } else if let Some(mut form_pix) = Pixmap::new_transparent(tw, th) {
                            let render_ctm = [
                                tw as f64 / bw,
                                0.0,
                                0.0,
                                -(th as f64 / bh),
                                -bx0 * (tw as f64 / bw),
                                by1 * (th as f64 / bh),
                            ];
                            let mut inherited = saved.clone();
                            inherited.fill_pattern_ctx = self.gstate.fill_pattern_ctx.clone();
                            inherited.stroke_pattern_ctx = self.gstate.stroke_pattern_ctx.clone();
                            inherited.ctm = render_ctm;
                            inherited.clip = None;
                            inherited.smask = None;
                            inherited.fill_alpha = 1.0;
                            inherited.stroke_alpha = 1.0;
                            inherited.blend_mode = BlendMode::Normal;
                            self.depth += 1;
                            let mut group_interp = Box::new(Interpreter {
                                doc: self.doc,
                                pixmap: &mut form_pix,
                                initial_ctm: render_ctm,
                                gstate: *inherited,
                                gstate_stack: Vec::new(),
                                current_path: Path::new(),
                                pending_clip: None,
                                pending_clip_fill: None,
                                clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
                                text_matrix: IDENTITY_MAT,
                                text_line_matrix: IDENTITY_MAT,
                                font_cache: self.font_cache,
                                named_font_cache: self.named_font_cache,
                                res_scope: form_scope,
                                next_scope: self.next_scope,
                                form_cache: self.form_cache,
                                smask_img_cache: self.smask_img_cache,
                                limits: self.limits,
                                op_count: self.op_count,
                                form_op_count: self.form_op_count,
                                form_calls: self.form_calls,
form_pixels: self.form_pixels,
                                smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                                glyph_draws: self.glyph_draws,
                                text_steps: self.text_steps,
                                image_pixels_decoded: self.image_pixels_decoded,
                                depth: self.depth,
                                pattern_depth: self.pattern_depth,
                                in_pattern_mean: self.in_pattern_mean,
                                in_compat: false,
                                text_clip_path: Path::new(),
                                text_fill_path: None,
                                text_backdrop: None,
                                ko_spare: None,
                                text_ko_scan: None,
                                text_width_table: None,
                                oc_stack: Vec::new(),
                                type3_d0_mode: false,
                                type3_saw_d0: false,
                                type3_wx: None,
                                knockout: is_knockout,
                                group_backdrop: None,
                                group_alpha: None,
                                group_shape: None,
                                active_forms: self.active_forms.clone(),
                                active_patterns: self.active_patterns.clone(),
                                active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                            });
                            let saved_over = group_interp.form_cache.form_over;
                            let saved_in = group_interp.form_cache.in_oversampled_group;
                            group_interp.form_cache.in_oversampled_group = oversample;
                            group_interp.form_cache.form_over =
                                cur_over * over * (tw as f64 / sx).max(th as f64 / sy).max(1.0);
                            if let Some(ref bytes) = data {
                                let _ = group_interp.execute_stream(bytes, form_res);
                            }
                            group_interp.form_cache.form_over = saved_over;
                            group_interp.form_cache.in_oversampled_group = saved_in;
                            self.op_count = group_interp.op_count;
                            self.form_op_count = group_interp.form_op_count;
                            self.form_calls = group_interp.form_calls;
                    self.form_pixels = group_interp.form_pixels;
                            self.smask_calls = group_interp.smask_calls;
                            self.glyph_draws = group_interp.glyph_draws;
                            self.depth -= 1;
                            if align {
                                // The texture covers whole pixels around the bbox; fade the
                                // partially covered border so content stays clipped to the bbox.
                                let tx0 = sub_px[0];
                                let ty0 = sub_px[1];
                                let tx1 = tx0 + ctm[0] * (orig_bbox[2] - orig_bbox[0]);
                                let ty1 = ty0 - ctm[3] * (orig_bbox[3] - orig_bbox[1]);
                                // Texels per device pixel: tiny groups get at least 2 texels.
                                let kx = tw as f64 / (ctm[0] * bw).max(1e-9);
                                let ky = th as f64 / (-ctm[3] * bh).max(1e-9);
                                let cov = |i: u32, k: f64, a: f64, b: f64| -> f64 {
                                    let (lo, hi) = (i as f64 / k, (i as f64 + 1.0) / k);
                                    ((hi.min(b) - lo.max(a)) * k).clamp(0.0, 1.0)
                                };
                                fade_pixmap_border(&mut form_pix, |x| cov(x, kx, tx0, tx1), |y| {
                                    cov(y, ky, ty0, ty1)
                                });
                            }
                            let mut nx0 = tw;
                            let mut ny0 = th;
                            let mut nx1 = 0u32;
                            let mut ny1 = 0u32;
                            for py in 0..th {
                                let row = (py as usize) * (tw as usize) * 4;
                                for px in 0..tw {
                                    if form_pix.data[row + (px as usize) * 4 + 3] != 0 {
                                        nx0 = nx0.min(px);
                                        ny0 = ny0.min(py);
                                        nx1 = nx1.max(px + 1);
                                        ny1 = ny1.max(py + 1);
                                    }
                                }
                            }
                            let (arc, frac) = if nx0 >= nx1 || ny0 >= ny1 {
                                (
                                    Arc::new(Pixmap::new_transparent(1, 1).unwrap_or(form_pix)),
                                    [0.0, 0.0, 0.0, 0.0],
                                )
                            } else if ((nx1 - nx0) as u64) * ((ny1 - ny0) as u64) * 2
                                < (tw as u64) * (th as u64)
                            {
                                if let Some(cropped) =
                                    form_pix.crop(nx0, ny0, nx1 - nx0, ny1 - ny0)
                                {
                                    (
                                        Arc::new(cropped),
                                        [
                                            nx0 as f64 / tw as f64,
                                            ny0 as f64 / th as f64,
                                            nx1 as f64 / tw as f64,
                                            ny1 as f64 / th as f64,
                                        ],
                                    )
                                } else {
                                    (Arc::new(form_pix), [0.0, 0.0, 1.0, 1.0])
                                }
                            } else {
                                (Arc::new(form_pix), [0.0, 0.0, 1.0, 1.0])
                            };
                            let bytes = arc.data.len();
                            if self.form_cache.form_pix.len() < MAX_FORM_PIX_ENTRIES
                                && self.form_cache.form_pix_bytes + bytes <= MAX_FORM_PIX_BYTES
                            {
                                self.form_cache.form_pix_bytes += bytes;
                                self.form_cache
                                    .form_pix
                                    .insert(cache_key, (Arc::clone(&arc), frac));
                            }
                            Some((arc, frac))
                        } else {
                            None
                        };
                        if let Some((pix_arc, frac)) = cached_arc {
                            if frac[2] > frac[0] && frac[3] > frac[1] {
                                let comp_clip = self.effective_clip();
                                let sub_bx0 = bx0 + frac[0] * bw;
                                let sub_bx1 = bx0 + frac[2] * bw;
                                let sub_by1 = by1 - frac[1] * bh;
                                let sub_by0 = by1 - frac[3] * bh;
                                let unit_to_bbox = [
                                    sub_bx1 - sub_bx0,
                                    0.0,
                                    0.0,
                                    sub_by1 - sub_by0,
                                    sub_bx0,
                                    sub_by0,
                                ];
                                let img_ctm = mat_mul(unit_to_bbox, self.gstate.ctm);
                                // Deep inside an oversampled group chain, the texels painted here
                                // are averaged down later anyway: filtering now would feed
                                // averages to the non-linear blend (ISO 32000 §11.3.5), so take
                                // point samples and leave all averaging to the coarser levels.
                                let point = self.form_cache.in_oversampled_group
                                    && cur_over >= FORM_GROUP_POINT_SAMPLE_OVER
                                    && saved.blend_mode != BlendMode::Normal;
                                self.pixmap.draw_pixmap_affine_ex(
                                    &pix_arc,
                                    img_ctm,
                                    saved.fill_alpha,
                                    saved.blend_mode,
                                    comp_clip.as_deref(),
                                    point,
                                );
                            }
                            if obj_ref.is_some() {
                                self.active_forms.pop();
                            }
                            self.gstate = *saved;
                            self.gstate_stack.truncate(saved_stack_len);
                            self.current_path = saved_path;
                            self.pending_clip = saved_pending_clip;
                            self.initial_ctm = saved_initial_ctm;
                            self.res_scope = saved_scope;
                            return Ok(());
                        }
                    }
                }
            }
        }

        if let Some(bbox) = bbox_opt {
            let mut bp = Path::new();
            let _ = bp.rect(bbox[0], bbox[1], bbox[2] - bbox[0], bbox[3] - bbox[1], self.limits);
            let dev_bp = bp.transform(self.gstate.ctm);
            self.apply_clip_path(&dev_bp, FillRule::NonZero);
            if !self.clip_batch.is_empty() {
                self.flush_clip_batch(false);
            }
        }

        self.depth += 1;
        if has_group
            && (is_isolated
                || is_knockout
                || self.knockout
                || saved.fill_alpha < 0.999
                || saved.blend_mode != BlendMode::Normal
                || saved.smask.is_some())
        {
            let use_dual_clip = !self.knockout
                && saved.blend_mode == BlendMode::Normal
                && self.group_alpha.is_none()
                && self.group_shape.is_none()
                && self.gstate.clip.is_some()
                && self.gstate.smask.is_some();
            let (comp_clip, roi) = if use_dual_clip {
                let c = self.gstate.clip.as_ref().unwrap();
                let sm = self.gstate.smask.as_ref().unwrap();
                let x0 = c.bx0.max(sm.bx0);
                let y0 = c.by0.max(sm.by0);
                let x1 = c.bx1.min(sm.bx1);
                let y1 = c.by1.min(sm.by1);
                let r = if x0 < x1 && y0 < y1 {
                    Some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
                } else {
                    None
                };
                (None, r)
            } else {
                let cc = self.effective_clip();
                let r = if let Some(ref cc) = cc {
                    cc.non_zero_bounds()
                } else {
                    Some((0, 0, self.pixmap.width, self.pixmap.height))
                };
                (cc, r)
            };
            if let Some((mut gx0, mut gy0, mut gx1, mut gy1)) = roi {
                let non_iso_candidate = !is_isolated && !is_knockout;
                let non_iso_key = if non_iso_candidate {
                    obj_ref.map(|r| {
                        (
                            r,
                            [
                                form_initial_ctm[0].to_bits(),
                                form_initial_ctm[1].to_bits(),
                                form_initial_ctm[2].to_bits(),
                                form_initial_ctm[3].to_bits(),
                                form_initial_ctm[4].to_bits(),
                                form_initial_ctm[5].to_bits(),
                            ],
                            self.pixmap.width,
                            self.pixmap.height,
                        )
                    })
                } else {
                    None
                };
                let mut had_non_iso_roi = false;
                if let Some(ref k) = non_iso_key {
                    if let Some(&(rx0, ry0, rx1, ry1)) = self.form_cache.non_iso_roi.get(k) {
                        had_non_iso_roi = true;
                        gx0 = gx0.max(rx0);
                        gy0 = gy0.max(ry0);
                        gx1 = gx1.min(rx1);
                        gy1 = gy1.min(ry1);
                    }
                }
                if gx0 < gx1 && gy0 < gy1 {
                let gw = gx1 - gx0;
                let gh = gy1 - gy0;
                // ISO 32000 §11.4.5-11.4.6: a non-isolated group inherits its parent's backdrop
                // (or the parent's initial backdrop when nested inside a knockout group).
                let child_backdrop: Option<Arc<Pixmap>> = if !is_isolated {
                    if self.knockout {
                        self.group_backdrop
                            .as_ref()
                            .and_then(|bd| bd.crop(gx0, gy0, gw, gh))
                            .map(Arc::new)
                    } else {
                        self.pixmap.crop(gx0, gy0, gw, gh).map(Arc::new)
                    }
                } else {
                    None
                };
                let non_iso_non_ko = !is_isolated && !is_knockout && child_backdrop.is_some();
                let group_pix_opt = if non_iso_non_ko {
                    child_backdrop.as_ref().map(|bd| (**bd).clone())
                } else {
                    Pixmap::new_transparent(gw, gh)
                };
                if let Some(mut group_pix) = group_pix_opt {
                    let shift = [1.0, 0.0, 0.0, 1.0, -(gx0 as f64), -(gy0 as f64)];
                    let shifted_ctm = mat_mul(self.gstate.ctm, shift);
                    let shifted_initial = mat_mul(form_initial_ctm, shift);
                    let mut inherited = saved.clone();
                    inherited.fill_pattern_ctx = self.gstate.fill_pattern_ctx.clone();
                    inherited.stroke_pattern_ctx = self.gstate.stroke_pattern_ctx.clone();
                    inherited.ctm = shifted_ctm;
                    inherited.clip = None;
                    inherited.smask = None;
                    inherited.fill_alpha = 1.0;
                    inherited.stroke_alpha = 1.0;
                    inherited.blend_mode = BlendMode::Normal;
                    let n_px = (gw as usize) * (gh as usize);
                    let child_group_alpha = if non_iso_non_ko {
                        Some(vec![0u8; n_px])
                    } else {
                        None
                    };
                    let child_group_shape = if self.knockout || self.group_shape.is_some() {
                        Some(vec![0u8; n_px])
                    } else {
                        None
                    };
                    let mut group_interp = Box::new(Interpreter {
                        doc: self.doc,
                        pixmap: &mut group_pix,
                        initial_ctm: shifted_initial,
                        gstate: *inherited,
                        gstate_stack: Vec::new(),
                        current_path: Path::new(),
                        pending_clip: None,
                        pending_clip_fill: None,
                        clip_fill_chain: None,
            clip_batch: Vec::new(),
            clip_batch_bbox: [0; 4],
                        text_matrix: IDENTITY_MAT,
                        text_line_matrix: IDENTITY_MAT,
                        font_cache: self.font_cache,
                        named_font_cache: self.named_font_cache,
                        res_scope: form_scope,
                        next_scope: self.next_scope,
                        form_cache: self.form_cache,
                        smask_img_cache: self.smask_img_cache,
                        limits: self.limits,
                        op_count: self.op_count,
                        form_op_count: self.form_op_count,
                        form_calls: self.form_calls,
form_pixels: self.form_pixels,
                        smask_calls: self.smask_calls,
            smask_depth: self.smask_depth,
                        glyph_draws: self.glyph_draws,
                        text_steps: self.text_steps,
                        image_pixels_decoded: self.image_pixels_decoded,
                        depth: self.depth,
                        pattern_depth: self.pattern_depth,
                        in_pattern_mean: self.in_pattern_mean,
                        in_compat: false,
                        text_clip_path: Path::new(),
                        text_fill_path: None,
                        text_backdrop: None,
                        ko_spare: None,
                        text_ko_scan: None,
                        text_width_table: None,
                        oc_stack: Vec::new(),
                        type3_d0_mode: false,
                        type3_saw_d0: false,
                        type3_wx: None,
                        knockout: is_knockout,
                        group_backdrop: child_backdrop.clone(),
                        group_alpha: child_group_alpha,
                        group_shape: child_group_shape,
                        active_forms: self.active_forms.clone(),
                        active_patterns: self.active_patterns.clone(),
                        active_type3: self.active_type3.clone(),
            text_collector: None,
            cov_layer: None,
            dot_layer: None,
            pending_text: Vec::new(),
            pending_text_clip: None,
            pending_text_ko: false,
                    });
                    if let Some(ref bytes) = data {
                        let _ = group_interp.execute_stream(bytes, form_res);
                    } else if let Some(s) = stm {
                        let _ = group_interp
                            .execute_page_contents(&[(s.clone(), obj_ref)], form_res);
                    }
                    self.op_count = group_interp.op_count;
                    self.form_op_count = group_interp.form_op_count;
                    self.form_calls = group_interp.form_calls;
                    self.form_pixels = group_interp.form_pixels;
                    self.smask_calls = group_interp.smask_calls;
                    self.glyph_draws = group_interp.glyph_draws;
                    let child_shape_done = group_interp.group_shape;
                    if non_iso_non_ko {
                        if let (Some(ref bd), Some(ref ga)) =
                            (&child_backdrop, &group_interp.group_alpha)
                        {
                            if !had_non_iso_roi && (gw as u64) * (gh as u64) > 4096 {
                                if let Some(ref k) = non_iso_key {
                                    let mut ax0 = gw;
                                    let mut ay0 = gh;
                                    let mut ax1 = 0u32;
                                    let mut ay1 = 0u32;
                                    for (py, row) in
                                        ga.chunks_exact(gw as usize).take(gh as usize).enumerate()
                                    {
                                        if let Some(first) = row.iter().position(|&v| v != 0) {
                                            let last = row.iter().rposition(|&v| v != 0).unwrap_or(first);
                                            ax0 = ax0.min(first as u32);
                                            ax1 = ax1.max(last as u32 + 1);
                                            ay0 = ay0.min(py as u32);
                                            ay1 = ay1.max(py as u32 + 1);
                                        }
                                    }
                                    if ax0 >= ax1 || ay0 >= ay1 {
                                        if self.form_cache.non_iso_roi.len() < 256 {
                                            self.form_cache.non_iso_roi.insert(*k, (0, 0, 0, 0));
                                        }
                                    } else if ((ax1 - ax0) as u64) * ((ay1 - ay0) as u64) * 4
                                        < (gw as u64) * (gh as u64)
                                    {
                                        if self.form_cache.non_iso_roi.len() < 256 {
                                            self.form_cache.non_iso_roi.insert(
                                                *k,
                                                (
                                                    gx0 + ax0.saturating_sub(1),
                                                    gy0 + ay0.saturating_sub(1),
                                                    (gx0 + ax1 + 1).min(gx1),
                                                    (gy0 + ay1 + 1).min(gy1),
                                                ),
                                            );
                                        }
                                    }
                                }
                            }
                            group_pix.remove_non_isolated_backdrop(bd, ga);
                        }
                    }
                    if use_dual_clip {
                        self.pixmap.composite_over_at_dual_clip(
                            &group_pix,
                            gx0,
                            gy0,
                            saved.fill_alpha,
                            self.gstate.clip.as_deref(),
                            self.gstate.smask.as_deref(),
                        );
                    } else {
                        self.pixmap.composite_over_at_ex(
                            &group_pix,
                            gx0,
                            gy0,
                            saved.fill_alpha,
                            saved.blend_mode,
                            comp_clip.as_deref(),
                            self.knockout,
                            self.group_backdrop.as_deref(),
                            child_shape_done.as_deref(),
                            self.group_alpha.as_deref_mut(),
                            self.group_shape.as_deref_mut(),
                        );
                    }
                }
                }
            }
        } else {
            if has_group {
                self.gstate.fill_alpha = 1.0;
                self.gstate.stroke_alpha = 1.0;
                self.gstate.blend_mode = BlendMode::Normal;
            }
            if let Some(ref bytes) = data {
                let _ = self.execute_stream(bytes, form_res);
            } else if let Some(s) = stm {
                let _ = self.execute_page_contents(&[(s.clone(), obj_ref)], form_res);
            }
        }
        self.depth -= 1;
        if obj_ref.is_some() {
            self.active_forms.pop();
        }
        self.gstate = *saved;
        self.gstate_stack.truncate(saved_stack_len);
        self.current_path = saved_path;
        self.pending_clip = saved_pending_clip;
        self.initial_ctm = saved_initial_ctm;
        self.res_scope = saved_scope;
        Ok(())
    }

    fn draw_image_xobject(
        &mut self,
        stm: &PdfStream,
        obj_ref: Option<ObjRef>,
        resources: &Dict,
    ) -> Result<()> {
        if self.text_collector.is_some() {
            return Ok(());
        }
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

        let resolved_stm_dict = self.doc.resolve_stream_filter_dict(&stm.dict);
        let (filters, parms) = extract_filters(&resolved_stm_dict);
        let is_plain_flate =
            filters.len() == 1 && (filters[0] == "FlateDecode" || filters[0] == "Fl");
        let px_count = (w as u64) * (h as u64);
        let streaming_candidate = is_plain_flate
            && !is_mask
            && bpc == 8
            && px_count > 16_777_216
            && w <= 100_000
            && h <= 100_000;
        // Keep the existing compressed-size guard for images beyond the normal pixel limit.
        let oversized_streaming = streaming_candidate
            && (stm.data_len as u64) >= 512_000
            && px_count <= (stm.data_len as u64).saturating_mul(64);
        let ctm = self.gstate.ctm;
        let (canvas_w, canvas_h) = (self.pixmap.width, self.pixmap.height);
        let projected_size = || {
            let projected_axis = |a: f64, b: f64, canvas: u32, source: u32| {
                ((a.hypot(b) - 1e-6).ceil().clamp(1.0, canvas.clamp(1, 2048) as f64) as u32)
                    .min(source)
            };
            (
                projected_axis(ctm[0], ctm[1], canvas_w, w),
                projected_axis(ctm[2], ctm[3], canvas_h, h),
            )
        };
        let bounded_streaming = if streaming_candidate
            && !oversized_streaming
            && px_count <= self.limits.max_image_pixels
            && obj_ref.is_some()
            && ["Decode", "Mask", "SMask", "DecodeParms"]
                .iter()
                .all(|&name| !stm.dict.contains_key(name))
        {
            let cs = stm.dict.get("ColorSpace")
                .map(|o| self.resolve_image_colorspace(o, resources))
                .unwrap_or_else(|| self.device_cs(1, resources));
            let (tw, th) = projected_size();
            if matches!(cs, ColorSpace::DeviceGray | ColorSpace::DeviceRGB)
                && px_count.saturating_mul(cs.n_components() as u64) <= self.limits.max_stream_decode_bytes as u64
                && u64::from(tw) * u64::from(th) <= px_count / 4
            {
                Some(((tw, th), cs))
            } else {
                None
            }
        } else {
            None
        };
        let streaming_size = bounded_streaming.as_ref().map(|(size, _)| *size)
            .or_else(|| oversized_streaming.then(projected_size));
        // Images drawn far below their resolution are kept at twice their device size, and
        // JPEGs are decoded at a reduced DCT scale of at least 1.25x their device size, so the
        // final draw still area-averages. The cache key carries the size so a later zoom-in
        // decodes them again.
        let reducible = !is_mask && streaming_size.is_none() && !stm.dict.contains_key("Mask");
        let reduce_to = reducible.then(|| reduced_image_size(w, h, ctm, 2.0)).flatten();
        // The decoder delivers the JPEG's own frame size, which may disagree with /Width
        // /Height; scale against what will actually be decoded.
        let (jw, jh) = if reducible && matches!(filters.as_slice(), ["DCTDecode" | "DCT"]) {
            self.jpeg_frame_dims(stm, obj_ref).unwrap_or((w, h))
        } else {
            (w, h)
        };
        let jpeg_target = (reducible && filters.iter().any(|f| matches!(*f, "DCTDecode" | "DCT")))
            .then(|| image_target_size(jw, jh, ctm, 1.25))
            .flatten()
            .filter(|&(tw, th)| tw <= jw / 2 && th <= jh / 2);
        let img_scope = self.image_cache_scope(stm.dict.get("ColorSpace"), resources);
        let cache_key = obj_ref.map(|r| {
            (r, img_scope, bounded_streaming.as_ref().map(|(size, _)| *size).or(jpeg_target).or(reduce_to))
        });

        // Reuse decoded Image XObject across repeated `Do` invocations (`fotos`, icons, stamps).
        if !is_mask {
            if let Some(key) = cache_key {
                self.form_cache.images_tick += 1;
                let tick = self.form_cache.images_tick;
                if let Some(cached) = self.form_cache.images.get_mut(&key).map(|e| {
                    e.1 = tick;
                    e.0.clone()
                }) {
                    // ISO 32000-1 Table 89: an image's /SMask overrides the graphics state /SMask.
                    let eff_clip = if cached.smask.is_some() || stm.dict.get("SMask").is_some() {
                        self.clip_only()
                    } else {
                        self.effective_clip()
                    };
                    let hi_ref = if let Some(ref arc) = cached.smask {
                        Some((arc.width, arc.height, arc.alpha.as_slice()))
                    } else {
                        cached
                            .hi_mask
                            .as_ref()
                            .map(|(mw, mh, buf)| (*mw, *mh, buf.as_slice()))
                    };
                    if self.knockout || self.group_alpha.is_some() || self.group_shape.is_some() {
                        if let Some(mut tmp) =
                            Pixmap::new_transparent(self.pixmap.width, self.pixmap.height)
                        {
                            tmp.draw_image_with_mask(
                                cached.w,
                                cached.h,
                                &cached.rgba,
                                self.gstate.ctm,
                                1.0,
                                BlendMode::Normal,
                                eff_clip.as_deref(),
                                hi_ref,
                            );
                            self.pixmap.composite_over_at_ex(
                                &tmp,
                                0,
                                0,
                                self.gstate.fill_alpha,
                                self.gstate.blend_mode,
                                None,
                                self.knockout,
                                self.group_backdrop.as_deref(),
                                None,
                                self.group_alpha.as_deref_mut(),
                                self.group_shape.as_deref_mut(),
                            );
                        }
                    } else {
                        self.pixmap.draw_image_with_mask(
                            cached.w,
                            cached.h,
                            &cached.rgba,
                            self.gstate.ctm,
                            self.gstate.fill_alpha,
                            self.gstate.blend_mode,
                            eff_clip.as_deref(),
                            hi_ref,
                        );
                    }
                    return Ok(());
                }
            }
        }

        // Large 1-bit image masks drawn well below their resolution are area-averaged straight
        // from their packed bits to about twice their device size, so they never need a full
        // 4-bytes-per-sample buffer (a 576-megapixel mask is 72 MB packed).
        let big_mask_size = (is_mask
            && bpc == 1
            && px_count > 16_777_216
            && !filters.iter().any(|f| matches!(*f, "JBIG2Decode" | "DCTDecode" | "DCT" | "JPXDecode")))
        .then(|| image_target_size(w, h, ctm, 2.0))
        .flatten()
        .map(|(tw, th)| {
            let cap = (2 * canvas_w.max(canvas_h)).clamp(1, 8192);
            (tw.min(cap).max(1), th.min(cap).max(1))
        })
        .filter(|&(tw, th)| (tw as u64) * (th as u64) * 4 <= px_count);

        if !oversized_streaming && big_mask_size.is_none() {
            if px_count > self.limits.max_image_pixels {
                return Err(PdfError::LimitExceeded("image XObject pixel count"));
            }
            // Cumulative per-page decoded image budget prevents thumbnail bombs (`jpeg_progresivos`,
            // 48×67M px) while allowing legitimate multi-strip scanned/tiled pages (up to 512M px
            // when each individual image is <= 16M px).
            let page_budget = if px_count > 16_000_000 {
                self.limits.max_image_pixels
            } else {
                self.limits.max_image_pixels.saturating_mul(2)
            };
            if self.image_pixels_decoded.saturating_add(px_count) > page_budget {
                return Ok(());
            }
            self.image_pixels_decoded = self.image_pixels_decoded.saturating_add(px_count);
        }

        let decode_arr: Option<Vec<f64>> = stm
            .dict
            .get("Decode")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| {
                o.as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
            });
        // ISO 32000 §11.6.5.3: decode optional /SMask (and its /Matte) BEFORE decoding the
        // image itself so (1) /SMask takes precedence over /Mask and (2) /Matte can un-premultiply
        // raw image color components in the parent image's color space.
        let mut hi_mask_arc: Option<Arc<DecodedSMask>> = None;
        if let Some(smask_obj) = stm.dict.get("SMask") {
            let smask_ref = smask_obj.as_ref();
            if let Some(r) = smask_ref {
                if let Some(cached) = self.smask_img_cache.get(&r) {
                    hi_mask_arc = Some(cached.clone());
                }
            }
            if hi_mask_arc.is_none() {
                if let Ok(PdfObject::Stream(sm_stm)) = self.doc.resolve(smask_obj) {
                    if let Some(decoded_sm) = self.decode_smask_image(&sm_stm, smask_ref) {
                        let arc = Arc::new(decoded_sm);
                        if let Some(r) = smask_ref {
                            if self.smask_img_cache.len() < 128 {
                                self.smask_img_cache.insert(r, arc.clone());
                            }
                        }
                        hi_mask_arc = Some(arc);
                    }
                }
            }
        }
        let has_smask = hi_mask_arc.is_some();
        let smask_matte: Option<(&[f64], u32, u32, &[u8])> = hi_mask_arc.as_ref().and_then(|sm| {
            sm.matte
                .as_deref()
                .map(|m| (m, sm.width, sm.height, sm.alpha.as_slice()))
        });

        let color_key_mask: Option<Vec<f64>> = if !has_smask {
            stm.dict
                .get("Mask")
                .and_then(|o| self.doc.resolve(o).ok())
                .and_then(|o| {
                    o.as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
                })
        } else {
            None
        };

        let is_jpeg = filters.iter().any(|&f| f == "DCTDecode" || f == "DCT");
        let is_jpx = filters.iter().any(|&f| f == "JPXDecode");
        let is_jbig2 = filters.iter().any(|&f| f == "JBIG2Decode");

        // An upright, minified streamed image is reduced straight onto the device pixel grid
        // with an exact box filter (each device pixel = mean of the source area under it), then
        // drawn 1:1, so sub-pixel detail averages out instead of being resampled twice.
        // Only uncached (oversized) decodes: a cached image must stay valid for any CTM.
        let pixel_grid = streaming_size.filter(|_| oversized_streaming && big_mask_size.is_none()).and_then(|_| {
            if ctm[1] != 0.0 || ctm[2] != 0.0 || ctm[0] <= 0.0 || ctm[3] >= 0.0 {
                return None;
            }
            if ["Mask", "SMask"].iter().any(|&k| stm.dict.contains_key(k)) {
                return None;
            }
            let (a, d) = (ctm[0], -ctm[3]);
            if a > w as f64 || d > h as f64 {
                return None;
            }
            let (left, top) = (ctm[4], ctm[5] + ctm[3]);
            let gx0 = left.max(0.0).floor();
            let gx1 = (left + a).min(canvas_w as f64).ceil();
            let gy0 = top.max(0.0).floor();
            let gy1 = (top + d).min(canvas_h as f64).ceil();
            if !(gx1 > gx0 && gy1 > gy0) || gx1 - gx0 > 8192.0 || gy1 - gy0 > 8192.0 {
                return None;
            }
            let edges = |g0: f64, n: f64, origin: f64, extent: f64, src: u32| -> Vec<f64> {
                (0..=n as usize)
                    .map(|i| ((g0 + i as f64 - origin) / extent * src as f64).clamp(0.0, src as f64))
                    .collect()
            };
            let xe = edges(gx0, gx1 - gx0, left, a, w);
            let ye = edges(gy0, gy1 - gy0, top, d, h);
            Some((xe, ye, gx0, gy0, w as f64 / a, h as f64 / d))
        });
        let mut draw_ctm = self.gstate.ctm;
        let (mut w, mut h) = (w, h);
        let rgba = if let Some((tw, th)) = big_mask_size {
            let Ok(packed) = self.doc.decode_stream(stm, obj_ref) else {
                return Ok(());
            };
            let invert = decode_arr.as_deref().is_some_and(|d| d.len() >= 2 && d[0] > d[1]);
            let fill_rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            let cov = downsample_mask_bits(&packed, w, h, invert, tw, th);
            w = tw;
            h = th;
            let fr = (fill_rgb[0] * 255.0 + 0.5) as u8;
            let fg = (fill_rgb[1] * 255.0 + 0.5) as u8;
            let fb = (fill_rgb[2] * 255.0 + 0.5) as u8;
            let mut out = Vec::with_capacity(cov.len() * 4);
            for a in cov {
                if a == 0 {
                    out.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    out.extend_from_slice(&[fr, fg, fb, a]);
                }
            }
            out
        } else if let Some((tw, th)) = streaming_size {
            let (tw, th) = pixel_grid
                .as_ref()
                .map_or((tw, th), |(xe, ye, ..)| ((xe.len() - 1) as u32, (ye.len() - 1) as u32));
            let bounded = bounded_streaming.is_some();
            let cs = bounded_streaming.map(|(_, cs)| cs).unwrap_or_else(|| {
                stm.dict.get("ColorSpace")
                    .map(|o| self.resolve_image_colorspace(o, resources))
                    .unwrap_or_else(|| self.device_cs(1, resources))
            });
            let nc = cs.n_components();
            let owned_raw;
            let raw_slice: &[u8] = if let Some(s) = self.doc.raw_stream_slice(stm) {
                s
            } else {
                owned_raw = self.doc.raw_stream_bytes(stm, obj_ref);
                &owned_raw
            };
            let pixels = match crate::filter::decode_flate_image_downsampled(
                raw_slice,
                parms.first().copied().flatten(),
                w,
                h,
                nc,
                tw,
                th,
                pixel_grid.as_ref().map(|(xe, ye, ..)| (xe.as_slice(), ye.as_slice())),
            ) {
                Ok(pixels) => pixels,
                Err(err) if bounded => return Err(err),
                Err(_) => return Ok(()),
            };
            w = tw;
            h = th;
            let fill_rgb = self.gstate.fill_cs.to_rgb(&self.gstate.fill_color);
            let mut rgba = decode_raw_image_to_rgba(
                w,
                h,
                8,
                false,
                fill_rgb,
                &cs,
                &pixels,
                decode_arr.as_deref(),
                color_key_mask.as_deref(),
                smask_matte,
            );
            if let Some((xe, ye, gx0, gy0, src_per_px_x, src_per_px_y)) = &pixel_grid {
                // Device pixels only partly covered by the image keep that coverage as alpha.
                let cov = |e: &[f64], i: usize, per_px: f64| ((e[i + 1] - e[i]) / per_px).clamp(0.0, 1.0);
                for (j, row) in rgba.chunks_exact_mut(w as usize * 4).enumerate() {
                    let cy = cov(ye, j, *src_per_px_y);
                    for (i, px) in row.chunks_exact_mut(4).enumerate() {
                        let c = cy * cov(xe, i, *src_per_px_x);
                        if c < 1.0 {
                            px[3] = (px[3] as f64 * c).round() as u8;
                        }
                    }
                }
                draw_ctm = [w as f64, 0.0, 0.0, -(h as f64), *gx0, gy0 + h as f64];
            }
            rgba
        } else if is_jpeg {
            let pdf_cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_image_colorspace(o, resources));
            let prefetched = obj_ref
                .and_then(|r| self.form_cache.jpeg_prefetch.remove(&(r, jpeg_target)))
                .and_then(|(rx, bytes)| {
                    self.form_cache.jpeg_prefetch_bytes = self.form_cache.jpeg_prefetch_bytes.saturating_sub(bytes);
                    rx.recv().ok().flatten()
                })
                .filter(|&(_, ready)| {
                    !ready || (decode_arr.is_none() && color_key_mask.is_none() && smask_matte.is_none())
                });
            let (jpeg, rgba_ready) = if let Some(p) = prefetched {
                p
            } else {
                let raw = self.doc.raw_stream_bytes(stm, obj_ref);
                let pre_jpeg = decode_prefix_filters(
                    &raw,
                    &resolved_stm_dict,
                    &["DCTDecode", "DCT"],
                    self.limits,
                );
                let color_transform = extract_color_transform(&resolved_stm_dict, &filters, &parms);
                let min_size = jpeg_target.map(|(tw, th)| (tw as f64 / jw as f64, th as f64 / jh as f64));
                let Ok(jpeg) =
                    crate::filter::decode_jpeg_scaled(&pre_jpeg, color_transform, min_size, self.limits)
                else {
                    return Ok(());
                };
                (jpeg, false)
            };
            if jpeg.width > 0 && jpeg.height > 0 {
                w = jpeg.width;
                h = jpeg.height;
            }
            if rgba_ready {
                jpeg.data
            } else {
                jpeg_to_rgba(
                    &jpeg,
                    pdf_cs.as_ref(),
                    decode_arr.as_deref(),
                    color_key_mask.as_deref(),
                    smask_matte,
                )
            }
        } else if is_jpx {
            let raw = self.doc.raw_stream_bytes(stm, obj_ref);
            let pre_jpx = decode_prefix_filters(&raw, &resolved_stm_dict, &["JPXDecode"], self.limits);
            let pdf_cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_image_colorspace(o, resources));
            // ISO 32000 §7.4.9: when an Image XObject explicitly specifies /ColorSpace [/Indexed ...],
            // decode the raw JP2 codestream (`jp2c`) so the PDF's Indexed palette takes precedence
            // over any embedded JP2 `pclr` box.
            // Drawn far below its resolution, a lower wavelet resolution level is decoded (at
            // least the `reduce_to` size); never for palette indices.
            let jpx_min = reduce_to.map(|(tw, th)| (tw as f64 / w as f64, th as f64 / h as f64));
            let jpx_res = if matches!(pdf_cs, Some(ColorSpace::Indexed { .. })) {
                extract_jp2_codestream(&pre_jpx)
                    .and_then(|cs| decode_jpx(cs, None, self.limits).ok())
                    .map(Ok)
                    .unwrap_or_else(|| decode_jpx(&pre_jpx, None, self.limits))
            } else {
                decode_jpx(&pre_jpx, jpx_min, self.limits)
            };
            let Ok(jpx) = jpx_res else {
                return Ok(());
            };
            w = jpx.width;
            h = jpx.height;
            jpx_to_rgba(&jpx, bpc, pdf_cs.as_ref(), decode_arr.as_deref())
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
            let pre_jbig2 = decode_prefix_filters(&raw, &resolved_stm_dict, &["JBIG2Decode"], self.limits);
            let Ok(pixels) =
                crate::filter::decode_jbig2(&pre_jbig2, globals_bytes.as_deref(), self.limits)
            else {
                return Ok(());
            };
            let cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_image_colorspace(o, resources))
                .unwrap_or_else(|| self.device_cs(0, resources));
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
                smask_matte,
            )
        } else {
            let Ok(pixels) = self.decode_image_stream(stm, obj_ref) else {
                return Ok(());
            };
            let cs = stm
                .dict
                .get("ColorSpace")
                .map(|o| self.resolve_image_colorspace(o, resources))
                .unwrap_or_else(|| self.device_cs(1, resources));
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
                smask_matte,
            )
        };

        let rgba = match reduce_to {
            Some((tw, th))
                if tw <= w
                    && th <= h
                    && (tw as u64) * (th as u64) * 2 <= (w as u64) * (h as u64)
                    && rgba.len() >= (w as usize) * (h as usize) * 4 =>
            {
                let small = downsample_rgba_area(w, h, &rgba, tw, th);
                (w, h) = (tw, th);
                small
            }
            _ => rgba,
        };

        // High-resolution independent mask buffer (`mascara_fina`): supports both
        // `/Mask <ImageMaskStream>` and `/SMask <GrayImageStream>` without downsampling to image size.
        let mut hi_mask: Option<(u32, u32, Vec<u8>)> = None;

        // Explicit /Mask <Stream> (ignored when /SMask is present per ISO 32000 §11.6.5.3).
        if !has_smask && color_key_mask.is_none() {
            if let Some(mask_obj) = stm.dict.get("Mask") {
                let mask_ref = mask_obj.as_ref();
                if let Ok(PdfObject::Stream(m_stm)) = self.doc.resolve(mask_obj) {
                    if let Ok(m_bytes) = self.doc.decode_stream(&m_stm, mask_ref) {
                        let mw = m_stm.dict.get("Width").and_then(|o| o.as_int()).unwrap_or(w as i64).max(1) as u32;
                        let mh = m_stm.dict.get("Height").and_then(|o| o.as_int()).unwrap_or(h as i64).max(1) as u32;
                        let mask_decode: Option<Vec<f64>> = m_stm
                            .dict
                            .get("Decode")
                            .and_then(|o| self.doc.resolve(o).ok())
                            .and_then(|o| {
                                o.as_array()
                                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
                            });
                        let is_explicit_img_mask = m_stm
                            .dict
                            .get("ImageMask")
                            .and_then(|o| o.as_bool())
                            .unwrap_or(false);
                        let default_invert =
                            !is_explicit_img_mask && m_stm.dict.get("ColorSpace").is_some();
                        let invert = mask_decode
                            .as_deref()
                            .map(|d| d.len() >= 2 && d[0] > d[1])
                            .unwrap_or(default_invert);
                        if (mw as u64) * (mh as u64) <= self.limits.max_image_pixels {
                            let row_bytes = (mw as usize + 7) / 8;
                            let mut buf = vec![0u8; (mw as usize) * (mh as usize)];
                            for y in 0..mh as usize {
                                for x in 0..mw as usize {
                                    let byte = m_bytes.get(y * row_bytes + x / 8).copied().unwrap_or(0);
                                    let bit = (byte >> (7 - (x % 8))) & 1;
                                    let opaque = if invert { bit == 1 } else { bit == 0 };
                                    if opaque {
                                        buf[y * mw as usize + x] = 255;
                                    }
                                }
                            }
                            hi_mask = Some((mw, mh, buf));
                        }
                    }
                }
            }
        }

        // ISO 32000-1 Table 89: an image XObject's /SMask overrides the graphics state /SMask.
        let eff_clip = if hi_mask_arc.is_some() || stm.dict.get("SMask").is_some() {
            self.clip_only()
        } else {
            self.effective_clip()
        };
        if is_mask {
            if let Some(pat_name) = self.gstate.fill_pattern.clone() {
                if let Some(inv_ctm) = mat_invert(self.gstate.ctm) {
                    let pw = self.pixmap.width as usize;
                    let ph = self.pixmap.height as usize;
                    let (rx0, ry0, rx1, ry1) = if let Some(ref c) = eff_clip {
                        match c.non_zero_bounds() {
                            Some(b) => (b.0 as usize, b.1 as usize, b.2 as usize, b.3 as usize),
                            None => return Ok(()),
                        }
                    } else {
                        (0, 0, pw, ph)
                    };
                    let mut mask_buf = vec![0u8; pw * ph];
                    let iw = w as usize;
                    let ih = h as usize;
                    let src_dx = (inv_ctm[0].abs() + inv_ctm[2].abs()) * iw as f64;
                    let src_dy = (inv_ctm[1].abs() + inv_ctm[3].abs()) * ih as f64;
                    let downscale = (src_dx > 1.15 || src_dy > 1.15) && iw > 1 && ih > 1;
                    let half_du = 0.5 * (inv_ctm[0].abs() + inv_ctm[2].abs());
                    let half_dv = 0.5 * (inv_ctm[1].abs() + inv_ctm[3].abs());
                    let clip_ref = eff_clip
                        .as_deref()
                        .map_or(ClipRef::None, |c| c.clip_ref(rx0, ry0, rx1, ry1));
                    for y in ry0..ry1 {
                        let py = y as f64 + 0.5;
                        for x in rx0..rx1 {
                            let px = x as f64 + 0.5;
                            let (u, v) = mat_transform_point(inv_ctm, px, py);
                            if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
                                let ma = if downscale {
                                    let u0 = ((u - half_du).max(0.0) * iw as f64).floor() as usize;
                                    let u1 = (((u + half_du).min(1.0) * iw as f64).ceil() as usize).clamp(u0 + 1, iw);
                                    let v0 = (((1.0 - (v + half_dv).min(1.0)) * ih as f64).floor() as usize).min(ih - 1);
                                    let v1 = (((1.0 - (v - half_dv).max(0.0)) * ih as f64).ceil() as usize).clamp(v0 + 1, ih);
                                    let step_x = ((u1 - u0) / 4).max(1);
                                    let step_y = ((v1 - v0) / 4).max(1);
                                    let mut sum = 0u32;
                                    let mut cnt = 0u32;
                                    let mut sy = v0;
                                    while sy < v1 {
                                        let row_base = sy * iw;
                                        let mut sx = u0;
                                        while sx < u1 {
                                            sum += rgba[(row_base + sx) * 4 + 3] as u32;
                                            cnt += 1;
                                            sx += step_x;
                                        }
                                        sy += step_y;
                                    }
                                    if cnt > 0 { (sum / cnt) as u8 } else { 0 }
                                } else {
                                    let ix = ((u * iw as f64) as usize).min(iw - 1);
                                    let iy = (((1.0 - v) * ih as f64) as usize).min(ih - 1);
                                    rgba[(iy * iw + ix) * 4 + 3]
                                };
                                if ma > 0 {
                                    let ca = clip_ref.at(y * pw, x, y);
                                    mask_buf[y * pw + x] =
                                        ((ma as u16 * ca as u16) / 255) as u8;
                                }
                            }
                        }
                    }
                    let mask = ClipMask::from_alpha(
                        self.pixmap.width,
                        self.pixmap.height,
                        mask_buf,
                    );
                    self.paint_pattern(&pat_name, resources, &mask, self.gstate.fill_alpha, false);
                }
                return Ok(());
            }
        }
        let hi_ref = if let Some(ref arc) = hi_mask_arc {
            Some((arc.width, arc.height, arc.alpha.as_slice()))
        } else {
            hi_mask.as_ref().map(|(mw, mh, buf)| (*mw, *mh, buf.as_slice()))
        };
        if self.knockout || self.group_alpha.is_some() || self.group_shape.is_some() {
            if let Some(mut tmp) = Pixmap::new_transparent(self.pixmap.width, self.pixmap.height) {
                tmp.draw_image_with_mask(
                    w,
                    h,
                    &rgba,
                    draw_ctm,
                    1.0,
                    BlendMode::Normal,
                    eff_clip.as_deref(),
                    hi_ref,
                );
                self.pixmap.composite_over_at_ex(
                    &tmp,
                    0,
                    0,
                    self.gstate.fill_alpha,
                    self.gstate.blend_mode,
                    None,
                    self.knockout,
                    self.group_backdrop.as_deref(),
                    None,
                    self.group_alpha.as_deref_mut(),
                    self.group_shape.as_deref_mut(),
                );
            }
        } else {
            self.pixmap.draw_image_with_mask(
                w,
                h,
                &rgba,
                draw_ctm,
                self.gstate.fill_alpha,
                self.gstate.blend_mode,
                eff_clip.as_deref(),
                hi_ref,
            );
        }

        // Populate the Image XObject cache for repeated `Do` calls on this and later pages,
        // evicting the least recently used entries beyond its budget.
        if !is_mask && !oversized_streaming {
            if let Some(key) = cache_key {
                const MAX_ENTRIES: usize = 256;
                const MAX_BYTES: usize = 256 * 1024 * 1024;
                let entry_bytes = rgba.len()
                    + hi_mask.as_ref().map(|(_, _, b)| b.len()).unwrap_or(0);
                if entry_bytes <= 48 * 1024 * 1024 {
                    let cache = &mut self.form_cache;
                    while !cache.images.is_empty()
                        && (cache.images.len() >= MAX_ENTRIES
                            || cache.images_bytes.saturating_add(entry_bytes) > MAX_BYTES)
                    {
                        let oldest = cache.images.iter().min_by_key(|(_, e)| e.1).map(|(k, _)| *k);
                        let Some(e) = oldest.and_then(|k| cache.images.remove(&k)) else {
                            break;
                        };
                        cache.images_bytes -= e.0.rgba.len() + e.0.hi_mask.as_ref().map_or(0, |(_, _, b)| b.len());
                    }
                    cache.images_tick += 1;
                    cache.images_bytes += entry_bytes;
                    let img = Arc::new(CachedImage { w, h, rgba, hi_mask, smask: hi_mask_arc });
                    if let Some(old) = cache.images.insert(key, (img, cache.images_tick)) {
                        cache.images_bytes -= old.0.rgba.len() + old.0.hi_mask.as_ref().map_or(0, |(_, _, b)| b.len());
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_smask_image(
        &mut self,
        sm_stm: &PdfStream,
        sm_ref: Option<ObjRef>,
    ) -> Option<DecodedSMask> {
        let matte: Option<Vec<f64>> = sm_stm
            .dict
            .get("Matte")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| {
                o.as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect::<Vec<f64>>())
            })
            .filter(|v| !v.is_empty());
        let sw = sm_stm
            .dict
            .get("Width")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as u32;
        let sh = sm_stm
            .dict
            .get("Height")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as u32;
        if sw == 0 || sh == 0 || (sw as u64) * (sh as u64) > self.limits.max_image_pixels {
            return None;
        }
        let bpc = sm_stm
            .dict
            .get("BitsPerComponent")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(8)
            .clamp(1, 16) as usize;
        let decode_arr: Option<Vec<f64>> = sm_stm
            .dict
            .get("Decode")
            .and_then(|o| self.doc.resolve(o).ok())
            .and_then(|o| {
                o.as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_f64()).collect())
            });
        let apply_dec = |t: f64| -> u8 {
            let v = if let Some(ref d) = decode_arr {
                if d.len() >= 2 {
                    d[0] + t * (d[1] - d[0])
                } else {
                    t
                }
            } else {
                t
            };
            (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
        };

        let resolved_sm_dict = self.doc.resolve_stream_filter_dict(&sm_stm.dict);
        let (filters, parms) = extract_filters(&resolved_sm_dict);
        if filters.iter().any(|&f| f == "DCTDecode" || f == "DCT") {
            let raw = self.doc.raw_stream_bytes(sm_stm, sm_ref);
            let pre_jpeg = decode_prefix_filters(
                &raw,
                &resolved_sm_dict,
                &["DCTDecode", "DCT"],
                self.limits,
            );
            let color_transform = extract_color_transform(&resolved_sm_dict, &filters, &parms);
            let jpeg = decode_jpeg_with_options(&pre_jpeg, color_transform, self.limits).ok()?;
            if jpeg.width == 0 || jpeg.height == 0 {
                return None;
            }
            let n = (jpeg.width as usize) * (jpeg.height as usize);
            let mut buf = Vec::with_capacity(n);
            match jpeg.channels {
                1 => {
                    for &g in &jpeg.data {
                        buf.push(apply_dec(g as f64 / 255.0));
                    }
                }
                3 => {
                    for c in jpeg.data.chunks_exact(3) {
                        let y = lum([c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0]);
                        buf.push(apply_dec(y as f64));
                    }
                }
                _ => {
                    for chunk in jpeg.data.chunks_exact(jpeg.channels as usize) {
                        buf.push(apply_dec(chunk[0] as f64 / 255.0));
                    }
                }
            }
            return Some(DecodedSMask {
                width: jpeg.width,
                height: jpeg.height,
                alpha: buf,
                matte,
            });
        }

        if filters.iter().any(|&f| f == "JPXDecode") {
            let raw = self.doc.raw_stream_bytes(sm_stm, sm_ref);
            let pre_jpx = decode_prefix_filters(&raw, &sm_stm.dict, &["JPXDecode"], self.limits);
            let jpx = decode_jpx(&pre_jpx, None, self.limits).ok()?;
            let stride = jpx.channels as usize + usize::from(jpx.has_alpha);
            if stride == 0 || jpx.width == 0 || jpx.height == 0 {
                return None;
            }
            let mut buf = Vec::with_capacity((jpx.width as usize) * (jpx.height as usize));
            for px in jpx.data.chunks_exact(stride) {
                let y = if jpx.channels >= 3 {
                    lum([px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0]) as f64
                } else {
                    px[0] as f64 / 255.0
                };
                buf.push(apply_dec(y));
            }
            return Some(DecodedSMask {
                width: jpx.width,
                height: jpx.height,
                alpha: buf,
                matte,
            });
        }

        let raw = self.decode_image_stream(sm_stm, sm_ref).ok()?;
        let row_bytes = ((sw as usize) * bpc + 7) / 8;
        let max_val = ((1u32 << bpc) - 1).max(1) as f64;
        // Downsample oversized soft masks directly during unpacking to stay fast and bounded.
        let (out_w, out_h) = if sw > 4096 || sh > 4096 {
            let scale = 2048.0 / (sw.max(sh) as f64);
            (
                ((sw as f64 * scale).round() as u32).max(1),
                ((sh as f64 * scale).round() as u32).max(1),
            )
        } else {
            (sw, sh)
        };
        if bpc == 8 && (out_w, out_h) == (sw, sh) {
            let lut: [u8; 256] = std::array::from_fn(|v| apply_dec(v as f64 / 255.0));
            let n = (sw as usize) * (sh as usize);
            let mut buf: Vec<u8> = raw.iter().take(n).map(|&v| lut[v as usize]).collect();
            buf.resize(n, lut[0]);
            return Some(DecodedSMask { width: sw, height: sh, alpha: buf, matte });
        }
        let mut buf = Vec::with_capacity((out_w as usize) * (out_h as usize));
        for oy in 0..out_h as usize {
            let sy = ((oy as u64 * sh as u64) / out_h as u64) as usize;
            let row_start = sy * row_bytes;
            for ox in 0..out_w as usize {
                let sx = ((ox as u64 * sw as u64) / out_w as u64) as usize;
                let sample = if bpc == 8 {
                    raw.get(row_start + sx).copied().unwrap_or(0) as f64
                } else if bpc == 16 {
                    let hi = raw.get(row_start + sx * 2).copied().unwrap_or(0) as u16;
                    let lo = raw.get(row_start + sx * 2 + 1).copied().unwrap_or(0) as u16;
                    ((hi << 8) | lo) as f64
                } else {
                    let bit_pos = sx * bpc;
                    let byte = raw.get(row_start + bit_pos / 8).copied().unwrap_or(0);
                    let shift = 8 - bpc - (bit_pos % 8);
                    ((byte >> shift) & ((1u8 << bpc.min(7)) - 1)) as f64
                };
                buf.push(apply_dec(sample / max_val));
            }
        }
        Some(DecodedSMask {
            width: out_w,
            height: out_h,
            alpha: buf,
            matte,
        })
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
                    "D" => "Decode",
                    "DP" => "DecodeParms",
                    "I" => "Interpolate",
                    other => other,
                };
                if let Ok(val) = lex.parse_object(0) {
                    let norm_val = match norm_key {
                        "ColorSpace" => normalize_inline_names(val, normalize_inline_cs),
                        "Filter" => normalize_inline_names(val, normalize_inline_filter),
                        _ => val,
                    };
                    dict.insert(norm_key.to_string(), norm_val);
                }
            }
        }
        let rem = lex.remaining();
        if rem.starts_with(b"\r\n") {
            lex.pos += 2;
        } else if !rem.is_empty() && crate::lexer::is_whitespace(rem[0]) {
            lex.pos += 1;
        }
        let start = lex.pos;
        let rem = lex.remaining();
        let (inline_filters, _) = extract_filters(&dict);
        let is_dct_inline = inline_filters.iter().any(|&f| f == "DCTDecode" || f == "DCT");
        let scan_from = if is_dct_inline {
            rem.windows(2)
                .position(|w| w == [0xFF, 0xD9])
                .map(|p| p + 2)
                .unwrap_or(0)
        } else {
            0
        };
        let mut end = rem.len();
        let mut found_ei = false;
        // Find the true end of the data by understanding the filter (a fake ` EI ` may sit inside the
        // data): Flate and CCITT by decoding, unfiltered images by their exact length.
        if let Some(len) = inline_data_len(&dict, &inline_filters, rem, self.limits) {
            let mut j = len;
            while j < rem.len() && crate::lexer::is_whitespace(rem[j]) {
                j += 1;
            }
            if j + 1 < rem.len()
                && rem[j] == b'E'
                && rem[j + 1] == b'I'
                && (j + 2 == rem.len() || crate::lexer::is_whitespace(rem[j + 2]))
            {
                end = len;
                lex.pos = start + j + 2;
                found_ei = true;
            }
        }
        for i in scan_from..(if found_ei { 0 } else { rem.len().saturating_sub(2) }) {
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
            // Fallback: some encoders emit `EI` immediately after the stream bytes without preceding whitespace.
            for i in scan_from..rem.len().saturating_sub(1) {
                if rem[i] == b'E'
                    && rem[i + 1] == b'I'
                    && (i + 2 == rem.len() || crate::lexer::is_whitespace(rem[i + 2]))
                {
                    end = i;
                    lex.pos = start + i + 2;
                    found_ei = true;
                    break;
                }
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

/// Exact byte length of an inline image's data when it can be determined without searching for `EI`.
fn inline_data_len(dict: &Dict, filters: &[&str], rem: &[u8], limits: &Limits) -> Option<usize> {
    match filters.first().copied() {
        Some("FlateDecode") => flate_stream_len(rem),
        Some("CCITTFaxDecode") => {
            let mut parms = match dict.get("DecodeParms") {
                Some(PdfObject::Dict(d)) => d.clone(),
                Some(PdfObject::Array(a)) => a.first().and_then(|o| o.as_dict().cloned())?,
                _ => Dict::new(),
            };
            if !parms.contains_key("Rows") {
                let h = dict.get("Height").and_then(|o| o.as_int())?;
                parms.insert("Rows".into(), PdfObject::Int(h));
            }
            if !parms.contains_key("Columns") {
                let w = dict.get("Width").and_then(|o| o.as_int())?;
                parms.insert("Columns".into(), PdfObject::Int(w));
            }
            parms.insert("EndOfBlock".into(), PdfObject::Bool(false));
            crate::ccitt::decode_ccitt_counted(rem, Some(&parms), limits)
                .ok()
                .map(|(_, n)| n)
        }
        None => {
            let w = dict.get("Width").and_then(|o| o.as_int())?.max(0) as usize;
            let h = dict.get("Height").and_then(|o| o.as_int())?.max(0) as usize;
            let (comps, bpc) = if dict.get("ImageMask").and_then(|o| o.as_bool()) == Some(true) {
                (1usize, 1usize)
            } else {
                let bpc = dict.get("BitsPerComponent").and_then(|o| o.as_int())?.max(1) as usize;
                let comps = match dict.get("ColorSpace") {
                    Some(PdfObject::Name(n)) => match n.as_str() {
                        "DeviceGray" => 1,
                        "DeviceRGB" => 3,
                        "DeviceCMYK" => 4,
                        _ => return None,
                    },
                    Some(PdfObject::Array(a)) if a.first().and_then(|o| o.as_name()) == Some("Indexed") => 1,
                    _ => return None,
                };
                (comps, bpc)
            };
            let row = (w.checked_mul(comps)?.checked_mul(bpc)?).div_ceil(8);
            let total = row.checked_mul(h)?;
            (total <= rem.len()).then_some(total)
        }
        _ => None,
    }
}

/// Number of input bytes of the zlib stream at the start of `data` (decompressing into a sink).
fn flate_stream_len(data: &[u8]) -> Option<usize> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut d = Decompress::new(true);
    let mut sink = vec![0u8; 64 * 1024];
    loop {
        let in_pos = d.total_in() as usize;
        if in_pos > data.len() {
            return None;
        }
        let before_out = d.total_out();
        let st = d
            .decompress(&data[in_pos..], &mut sink, FlushDecompress::None)
            .ok()?;
        if st == Status::StreamEnd {
            return Some(d.total_in() as usize);
        }
        if d.total_in() as usize == in_pos && d.total_out() == before_out {
            return None;
        }
        if d.total_out() > (1u64 << 31) {
            return None;
        }
    }
}

fn extract_jp2_codestream(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 12 || &data[4..8] != b"jP  " {
        return None;
    }
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let lbox = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let tbox = &data[pos + 4..pos + 8];
        let (hdr_len, box_end) = if lbox == 0 {
            (8, data.len())
        } else if lbox == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let xlen = u64::from_be_bytes([
                data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11],
                data[pos + 12], data[pos + 13], data[pos + 14], data[pos + 15],
            ]) as usize;
            if xlen < 16 {
                break;
            }
            (16, pos.saturating_add(xlen).min(data.len()))
        } else {
            if lbox < 8 {
                break;
            }
            (8, pos.saturating_add(lbox).min(data.len()))
        };
        if tbox == b"jp2c" && pos + hdr_len < box_end {
            return Some(&data[pos + hdr_len..box_end]);
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    None
}

fn jpx_to_rgba(
    j: &crate::filter::DecodedJpx,
    bpc: usize,
    pdf_cs: Option<&ColorSpace>,
    decode: Option<&[f64]>,
) -> Vec<u8> {
    let stride = (j.channels as usize) + usize::from(j.has_alpha);
    if stride == 0 {
        return Vec::new();
    }
    let apply_dec = |raw: u8, ch: usize| -> f64 {
        let t = raw as f64 / 255.0;
        if let Some(d) = decode {
            if ch * 2 + 1 < d.len() {
                return d[ch * 2] + t * (d[ch * 2 + 1] - d[ch * 2]);
            }
        }
        t
    };
    let is_indexed = matches!(pdf_cs, Some(ColorSpace::Indexed { .. }));
    let lut_1ch: Option<[[u8; 3]; 256]> = if j.channels == 1 {
        if let Some(cs) = pdf_cs {
            if !matches!(cs, ColorSpace::DeviceGray | ColorSpace::Indexed { .. }) {
                let mut lut = [[0u8; 3]; 256];
                for v in 0..256usize {
                    let t = apply_dec(v as u8, 0);
                    let rgb = cs.to_rgb(&[t]);
                    lut[v] = [
                        (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                    ];
                }
                Some(lut)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    let custom_3ch = j.channels == 3
        && pdf_cs.is_some_and(|cs| {
            cs.n_components() == 3 && !matches!(cs, ColorSpace::DeviceRGB)
        });

    let w = j.width as usize;
    let data = &j.data[..];
    par_fill_rgba(data.len() / stride, w, |px0, dst| {
        const CACHE_BITS: u32 = 12;
        let mut cmyk_cache = if j.channels == 4 {
            vec![(0u64, [0u8; 3]); 1 << CACHE_BITS]
        } else {
            Vec::new()
        };
        let src = data[px0 * stride..].chunks_exact(stride);
        for (o, px) in dst.chunks_exact_mut(4).zip(src) {
            let a = if j.has_alpha {
                px[j.channels as usize]
            } else {
                255
            };
            if is_indexed && j.channels == 1 {
                if let Some(cs) = pdf_cs {
                    let idx = if bpc > 0 && bpc < 8 {
                        let max_idx = ((1u32 << bpc) - 1) as f64;
                        (px[0] as f64 * max_idx / 255.0).round()
                    } else {
                        px[0] as f64
                    };
                    let rgb = cs.to_rgb(&[idx]);
                    o.copy_from_slice(&[
                        (rgb[0] * 255.0 + 0.5) as u8,
                        (rgb[1] * 255.0 + 0.5) as u8,
                        (rgb[2] * 255.0 + 0.5) as u8,
                        a,
                    ]);
                    continue;
                }
            }
            if let Some(ref lut) = lut_1ch {
                let rgb = lut[px[0] as usize];
                o.copy_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
                continue;
            }
            match j.channels {
                1 => {
                    let v = (apply_dec(px[0], 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    o.copy_from_slice(&[v, v, v, a]);
                }
                3 => {
                    if custom_3ch {
                        if let Some(cs) = pdf_cs {
                            let c0 = apply_dec(px[0], 0);
                            let c1 = apply_dec(px[1], 1);
                            let c2 = apply_dec(px[2], 2);
                            let rgb = cs.to_rgb(&[c0, c1, c2]);
                            o.copy_from_slice(&[
                                (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                                (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                                (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                                a,
                            ]);
                            continue;
                        }
                    }
                    o.copy_from_slice(&[
                        (apply_dec(px[0], 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        (apply_dec(px[1], 1).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        (apply_dec(px[2], 2).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        a,
                    ]);
                }
                4 => {
                    let key = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    let slot = (key.wrapping_mul(0x9E37_79B1) >> (32 - CACHE_BITS)) as usize;
                    let rgb = if cmyk_cache[slot].0 == key as u64 + 1 {
                        cmyk_cache[slot].1
                    } else {
                        let rgb = crate::color::cmyk_to_rgb(
                            apply_dec(px[0], 0),
                            apply_dec(px[1], 1),
                            apply_dec(px[2], 2),
                            apply_dec(px[3], 3),
                        );
                        let rgb = [
                            (rgb[0] * 255.0 + 0.5) as u8,
                            (rgb[1] * 255.0 + 0.5) as u8,
                            (rgb[2] * 255.0 + 0.5) as u8,
                        ];
                        cmyk_cache[slot] = (key as u64 + 1, rgb);
                        rgb
                    };
                    o.copy_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
                }
                _ => {
                    let v = (apply_dec(px[0], 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    o.copy_from_slice(&[v, v, v, a]);
                }
            }
        }
    })
}

fn jpeg_to_rgba(
    j: &crate::filter::DecodedJpeg,
    pdf_cs: Option<&ColorSpace>,
    decode: Option<&[f64]>,
    color_key_mask: Option<&[f64]>,
    smask_matte: Option<(&[f64], u32, u32, &[u8])>,
) -> Vec<u8> {
    let w = j.width as usize;
    let h = j.height as usize;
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
    let sample_matte_alpha = |px_idx: usize| -> Option<(&[f64], f64)> {
        let (matte, sm_w, sm_h, sm_alpha) = smask_matte?;
        if sm_w == 0 || sm_h == 0 || w == 0 || h == 0 {
            return None;
        }
        let x = px_idx % w;
        let y = px_idx / w;
        let sx = (x * sm_w as usize) / w;
        let sy = (y * sm_h as usize) / h;
        let a = sm_alpha.get(sy * sm_w as usize + sx).copied().unwrap_or(255) as f64 / 255.0;
        Some((matte, a))
    };
    let unmatte = |val: f64, ch: usize, ma: Option<(&[f64], f64)>| -> f64 {
        if let Some((matte, a)) = ma {
            if a > 1e-6 && ch < matte.len() {
                return (matte[ch] + (val - matte[ch]) / a).clamp(0.0, 1.0);
            }
        }
        val.clamp(0.0, 1.0)
    };

    match j.channels {
        1 => {
            let custom_cs = pdf_cs.filter(|cs| {
                cs.n_components() == 1 && !matches!(cs, ColorSpace::DeviceGray)
            });
            let is_indexed = matches!(custom_cs, Some(ColorSpace::Indexed { .. }));
            let lut_1ch: Option<[[u8; 3]; 256]> = if smask_matte.is_none() {
                custom_cs.map(|cs| {
                    let mut lut = [[0u8; 3]; 256];
                    for v in 0..256usize {
                        let sample = if is_indexed && decode.is_none() {
                            v as f64
                        } else {
                            apply_dec(v as u8, 0)
                        };
                        let rgb = cs.to_rgb(&[sample]);
                        lut[v] = [
                            (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                        ];
                    }
                    lut
                })
            } else {
                None
            };
            // Without /Matte a plain gray sample maps byte-to-byte.
            let gray_lut: Option<[u8; 256]> = (smask_matte.is_none() && custom_cs.is_none())
                .then(|| std::array::from_fn(|v| (apply_dec(v as u8, 0).clamp(0.0, 1.0) * 255.0 + 0.5) as u8));
            let data = &j.data[..];
            par_fill_rgba(data.len(), w, |px0, dst| {
                for (i, (o, &g)) in dst.chunks_exact_mut(4).zip(&data[px0..]).enumerate() {
                    let idx = px0 + i;
                    if let Some(mk) = color_key_mask {
                        if mk.len() >= 2 && (g as f64) >= mk[0] && (g as f64) <= mk[1] {
                            o.copy_from_slice(&[0, 0, 0, 0]);
                            continue;
                        }
                    }
                    if let Some(ref lut) = lut_1ch {
                        let rgb = lut[g as usize];
                        o.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                        continue;
                    }
                    if let Some(ref lut) = gray_lut {
                        let v = lut[g as usize];
                        o.copy_from_slice(&[v, v, v, 255]);
                        continue;
                    }
                    let ma = sample_matte_alpha(idx);
                    if let Some(cs) = custom_cs {
                        let sample = if is_indexed && decode.is_none() {
                            g as f64
                        } else {
                            unmatte(apply_dec(g, 0), 0, ma)
                        };
                        let rgb = cs.to_rgb(&[sample]);
                        o.copy_from_slice(&[
                            (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            255,
                        ]);
                    } else {
                        let v = (unmatte(apply_dec(g, 0), 0, ma) * 255.0 + 0.5) as u8;
                        o.copy_from_slice(&[v, v, v, 255]);
                    }
                }
            })
        }
        3 => {
            let custom_cs = pdf_cs.filter(|cs| {
                cs.n_components() == 3 && !matches!(cs, ColorSpace::DeviceRGB)
            });
            // Without /Matte the result depends only on the source bytes, so runs of identical
            // pixels can reuse the previous conversion.
            let cacheable = smask_matte.is_none() && custom_cs.is_some();
            // Without /Matte or a custom space each channel maps byte-to-byte.
            let plain_lut: Option<[[u8; 256]; 3]> = (smask_matte.is_none() && custom_cs.is_none())
                .then(|| {
                    std::array::from_fn(|ch| {
                        std::array::from_fn(|v| (apply_dec(v as u8, ch).clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
                    })
                });
            let data = &j.data[..];
            par_fill_rgba(data.len() / 3, w, |px0, dst| {
                let mut last: Option<([u8; 3], [u8; 4])> = None;
                let src = data[px0 * 3..].chunks_exact(3);
                for (i, (o, c)) in dst.chunks_exact_mut(4).zip(src).enumerate() {
                    let idx = px0 + i;
                    if let Some(mk) = color_key_mask {
                        if mk.len() >= 6
                            && (c[0] as f64) >= mk[0]
                            && (c[0] as f64) <= mk[1]
                            && (c[1] as f64) >= mk[2]
                            && (c[1] as f64) <= mk[3]
                            && (c[2] as f64) >= mk[4]
                            && (c[2] as f64) <= mk[5]
                        {
                            o.copy_from_slice(&[0, 0, 0, 0]);
                            continue;
                        }
                    }
                    if let Some(ref lut) = plain_lut {
                        o.copy_from_slice(&[
                            lut[0][c[0] as usize],
                            lut[1][c[1] as usize],
                            lut[2][c[2] as usize],
                            255,
                        ]);
                        continue;
                    }
                    let key = [c[0], c[1], c[2]];
                    if let Some((k, px)) = last {
                        if k == key {
                            o.copy_from_slice(&px);
                            continue;
                        }
                    }
                    let ma = sample_matte_alpha(idx);
                    let v0 = unmatte(apply_dec(c[0], 0), 0, ma);
                    let v1 = unmatte(apply_dec(c[1], 1), 1, ma);
                    let v2 = unmatte(apply_dec(c[2], 2), 2, ma);
                    let px = if let Some(cs) = custom_cs {
                        let rgb = cs.to_rgb(&[v0, v1, v2]);
                        [
                            (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                            255,
                        ]
                    } else {
                        [
                            (v0 * 255.0 + 0.5) as u8,
                            (v1 * 255.0 + 0.5) as u8,
                            (v2 * 255.0 + 0.5) as u8,
                            255,
                        ]
                    };
                    if cacheable {
                        last = Some((key, px));
                    }
                    o.copy_from_slice(&px);
                }
            })
        }
        4 => {
            let cacheable = smask_matte.is_none();
            let byte_lut = cacheable.then(|| crate::color::CmykByteLut::new(apply_dec));
            let data = &j.data[..];
            par_fill_rgba(data.len() / 4, w, |px0, dst| {
                // Direct-mapped cache of converted colors, keyed by the raw CMYK bytes. Slot
                // values hold `key + 1` so that zero marks an empty slot.
                const CACHE_BITS: u32 = 12;
                let mut cache = vec![(0u64, [0u8; 4]); if byte_lut.is_some() { 0 } else { 1 << CACHE_BITS }];
                let src = data[px0 * 4..].chunks_exact(4);
                for (i, (o, c)) in dst.chunks_exact_mut(4).zip(src).enumerate() {
                    let idx = px0 + i;
                    // Note: `jpeg-decoder` already returns Adobe-inverted CMYK bytes (255 - ink) for YCCK.
                    let raw = [255 - c[0], 255 - c[1], 255 - c[2], 255 - c[3]];
                    if let Some(mk) = color_key_mask {
                        if mk.len() >= 8
                            && (raw[0] as f64) >= mk[0]
                            && (raw[0] as f64) <= mk[1]
                            && (raw[1] as f64) >= mk[2]
                            && (raw[1] as f64) <= mk[3]
                            && (raw[2] as f64) >= mk[4]
                            && (raw[2] as f64) <= mk[5]
                            && (raw[3] as f64) >= mk[6]
                            && (raw[3] as f64) <= mk[7]
                        {
                            o.copy_from_slice(&[0, 0, 0, 0]);
                            continue;
                        }
                    }
                    if let Some(ref lut) = byte_lut {
                        let [r, g, b] = lut.eval(raw);
                        o.copy_from_slice(&[r, g, b, 255]);
                        continue;
                    }
                    let key = u32::from_le_bytes(raw);
                    let slot = (key.wrapping_mul(0x9E37_79B1) >> (32 - CACHE_BITS)) as usize;
                    if cacheable && cache[slot].0 == key as u64 + 1 {
                        o.copy_from_slice(&cache[slot].1);
                        continue;
                    }
                    let ma = sample_matte_alpha(idx);
                    let (c0, m0, y0, k0) = (
                        unmatte(apply_dec(raw[0], 0), 0, ma),
                        unmatte(apply_dec(raw[1], 1), 1, ma),
                        unmatte(apply_dec(raw[2], 2), 2, ma),
                        unmatte(apply_dec(raw[3], 3), 3, ma),
                    );
                    let rgb = crate::color::cmyk_to_rgb(c0, m0, y0, k0);
                    let px = [
                        (rgb[0] * 255.0 + 0.5) as u8,
                        (rgb[1] * 255.0 + 0.5) as u8,
                        (rgb[2] * 255.0 + 0.5) as u8,
                        255,
                    ];
                    if cacheable {
                        cache[slot] = (key as u64 + 1, px);
                    }
                    o.copy_from_slice(&px);
                }
            })
        }
        _ => Vec::new(),
    }
}

/// Size to keep an image at, `margin` times its device size per axis, when that at least
/// halves its pixel count.
fn reduced_image_size(w: u32, h: u32, ctm: [f64; 6], margin: f64) -> Option<(u32, u32)> {
    let (tw, th) = image_target_size(w, h, ctm, margin)?;
    ((tw as u64) * (th as u64) * 2 <= (w as u64) * (h as u64)).then_some((tw, th))
}

/// Area-averaged coverage (0-255) of a packed 1-bit image mask at `tw`x`th`: a sample paints when
/// it is 0 (1 with an inverted /Decode); missing data paints nothing.
fn downsample_mask_bits(packed: &[u8], w: u32, h: u32, invert: bool, tw: u32, th: u32) -> Vec<u8> {
    use rayon::prelude::*;
    let (w, h, tw, th) = (w as usize, h as usize, tw as usize, th as usize);
    let row_bytes = w.div_ceil(8);
    let tx_of: Vec<u32> = (0..w).map(|x| (x * tw / w) as u32).collect();
    let mut cnt_x = vec![0u32; tw];
    for &t in &tx_of {
        cnt_x[t as usize] += 1;
    }
    // Per packed byte: the target column when all its valid bits fall in one, and those bits.
    let byte_info: Vec<(u32, u8, bool)> = (0..row_bytes)
        .map(|b| {
            let x0 = b * 8;
            let x1 = (x0 + 8).min(w);
            let valid = (0xFFu16 << (8 - (x1 - x0))) as u8;
            (tx_of[x0], valid, tx_of[x0] == tx_of[x1 - 1])
        })
        .collect();
    let mut out = vec![0u8; tw * th];
    out.par_chunks_mut(tw).enumerate().for_each(|(ty, row_out)| {
        let y0 = (ty * h).div_ceil(th);
        let y1 = ((ty + 1) * h).div_ceil(th).min(h);
        if y1 <= y0 {
            return;
        }
        let mut acc = vec![0u32; tw];
        for y in y0..y1 {
            let base = y * row_bytes;
            let row = packed.get(base..(base + row_bytes).min(packed.len())).unwrap_or(&[]);
            for (b, &(tx, valid, single)) in byte_info.iter().enumerate() {
                let Some(&byte) = row.get(b) else { break };
                let paint = (if invert { byte } else { !byte }) & valid;
                if paint == 0 {
                    continue;
                }
                if single {
                    acc[tx as usize] += paint.count_ones();
                } else {
                    for bit in 0..8 {
                        if paint & (0x80 >> bit) != 0 {
                            acc[tx_of[b * 8 + bit] as usize] += 1;
                        }
                    }
                }
            }
        }
        let rows = (y1 - y0) as u64;
        for (tx, o) in row_out.iter_mut().enumerate() {
            let total = rows * cnt_x[tx] as u64;
            if total > 0 {
                *o = ((acc[tx] as u64 * 255 + total / 2) / total) as u8;
            }
        }
    });
    out
}

/// `margin` times the device size of the image on each axis, clamped to its source size.
fn image_target_size(w: u32, h: u32, ctm: [f64; 6], margin: f64) -> Option<(u32, u32)> {
    let axis = |a: f64, b: f64, full: u32| {
        let px = a.hypot(b);
        px.is_finite().then(|| ((margin * px).ceil().max(1.0) as u64).min(full as u64) as u32)
    };
    let tw = axis(ctm[0], ctm[1], w)?;
    let th = axis(ctm[2], ctm[3], h)?;
    Some((tw, th))
}

/// Area-averaging resample of straight-alpha RGBA to a smaller size, weighting color by alpha
/// as `Pixmap::draw_image_with_mask` does when it downsamples.
fn downsample_rgba_area(sw: u32, sh: u32, src: &[u8], dw: u32, dh: u32) -> Vec<u8> {
    use rayon::prelude::*;
    // Per output index: first source index and the coverage weight of each source pixel.
    fn spans(src: usize, dst: usize) -> Vec<(usize, Vec<f32>)> {
        let ratio = src as f64 / dst as f64;
        (0..dst)
            .map(|i| {
                let lo = i as f64 * ratio;
                let hi = ((i + 1) as f64 * ratio).min(src as f64);
                let s0 = (lo.floor() as usize).min(src - 1);
                let s1 = (hi.ceil() as usize).clamp(s0 + 1, src);
                let wts = (s0..s1)
                    .map(|s| (((s + 1) as f64).min(hi) - (s as f64).max(lo)).max(0.0) as f32)
                    .collect();
                (s0, wts)
            })
            .collect()
    }
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let xs = spans(sw, dw);
    let ys = spans(sh, dh);
    let mut out = vec![0u8; dw * dh * 4];
    out.par_chunks_mut(dw * 4).zip(ys.par_iter()).for_each(|(row, (y0, wys))| {
        let mut acc = vec![[0.0f32; 5]; dw];
        for (k, &wy) in wys.iter().enumerate() {
            let src_row = &src[(y0 + k) * sw * 4..(y0 + k + 1) * sw * 4];
            for (a, (x0, wxs)) in acc.iter_mut().zip(&xs) {
                for (j, &wx) in wxs.iter().enumerate() {
                    let p = &src_row[(x0 + j) * 4..(x0 + j) * 4 + 4];
                    let wt = wx * wy;
                    let wa = wt * p[3] as f32;
                    a[0] += p[0] as f32 * wa;
                    a[1] += p[1] as f32 * wa;
                    a[2] += p[2] as f32 * wa;
                    a[3] += wa;
                    a[4] += wt;
                }
            }
        }
        for (o, a) in row.chunks_exact_mut(4).zip(&acc) {
            if a[3] > 0.0 && a[4] > 0.0 {
                o[0] = (a[0] / a[3] + 0.5).min(255.0) as u8;
                o[1] = (a[1] / a[3] + 0.5).min(255.0) as u8;
                o[2] = (a[2] / a[3] + 0.5).min(255.0) as u8;
                o[3] = (a[3] / a[4] + 0.5).min(255.0) as u8;
            }
        }
    });
    out
}

/// Converts `n_px` pixels into a new RGBA buffer in parallel bands of whole rows.
/// `f(first_px, dst)` fills `dst`, whose first pixel has index `first_px`.
fn par_fill_rgba<F: Fn(usize, &mut [u8]) + Sync>(n_px: usize, row_px: usize, f: F) -> Vec<u8> {
    use rayon::prelude::*;
    let row_px = row_px.max(1);
    let band_px = (16_384 / row_px).max(1) * row_px;
    let mut out = vec![0u8; n_px * 4];
    out.par_chunks_mut(band_px * 4)
        .enumerate()
        .for_each(|(i, dst)| f(i * band_px, dst));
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
    smask_matte: Option<(&[f64], u32, u32, &[u8])>,
) -> Vec<u8> {
    let n = (w as usize) * (h as usize);
    // Fast path for 1-bit DeviceGray (e.g. 2848x4047 CCITT scans in `internet` ampliar):
    if !is_mask
        && bpc == 1
        && matches!(cs, ColorSpace::DeviceGray)
        && color_key_mask.is_none()
        && smask_matte.is_none()
    {
        use rayon::prelude::*;
        let (d0, d1) = decode
            .filter(|d| d.len() >= 2)
            .map(|d| (d[0], d[1]))
            .unwrap_or((0.0, 1.0));
        let v0 = (d0.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let v1 = (d1.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let c0 = [v0, v0, v0, 255u8];
        let c1 = [v1, v1, v1, 255u8];
        let w_u = w as usize;
        let row_bytes = (w_u + 7) / 8;
        let mut out = vec![0u8; n * 4];
        out.par_chunks_mut(w_u * 4)
            .enumerate()
            .for_each(|(y, dst_row)| {
                let row_start = y * row_bytes;
                let full_bytes = w_u / 8;
                for bx in 0..full_bytes {
                    let byte = pixels.get(row_start + bx).copied().unwrap_or(0);
                    let base = bx * 32;
                    for bit in 0..8 {
                        let px = if (byte >> (7 - bit)) & 1 != 0 { c1 } else { c0 };
                        dst_row[base + bit * 4..base + bit * 4 + 4].copy_from_slice(&px);
                    }
                }
                let rem_start = full_bytes * 8;
                if rem_start < w_u {
                    let byte = pixels.get(row_start + full_bytes).copied().unwrap_or(0);
                    for x in rem_start..w_u {
                        let bit = x - rem_start;
                        let px = if (byte >> (7 - bit)) & 1 != 0 { c1 } else { c0 };
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&px);
                    }
                }
            });
        return out;
    }
    // Fast path for 8-bit DeviceRGB without decode/mask/matte:
    if !is_mask
        && bpc == 8
        && matches!(cs, ColorSpace::DeviceRGB)
        && decode.is_none()
        && color_key_mask.is_none()
        && smask_matte.is_none()
        && pixels.len() >= n * 3
    {
        return par_fill_rgba(n, w as usize, |px0, dst| {
            for (d, s) in dst.chunks_exact_mut(4).zip(pixels[px0 * 3..].chunks_exact(3)) {
                d.copy_from_slice(&[s[0], s[1], s[2], 255]);
            }
        });
    }
    // 8-bit DeviceGray or DeviceRGB premultiplied by a soft mask's /Matte: the generic path's
    // arithmetic without its per-sample dispatch.
    if let Some((matte, sm_w, sm_h, sm_alpha)) = smask_matte {
        let nc = match cs {
            ColorSpace::DeviceGray => 1,
            ColorSpace::DeviceRGB => 3,
            _ => 0,
        };
        if nc > 0 && !is_mask && bpc == 8 && decode.is_none() && color_key_mask.is_none() && sm_w > 0 && sm_h > 0 {
            let w_u = w as usize;
            let h_u = h as usize;
            let nm = nc.min(matte.len());
            return par_fill_rgba(n, w_u, |px0, dst| {
                let mut c = [0.0f64; 3];
                for (i, o) in dst.chunks_exact_mut(4).enumerate() {
                    let x = (px0 + i) % w_u;
                    let y = (px0 + i) / w_u;
                    let base = (px0 + i) * nc;
                    for j in 0..nc {
                        c[j] = pixels.get(base + j).copied().unwrap_or(0) as f64 / 255.0;
                    }
                    let sx = (x * sm_w as usize) / w_u;
                    let sy = (y * sm_h as usize) / h_u;
                    let a = sm_alpha.get(sy * sm_w as usize + sx).copied().unwrap_or(255) as f64 / 255.0;
                    if a > 1e-6 {
                        for j in 0..nm {
                            c[j] = (matte[j] + (c[j] - matte[j]) / a).clamp(0.0, 1.0);
                        }
                    }
                    let q = |v: f64| (v.clamp(0.0, 1.0) as f32 * 255.0 + 0.5) as u8;
                    if nc == 1 {
                        let g = q(c[0]);
                        o.copy_from_slice(&[g, g, g, 255]);
                    } else {
                        o.copy_from_slice(&[q(c[0]), q(c[1]), q(c[2]), 255]);
                    }
                }
            });
        }
    }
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
    // Single-component images of at most 8 bits have at most 256 distinct samples: convert each
    // once through the generic path and map every pixel through that table.
    if nc == 1 && matches!(bpc, 1 | 2 | 4 | 8) && smask_matte.is_none() && n > 4096 {
        let levels = 1usize << bpc;
        let mut packed = vec![0u8; (levels * bpc + 7) / 8];
        for v in 0..levels {
            let bit = v * bpc;
            packed[bit / 8] |= (v as u8) << (8 - bpc - bit % 8);
        }
        let lut = decode_raw_image_to_rgba(
            levels as u32, 1, bpc, false, fill_rgb, cs, &packed, decode, color_key_mask, None,
        );
        if lut.len() == levels * 4 {
            let w_u = w as usize;
            let row_bytes = (w_u * bpc + 7) / 8;
            let mask = ((1u16 << bpc) - 1) as u8;
            return par_fill_rgba(n, w_u, |px0, dst| {
                for (i, o) in dst.chunks_exact_mut(4).enumerate() {
                    let x = (px0 + i) % w_u;
                    let y = (px0 + i) / w_u;
                    let bit = x * bpc;
                    let byte = pixels.get(y * row_bytes + bit / 8).copied().unwrap_or(0);
                    let v = ((byte >> (8 - bpc - bit % 8)) & mask) as usize;
                    o.copy_from_slice(&lut[v * 4..v * 4 + 4]);
                }
            });
        }
    }
    let max_val = ((1u32 << bpc.min(16)) - 1).max(1) as f64;
    let is_indexed = matches!(cs, ColorSpace::Indexed { .. });
    let w_u = w as usize;
    let row_bytes = (w_u * nc * bpc + 7) / 8;
    // Without /Matte a pixel's output depends only on its raw samples, so runs of identical
    // samples reuse the previous conversion.
    let cacheable = smask_matte.is_none();
    par_fill_rgba(n, w_u, |px0, dst| {
        let mut comps = vec![0.0f64; nc];
        let mut raw_samples = vec![0.0f64; nc];
        let mut prev_raw = vec![f64::NAN; nc];
        let mut prev_px: Option<[u8; 4]> = None;
        for (i, o) in dst.chunks_exact_mut(4).enumerate() {
            let x = (px0 + i) % w_u;
            let y = (px0 + i) / w_u;
            let row_start = y * row_bytes;
            for j in 0..nc {
                raw_samples[j] = if bpc == 8 {
                    pixels.get(row_start + x * nc + j).copied().unwrap_or(0) as f64
                } else if bpc == 16 {
                    let base = row_start + (x * nc + j) * 2;
                    let hi = pixels.get(base).copied().unwrap_or(0) as u16;
                    let lo = pixels.get(base + 1).copied().unwrap_or(0) as u16;
                    ((hi << 8) | lo) as f64
                } else {
                    let bit_pos = (x * nc + j) * bpc;
                    let byte = pixels.get(row_start + bit_pos / 8).copied().unwrap_or(0);
                    let shift = 8 - bpc - (bit_pos % 8);
                    ((byte >> shift) & ((1u8 << bpc.min(7)) - 1)) as f64
                };
            }
            if let Some(px) = prev_px {
                if raw_samples == prev_raw {
                    o.copy_from_slice(&px);
                    continue;
                }
            }
            for j in 0..nc {
                let raw = raw_samples[j];
                comps[j] = if let Some(d) = decode {
                    if j * 2 + 1 < d.len() {
                        let dmin = d[j * 2];
                        let dmax = d[j * 2 + 1];
                        dmin + (raw / max_val) * (dmax - dmin)
                    } else if is_indexed {
                        raw
                    } else {
                        let (lo, hi) = cs.component_range(j);
                        lo + (raw / max_val) * (hi - lo)
                    }
                } else if is_indexed {
                    raw
                } else {
                    let (lo, hi) = cs.component_range(j);
                    lo + (raw / max_val) * (hi - lo)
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

            let px = if masked {
                [0, 0, 0, 0]
            } else {
                // ISO 32000 §11.6.5.3: un-premultiply /Matte in the parent image's color space
                // before converting to RGB: c = m + (c' - m) / alpha.
                if let Some((matte, sm_w, sm_h, sm_alpha)) = smask_matte {
                    if !is_indexed && sm_w > 0 && sm_h > 0 && w > 0 && h > 0 {
                        let sx = (x * sm_w as usize) / w_u;
                        let sy = (y * sm_h as usize) / (h as usize);
                        let a = sm_alpha
                            .get(sy * sm_w as usize + sx)
                            .copied()
                            .unwrap_or(255) as f64
                            / 255.0;
                        if a > 1e-6 {
                            for j in 0..nc.min(matte.len()) {
                                let (lo, hi) = cs.component_range(j);
                                comps[j] = (matte[j] + (comps[j] - matte[j]) / a).clamp(lo, hi);
                            }
                        }
                    }
                }
                let rgb = cs.to_rgb(&comps);
                [
                    (rgb[0] * 255.0 + 0.5) as u8,
                    (rgb[1] * 255.0 + 0.5) as u8,
                    (rgb[2] * 255.0 + 0.5) as u8,
                    255,
                ]
            };
            if cacheable {
                prev_raw.copy_from_slice(&raw_samples);
                prev_px = Some(px);
            }
            o.copy_from_slice(&px);
        }
    })
}

/// Detect if `path` transformed by `ctm` is a single axis-aligned device-space rectangle.
/// Returns `Some([min_x, min_y, max_x, max_y])` in device pixels.
fn path_as_axis_rect_transformed(path: &Path, ctm: [f64; 6]) -> Option<[f64; 4]> {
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
    let count = if n == 5 {
        if (dp[4].0 - dp[0].0).abs() > 1e-4 || (dp[4].1 - dp[0].1).abs() > 1e-4 {
            return None;
        }
        4
    } else {
        4
    };
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in &dp[..count] {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return None;
    }
    // Every consecutive edge must be strictly horizontal or vertical, and all 4 vertices
    // must lie on the bounding box corners (forming a non-degenerate rectangle).
    for i in 0..count {
        let a = dp[i];
        let b = dp[(i + 1) % count];
        let dx = (b.0 - a.0).abs();
        let dy = (b.1 - a.1).abs();
        if dx > 1e-4 && dy > 1e-4 {
            return None;
        }
        let on_x = (a.0 - min_x).abs() <= 1e-4 || (a.0 - max_x).abs() <= 1e-4;
        let on_y = (a.1 - min_y).abs() <= 1e-4 || (a.1 - max_y).abs() <= 1e-4;
        if !(on_x && on_y) {
            return None;
        }
    }
    // Check signed area != 0 (rules out bowtie/collapsed 2-point figures).
    let mut area2 = 0.0;
    for i in 0..count {
        let a = dp[i];
        let b = dp[(i + 1) % count];
        area2 += a.0 * b.1 - b.0 * a.1;
    }
    let rect_area = (max_x - min_x) * (max_y - min_y);
    if rect_area <= 0.0 || (area2.abs() * 0.5 - rect_area).abs() > rect_area * 1e-3 + 1e-3 {
        return None;
    }
    Some([min_x, min_y, max_x, max_y])
}

#[inline]
/// Cheap pre-pass over a content stream returning, for each `/Name Do`, the XObject name and
/// the CTM it is painted with (tracking only `q`, `Q` and `cm`). Stops at the first inline image
/// or after `max` draws; strings, arrays and dictionaries are skipped.
fn scan_xobject_draws(data: &[u8], ctm: [f64; 6], max: usize) -> Vec<(String, [f64; 6])> {
    let mut out = Vec::new();
    let mut stack: Vec<[f64; 6]> = Vec::new();
    let mut ctm = ctm;
    let mut nums: Vec<f64> = Vec::with_capacity(8);
    let mut name: Option<&[u8]> = None;
    let mut i = 0;
    let n = data.len();
    while i < n && out.len() < max {
        let b = data[i];
        if is_whitespace(b) {
            i += 1;
            continue;
        }
        match b {
            b'%' => {
                while i < n && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let mut depth = 0usize;
                while i < n {
                    match data[i] {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
                nums.clear();
                name = None;
            }
            b'<' if data.get(i + 1) != Some(&b'<') => {
                while i < n && data[i] != b'>' {
                    i += 1;
                }
                i += 1;
                nums.clear();
                name = None;
            }
            b'<' | b'>' | b'[' | b']' | b'{' | b'}' => {
                i += 1;
                nums.clear();
                name = None;
            }
            b'/' => {
                let st = i + 1;
                i = st;
                while i < n && !is_ws_or_delim(data[i]) {
                    i += 1;
                }
                nums.clear();
                name = Some(&data[st..i]);
            }
            _ => {
                let st = i;
                while i < n && !is_ws_or_delim(data[i]) {
                    i += 1;
                }
                if i == st {
                    i += 1;
                    continue;
                }
                let tok = &data[st..i];
                if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.') {
                    match crate::lexer::parse_pdf_number(tok) {
                        Some(v) => nums.push(v),
                        None => nums.clear(),
                    }
                    name = None;
                    continue;
                }
                match tok {
                    b"q" => stack.push(ctm),
                    b"Q" => {
                        if let Some(prev) = stack.pop() {
                            ctm = prev;
                        }
                    }
                    b"cm" if nums.len() >= 6 => {
                        let k = nums.len() - 6;
                        let m = [nums[k], nums[k + 1], nums[k + 2], nums[k + 3], nums[k + 4], nums[k + 5]];
                        if m.iter().all(|v| v.is_finite()) {
                            ctm = mat_mul(m, ctm);
                        }
                    }
                    b"Do" => {
                        if let Some(nm) = name.filter(|nm| !nm.contains(&b'#')) {
                            if let Ok(nm) = std::str::from_utf8(nm) {
                                out.push((nm.to_string(), ctm));
                            }
                        }
                    }
                    b"BI" => break,
                    _ => {}
                }
                nums.clear();
                name = None;
            }
        }
    }
    out
}

fn num(args: &[PdfObject], idx: usize) -> f64 {
    args.get(idx).and_then(|o| o.as_f64()).unwrap_or(0.0)
}

fn decode_prefix_filters(raw: &[u8], dict: &Dict, stop_at: &[&str], limits: &Limits) -> Vec<u8> {
    let (filters, _) = extract_filters(dict);
    if filters.len() <= 1 || stop_at.contains(&filters[0]) {
        return raw.to_vec();
    }
    let prefix_len = filters
        .iter()
        .take_while(|f| !stop_at.contains(f))
        .count();
    if prefix_len == 0 {
        return raw.to_vec();
    }
    let mut pre_dict = Dict::new();
    let pre_filters: Vec<PdfObject> = filters[..prefix_len]
        .iter()
        .map(|f| PdfObject::Name((*f).to_string()))
        .collect();
    pre_dict.insert("Filter".to_string(), PdfObject::Array(pre_filters));
    if let Some(PdfObject::Array(dp_arr)) = dict.get("DecodeParms") {
        let take = prefix_len.min(dp_arr.len());
        pre_dict.insert(
            "DecodeParms".to_string(),
            PdfObject::Array(dp_arr[..take].to_vec()),
        );
    } else if let Some(dp) = dict.get("DecodeParms") {
        pre_dict.insert("DecodeParms".to_string(), dp.clone());
    }
    crate::filter::decode_stream_bytes(raw, &pre_dict, limits).unwrap_or_else(|_| raw.to_vec())
}

fn extract_color_transform(
    _dict: &Dict,
    filters: &[&str],
    parms: &[Option<&Dict>],
) -> Option<i64> {
    // ISO 32000-1 Table 15: /ColorTransform is strictly a DCTDecode /DecodeParms key;
    // top-level /ColorTransform on an Image XObject dict is non-standard and ignored by viewers.
    parms
        .iter()
        .zip(filters.iter())
        .find(|(_, f)| **f == "DCTDecode" || **f == "DCT")
        .and_then(|(p, _)| *p)
        .and_then(|d| d.get("ColorTransform"))
        .and_then(|o| o.as_int())
}

fn normalize_inline_cs(n: &str) -> String {
    match n {
        "G" => "DeviceGray",
        "RGB" => "DeviceRGB",
        "CMYK" => "DeviceCMYK",
        "I" => "Indexed",
        other => other,
    }
    .to_string()
}

fn normalize_inline_filter(n: &str) -> String {
    match n {
        "Fl" => "FlateDecode",
        "AHx" => "ASCIIHexDecode",
        "A85" => "ASCII85Decode",
        "RL" => "RunLengthDecode",
        "DCT" => "DCTDecode",
        "CCF" => "CCITTFaxDecode",
        "LZW" => "LZWDecode",
        other => other,
    }
    .to_string()
}

fn normalize_inline_names(val: PdfObject, map_fn: fn(&str) -> String) -> PdfObject {
    match val {
        PdfObject::Name(n) => PdfObject::Name(map_fn(&n)),
        PdfObject::Array(arr) => PdfObject::Array(
            arr.into_iter()
                .map(|item| match item {
                    PdfObject::Name(n) => PdfObject::Name(map_fn(&n)),
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod image_reduction_tests {
    use super::*;

    #[test]
    fn downsample_rgba_area_weights_coverage_and_alpha() {
        // 3x1 -> 2x1: output pixels cover source [0, 1.5) and [1.5, 3).
        let src = [
            200, 0, 0, 255, //
            0, 0, 0, 0, // transparent: must not darken the colour
            0, 100, 0, 255,
        ];
        let out = downsample_rgba_area(3, 1, &src, 2, 1);
        assert_eq!(&out[0..4], &[200, 0, 0, 170]);
        assert_eq!(&out[4..8], &[0, 100, 0, 170]);
    }

    #[test]
    fn text_object_gstate_scan_skips_strings_and_stops_at_et() {
        assert!(!text_object_may_set_gstate(b" /F1 9 Tf (a gs \\) gs) Tj <6773> Tj % gs\nET /A gs", 0));
        assert!(text_object_may_set_gstate(b" (x) Tj /A gs (y) Tj ET", 0));
        assert!(text_object_may_set_gstate(b" (x) Tj", 0));
    }

    #[test]
    fn reduced_image_size_only_when_pixel_count_halves() {
        let ctm = |sx: f64, sy: f64| [sx, 0.0, 0.0, -sy, 0.0, 0.0];
        assert_eq!(reduced_image_size(1000, 1000, ctm(100.0, 100.0), 2.0), Some((200, 200)));
        assert_eq!(reduced_image_size(1000, 1000, ctm(400.0, 400.0), 2.0), None);
        assert_eq!(reduced_image_size(1000, 500, ctm(-100.0, 400.0), 2.0), Some((200, 500)));
    }
}

#[cfg(test)]
mod num_tape_tests {
    use super::*;

    fn lex(data: &[u8], chunk: usize) -> Vec<(u64, f64, f64, u32, bool, u8)> {
        let mut lx = NumLexer::new();
        let mut out = Vec::new();
        for c in data.chunks(chunk) {
            lx.feed(c, false, &mut out);
        }
        lx.feed(&[], true, &mut out);
        out.iter().map(|t| (t.start, t.val, t.val2, t.next, t.int, t.op)).collect()
    }

    /// Every entry must be what the interpreter would lex at its offset in the whole data.
    fn check(data: &[u8], t: &(u64, f64, f64, u32, bool, u8)) -> Vec<usize> {
        let start = t.0 as usize;
        let (v, int, end) = parse_fast_number(data, start).unwrap();
        assert_eq!((v, int), (t.1, t.4));
        let ws = |p| crate::lexer::skip_whitespace(data, p, data.len());
        let next = start + t.3 as usize;
        if t.5 == 0 {
            assert!(next == end || next == ws(end));
            return vec![start];
        }
        let b = ws(end);
        assert!(b > end);
        let (v2, _, end2) = parse_fast_number(data, b).unwrap();
        assert_eq!(v2, t.2);
        let op = ws(end2);
        assert!(op > end2 && data[op] == t.5);
        assert!(data.get(op + 1).is_none_or(|&c| is_ws_or_delim(c)));
        assert!(next == op + 1 || next == ws(op + 1));
        vec![start, b]
    }

    #[test]
    fn tape_entries_hold_for_any_chunking() {
        let data = b"10 20 m 30.5 -4 l\n(1 2 l) 7 8 c 1-2 l .5 +3 l 9 9 lx 123456789012345678 1 2 l";
        let whole = lex(data, data.len());
        let covered: Vec<usize> = whole.iter().flat_map(|t| check(data, t)).collect();
        for chunk in 1..data.len() {
            let got = lex(data, chunk);
            let c: Vec<usize> = got.iter().flat_map(|t| check(data, t)).collect();
            assert_eq!(c, covered, "chunk {chunk}");
        }
        assert_eq!(whole[0], (0, 10.0, 20.0, 8, true, b'm'));
        assert_eq!(whole[1], (8, 30.5, -4.0, 10, false, b'l'));
        // `1-2` and the 18-digit number are no fast numbers, and `lx` is no `l`.
        assert!(!covered.contains(&35));
        assert!(whole.iter().any(|t| t.1 == 9.0 && t.2 == 0.0 && t.5 == 0));
    }
}
