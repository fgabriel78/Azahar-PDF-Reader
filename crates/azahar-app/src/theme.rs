use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{
    self,
    epaint::{
        text::{HintingTarget, SmoothHinting},
        FontColorTransferFunction,
    },
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Margin,
    RichText, Shadow, Stroke, TextStyle, Visuals,
};
use azahar_i18n::TextKey;

pub const FONT_SEMIBOLD: &str = "semibold";

pub fn font_regular(size: f32) -> FontId {
    FontId::new(size.round(), FontFamily::Proportional)
}

pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size.round(), FontFamily::Name(Arc::from(FONT_SEMIBOLD)))
}

pub fn rich_regular(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_regular(size))
        .color(color)
}

pub fn rich_semibold(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_semibold(size))
        .color(color)
}

/// Opaquely blend `fg` over `bg` by `alpha` (`0.0..=1.0`) so top-level panels
/// do not darken against the raw window clear color.
pub fn blend_opaque(bg: Color32, fg: Color32, alpha: f32) -> Color32 {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let r = (bg.r() as f32 * inv + fg.r() as f32 * a)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (bg.g() as f32 * inv + fg.g() as f32 * a)
        .round()
        .clamp(0.0, 255.0) as u8;
    let b = (bg.b() as f32 * inv + fg.b() as f32 * a)
        .round()
        .clamp(0.0, 255.0) as u8;
    Color32::from_rgb(r, g, b)
}

/// Lay out a single line of text that truncates cleanly with an ellipsis (`…`)
/// according to actual glyph pixel width rather than an arbitrary character count.
pub fn layout_single_line_ellipsis(
    ui: &egui::Ui,
    text: impl Into<String>,
    font_id: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.into(),
        egui::TextFormat::simple(font_id, color),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: max_width.max(8.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.painter().layout_job(job)
}

fn try_load_font(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

pub fn build_font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    let mut reg_candidates: Vec<PathBuf> = Vec::new();
    let mut semi_candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    let mut sym_candidates: Vec<PathBuf> = Vec::new();
    #[cfg(not(target_os = "windows"))]
    let sym_candidates: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "windows")]
    {
        let win_dir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts_dir = win_dir.join("Fonts");
        reg_candidates.push(fonts_dir.join("segoeui.ttf"));
        semi_candidates.push(fonts_dir.join("seguisb.ttf"));
        semi_candidates.push(fonts_dir.join("segoeuib.ttf"));
        sym_candidates.push(fonts_dir.join("seguisym.ttf"));
    }

    #[cfg(target_os = "macos")]
    {
        reg_candidates.push(PathBuf::from("/System/Library/Fonts/SFNS.ttf"));
        reg_candidates.push(PathBuf::from("/System/Library/Fonts/Supplemental/Arial.ttf"));
        semi_candidates.push(PathBuf::from(
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ));
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        reg_candidates.push(PathBuf::from(
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ));
        reg_candidates.push(PathBuf::from(
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ));
        semi_candidates.push(PathBuf::from(
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ));
        semi_candidates.push(PathBuf::from(
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        ));
    }

    // Enable full TrueType grid-fitting (vertical + horizontal) and disable
    // fractional subpixel binning so UI glyphs snap sharply to whole pixels
    // on standard 96 DPI Windows displays (100% scaling).
    let ui_tweak = FontTweak {
        hinting: Some(true),
        hinting_target: HintingTarget::Smooth(SmoothHinting {
            light: false,
            symmetric_rendering: false,
            preserve_linear_metrics: false,
        }),
        subpixel_binning: Some(false),
        ..Default::default()
    };

    let reg_name = if let Some(bytes) = try_load_font(&reg_candidates) {
        let name = "azahar_ui_regular".to_string();
        fonts.font_data.insert(
            name.clone(),
            Arc::new(FontData::from_owned(bytes).tweak(ui_tweak.clone())),
        );
        Some(name)
    } else {
        None
    };

    let semi_name = if let Some(bytes) = try_load_font(&semi_candidates) {
        let name = "azahar_ui_semibold".to_string();
        fonts.font_data.insert(
            name.clone(),
            Arc::new(FontData::from_owned(bytes).tweak(ui_tweak.clone())),
        );
        Some(name)
    } else {
        None
    };

    let sym_name = if let Some(bytes) = try_load_font(&sym_candidates) {
        let name = "azahar_ui_symbols".to_string();
        fonts.font_data.insert(
            name.clone(),
            Arc::new(FontData::from_owned(bytes).tweak(ui_tweak)),
        );
        Some(name)
    } else {
        None
    };

    let base_prop = fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .clone();

    let mut prop_list = Vec::new();
    if let Some(ref r) = reg_name {
        prop_list.push(r.clone());
    }
    if let Some(ref s) = sym_name {
        prop_list.push(s.clone());
    }
    prop_list.extend(base_prop.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Proportional, prop_list.clone());

    let mut semi_list = Vec::new();
    if let Some(ref sb) = semi_name {
        semi_list.push(sb.clone());
    }
    semi_list.extend(prop_list);
    fonts
        .families
        .insert(FontFamily::Name(Arc::from(FONT_SEMIBOLD)), semi_list);

    fonts
}

pub fn configure_fonts(ctx: &egui::Context) {
    ctx.set_fonts(build_font_definitions());
    ctx.tessellation_options_mut(|opts| {
        opts.round_text_to_pixels = true;
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadingMode {
    Day,
    EyeProtection,
    Parchment,
    Night,
}

impl ReadingMode {
    pub const ALL: [ReadingMode; 4] = [
        ReadingMode::Day,
        ReadingMode::EyeProtection,
        ReadingMode::Parchment,
        ReadingMode::Night,
    ];

    pub fn label_key(self) -> TextKey {
        match self {
            ReadingMode::Day => TextKey::ReadingDay,
            ReadingMode::EyeProtection => TextKey::ReadingEyeCare,
            ReadingMode::Parchment => TextKey::ReadingParchment,
            ReadingMode::Night => TextKey::ReadingNight,
        }
    }

    pub fn paper_color(self) -> Color32 {
        match self {
            ReadingMode::Day => Color32::WHITE,
            ReadingMode::EyeProtection => Color32::from_rgb(204, 232, 207),
            ReadingMode::Parchment => Color32::from_rgb(245, 236, 215),
            ReadingMode::Night => Color32::from_rgb(30, 32, 36),
        }
    }

    pub fn swatch_color(self) -> Color32 {
        match self {
            ReadingMode::Day => Color32::from_rgb(252, 253, 255),
            ReadingMode::EyeProtection => Color32::from_rgb(198, 229, 202),
            ReadingMode::Parchment => Color32::from_rgb(242, 230, 202),
            ReadingMode::Night => Color32::from_rgb(38, 42, 50),
        }
    }
}

/// Composite straight-alpha RGBA page pixels over paper and apply the chosen reading tint.
pub fn composite_page_rgba(raw_rgba: &[u8], mode: ReadingMode) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw_rgba.len());
    for px in raw_rgba.chunks_exact(4) {
        let a = px[3] as u32;
        let inv = 255 - a;
        let r = (px[0] as u32 * a + 255 * inv + 127) / 255;
        let g = (px[1] as u32 * a + 255 * inv + 127) / 255;
        let b = (px[2] as u32 * a + 255 * inv + 127) / 255;
        let (tr, tg, tb) = match mode {
            ReadingMode::Day => (r, g, b),
            ReadingMode::EyeProtection => (r * 204 / 255, g * 232 / 255, b * 207 / 255),
            ReadingMode::Parchment => (r * 245 / 255, g * 236 / 255, b * 215 / 255),
            ReadingMode::Night => (
                30 + (255 - r) * 198 / 255,
                32 + (255 - g) * 200 / 255,
                36 + (255 - b) * 202 / 255,
            ),
        };
        out.push(tr.min(255) as u8);
        out.push(tg.min(255) as u8);
        out.push(tb.min(255) as u8);
        out.push(255);
    }
    out
}

#[derive(Debug, Clone, Copy)]
pub struct AppPalette {
    pub dark: bool,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub tab_strip_bg: Color32,
    pub tab_active_bg: Color32,
    pub tab_hover_bg: Color32,
    pub surface: Color32,
    pub surface_subtle: Color32,
    pub canvas_bg: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub hover_fill: Color32,
    pub pdf_badge_bg: Color32,
    pub pdf_badge_fg: Color32,
    pub status_ok: Color32,
    pub status_warn: Color32,
    pub status_err: Color32,
    pub page_shadow: Shadow,
    pub card_shadow: Shadow,
}

impl AppPalette {
    pub fn light() -> Self {
        Self {
            dark: false,
            accent: Color32::from_rgb(22, 121, 75),
            accent_soft: Color32::from_rgba_unmultiplied(22, 121, 75, 28),
            tab_strip_bg: Color32::from_rgb(234, 239, 245),
            tab_active_bg: Color32::WHITE,
            tab_hover_bg: Color32::from_rgb(223, 230, 239),
            surface: Color32::WHITE,
            surface_subtle: Color32::from_rgb(246, 248, 251),
            canvas_bg: Color32::from_rgb(229, 233, 240),
            border: Color32::from_rgb(221, 226, 235),
            border_strong: Color32::from_rgb(198, 206, 219),
            text: Color32::from_rgb(17, 24, 39),
            text_muted: Color32::from_rgb(75, 85, 99),
            hover_fill: Color32::from_rgba_unmultiplied(28, 34, 43, 14),
            pdf_badge_bg: Color32::from_rgb(218, 48, 42),
            pdf_badge_fg: Color32::WHITE,
            status_ok: Color32::from_rgb(25, 135, 76),
            status_warn: Color32::from_rgb(186, 120, 14),
            status_err: Color32::from_rgb(198, 46, 46),
            page_shadow: Shadow {
                offset: [0, 3],
                blur: 14,
                spread: 0,
                color: Color32::from_black_alpha(36),
            },
            card_shadow: Shadow {
                offset: [0, 2],
                blur: 10,
                spread: 0,
                color: Color32::from_black_alpha(16),
            },
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            accent: Color32::from_rgb(47, 168, 110),
            accent_soft: Color32::from_rgba_unmultiplied(47, 168, 110, 44),
            tab_strip_bg: Color32::from_rgb(24, 27, 33),
            tab_active_bg: Color32::from_rgb(36, 40, 50),
            tab_hover_bg: Color32::from_rgb(32, 36, 45),
            surface: Color32::from_rgb(36, 40, 50),
            surface_subtle: Color32::from_rgb(30, 34, 42),
            canvas_bg: Color32::from_rgb(19, 22, 27),
            border: Color32::from_rgb(51, 57, 71),
            border_strong: Color32::from_rgb(72, 80, 99),
            text: Color32::from_rgb(240, 244, 250),
            text_muted: Color32::from_rgb(160, 172, 192),
            hover_fill: Color32::from_rgba_unmultiplied(255, 255, 255, 18),
            pdf_badge_bg: Color32::from_rgb(214, 58, 52),
            pdf_badge_fg: Color32::WHITE,
            status_ok: Color32::from_rgb(62, 188, 118),
            status_warn: Color32::from_rgb(228, 168, 48),
            status_err: Color32::from_rgb(236, 86, 86),
            page_shadow: Shadow {
                offset: [0, 4],
                blur: 18,
                spread: 0,
                color: Color32::from_black_alpha(110),
            },
            card_shadow: Shadow {
                offset: [0, 2],
                blur: 12,
                spread: 0,
                color: Color32::from_black_alpha(70),
            },
        }
    }

    /// Accessibility variant: stronger borders, pure text colours and a more saturated accent.
    pub fn high_contrast(mut self) -> Self {
        if self.dark {
            self.accent = Color32::from_rgb(90, 230, 160);
            self.surface = Color32::BLACK;
            self.surface_subtle = Color32::from_rgb(12, 12, 12);
            self.tab_strip_bg = Color32::BLACK;
            self.tab_active_bg = Color32::from_rgb(20, 20, 20);
            self.canvas_bg = Color32::from_rgb(8, 8, 8);
            self.border = Color32::from_rgb(200, 200, 200);
            self.border_strong = Color32::WHITE;
            self.text = Color32::WHITE;
            self.text_muted = Color32::from_rgb(225, 225, 225);
            self.hover_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 40);
        } else {
            self.accent = Color32::from_rgb(0, 84, 46);
            self.surface = Color32::WHITE;
            self.surface_subtle = Color32::WHITE;
            self.tab_strip_bg = Color32::from_rgb(235, 235, 235);
            self.tab_active_bg = Color32::WHITE;
            self.canvas_bg = Color32::from_rgb(200, 200, 200);
            self.border = Color32::from_rgb(70, 70, 70);
            self.border_strong = Color32::BLACK;
            self.text = Color32::BLACK;
            self.text_muted = Color32::from_rgb(35, 35, 35);
            self.hover_fill = Color32::from_rgba_unmultiplied(0, 0, 0, 36);
        }
        self.accent_soft = Color32::from_rgba_unmultiplied(
            self.accent.r(),
            self.accent.g(),
            self.accent.b(),
            60,
        );
        self
    }

    pub fn for_mode(dark_mode: bool, high_contrast: bool) -> Self {
        let p = if dark_mode { Self::dark() } else { Self::light() };
        if high_contrast {
            p.high_contrast()
        } else {
            p
        }
    }
}

pub fn apply_theme(ctx: &egui::Context, dark_mode: bool, high_contrast: bool) -> AppPalette {
    let p = AppPalette::for_mode(dark_mode, high_contrast);

    let mut visuals = if dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    visuals.panel_fill = p.surface;
    visuals.window_fill = p.surface;
    visuals.extreme_bg_color = p.canvas_bg;
    visuals.faint_bg_color = p.surface_subtle;
    visuals.override_text_color = Some(p.text);

    visuals.selection.bg_fill = p.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0_f32, p.accent);

    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    visuals.window_shadow = p.page_shadow;

    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.popup_shadow = p.card_shadow;

    let r = CornerRadius::same(6);
    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.noninteractive.corner_radius = r;

    visuals.widgets.inactive.bg_fill = p.surface_subtle;
    visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.inactive.corner_radius = r;

    visuals.widgets.hovered.bg_fill = p.hover_fill;
    visuals.widgets.hovered.weak_bg_fill = p.hover_fill;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.border_strong);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.hovered.corner_radius = r;

    visuals.widgets.active.bg_fill = p.accent_soft;
    visuals.widgets.active.weak_bg_fill = p.accent_soft;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.2_f32, p.accent);
    visuals.widgets.active.corner_radius = r;

    visuals.widgets.open.bg_fill = p.hover_fill;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.border_strong);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.open.corner_radius = r;

    visuals.text_options.font_hinting = true;
    visuals.text_options.subpixel_binning = false;
    visuals.text_options.color_transfer_function = if dark_mode {
        FontColorTransferFunction::DARK_MODE_DEFAULT
    } else {
        FontColorTransferFunction::LIGHT_MODE_DEFAULT
    };

    if high_contrast {
        for w in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            w.bg_stroke.width = 1.5;
            w.fg_stroke.width = w.fg_stroke.width.max(1.5);
        }
        visuals.selection.stroke = Stroke::new(2.0_f32, p.accent);
    }

    let theme = if dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_theme(theme);

    let mut style = (*ctx.style_of(theme)).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.window_margin = Margin::same(12);
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    style.interaction.tooltip_delay = 0.35;
    style.text_styles.insert(TextStyle::Heading, font_semibold(20.0));
    style.text_styles.insert(TextStyle::Body, font_regular(14.0));
    style.text_styles.insert(TextStyle::Button, font_regular(13.0));
    style.text_styles.insert(TextStyle::Small, font_regular(12.0));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
    ctx.set_style_of(theme, style);

    ctx.tessellation_options_mut(|opts| {
        opts.round_text_to_pixels = true;
    });

    p
}
