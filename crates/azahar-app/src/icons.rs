use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, Painter, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, WidgetInfo,
};

use crate::theme::{font_regular, font_semibold, AppPalette};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Home,
    OpenFolder,
    Plus,
    Close,
    Hand,
    SelectText,
    Copy,
    Search,
    ZoomIn,
    ZoomOut,
    FitWidth,
    FitPage,
    ActualSize,
    RotateLeft,
    RotateRight,
    SinglePage,
    Continuous,
    TwoPage,
    TwoPageCont,
    Slideshow,
    AutoScroll,
    Pause,
    Thumbnails,
    Bookmarks,
    Signatures,
    Info,
    Sign,
    Save,
    Sun,
    Moon,
    EyeCare,
    Sidebar,
    FirstPage,
    PrevPage,
    NextPage,
    LastPage,
    ShieldOk,
    ShieldWarn,
    ShieldErr,
    Globe,
    Recent,
    Trash,
    Document,
    ChevronUp,
    ChevronDown,
    Print,
    Lock,
    Crosshair,
    Highlight,
    Underline,
    StrikeOut,
    TextNote,
    Keyboard,
    NavBack,
    NavForward,
    Square,
    Arrow,
    TextBox,
    Stamp,
    Camera,
    ZoomArea,
    Paperclip,
    Layers,
    Mail,
    Reveal,
    Comments,
    Settings,
    Eraser,
    Eye,
    EyeOff,
}

pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let u = s / 20.0;
    let st = Stroke::new((1.55 * u).clamp(1.2, 2.1), color);
    let thin = Stroke::new((1.25 * u).clamp(1.0, 1.7), color);
    let p = |dx: f32, dy: f32| pos2(c.x + dx * u, c.y + dy * u);

    match icon {
        Icon::Home => {
            painter.line_segment([p(-7.0, -0.5), p(0.0, -7.0)], st);
            painter.line_segment([p(0.0, -7.0), p(7.0, -0.5)], st);
            painter.line_segment([p(-5.0, -1.5), p(-5.0, 6.5)], st);
            painter.line_segment([p(-5.0, 6.5), p(5.0, 6.5)], st);
            painter.line_segment([p(5.0, 6.5), p(5.0, -1.5)], st);
            painter.rect_stroke(
                Rect::from_min_max(p(-1.8, 1.8), p(1.8, 6.5)),
                CornerRadius::ZERO,
                thin,
                StrokeKind::Middle,
            );
        }
        Icon::OpenFolder => {
            painter.line_segment([p(-7.0, -5.0), p(-2.0, -5.0)], st);
            painter.line_segment([p(-2.0, -5.0), p(0.0, -3.0)], st);
            painter.line_segment([p(0.0, -3.0), p(7.0, -3.0)], st);
            painter.line_segment([p(-7.0, -5.0), p(-7.0, 5.5)], st);
            painter.line_segment([p(-7.0, 5.5), p(7.0, 5.5)], st);
            painter.line_segment([p(7.0, 5.5), p(7.0, -3.0)], st);
            painter.line_segment([p(-7.0, -0.5), p(7.0, -0.5)], thin);
        }
        Icon::Plus => {
            painter.line_segment([p(-5.5, 0.0), p(5.5, 0.0)], st);
            painter.line_segment([p(0.0, -5.5), p(0.0, 5.5)], st);
        }
        Icon::Close => {
            painter.line_segment([p(-4.5, -4.5), p(4.5, 4.5)], st);
            painter.line_segment([p(4.5, -4.5), p(-4.5, 4.5)], st);
        }
        Icon::Hand => {
            painter.rect_stroke(
                Rect::from_min_max(p(-4.5, -1.0), p(4.0, 6.2)),
                CornerRadius::same(3),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-3.5, -1.0), p(-3.5, -5.5)], st);
            painter.line_segment([p(-1.2, -1.0), p(-1.2, -6.8)], st);
            painter.line_segment([p(1.2, -1.0), p(1.2, -6.2)], st);
            painter.line_segment([p(3.5, -1.0), p(3.5, -4.5)], st);
            painter.line_segment([p(-4.5, 3.0), p(-6.8, 0.5)], st);
        }
        Icon::SelectText => {
            // Classic I-beam text cursor
            painter.line_segment([p(0.0, -6.5), p(0.0, 6.5)], st);
            painter.line_segment([p(-3.2, -6.5), p(3.2, -6.5)], st);
            painter.line_segment([p(-3.2, 6.5), p(3.2, 6.5)], st);
            painter.line_segment([p(-2.2, 0.0), p(2.2, 0.0)], thin);
        }
        Icon::Copy => {
            painter.rect_stroke(
                Rect::from_min_max(p(-2.2, -2.5), p(6.0, 6.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-5.8, -6.5), p(2.4, -6.5)], st);
            painter.line_segment([p(-5.8, -6.5), p(-5.8, 2.5)], st);
            painter.line_segment([p(-5.8, 2.5), p(-2.2, 2.5)], st);
            painter.line_segment([p(2.4, -6.5), p(2.4, -2.5)], st);
        }
        Icon::Search => {
            painter.circle_stroke(p(-1.4, -1.4), 5.0 * u, st);
            painter.line_segment([p(2.3, 2.3), p(6.8, 6.8)], st);
        }
        Icon::ZoomIn => {
            painter.circle_stroke(p(-1.2, -1.2), 5.0 * u, st);
            painter.line_segment([p(2.4, 2.4), p(6.8, 6.8)], st);
            painter.line_segment([p(-3.4, -1.2), p(1.0, -1.2)], thin);
            painter.line_segment([p(-1.2, -3.4), p(-1.2, 1.0)], thin);
        }
        Icon::ZoomOut => {
            painter.circle_stroke(p(-1.2, -1.2), 5.0 * u, st);
            painter.line_segment([p(2.4, 2.4), p(6.8, 6.8)], st);
            painter.line_segment([p(-3.4, -1.2), p(1.0, -1.2)], thin);
        }
        Icon::FitWidth => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7.0, -5.2), p(7.0, 5.2)),
                CornerRadius::same(1),
                thin,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-4.5, 0.0), p(4.5, 0.0)], st);
            painter.line_segment([p(-4.5, 0.0), p(-2.2, -2.2)], st);
            painter.line_segment([p(-4.5, 0.0), p(-2.2, 2.2)], st);
            painter.line_segment([p(4.5, 0.0), p(2.2, -2.2)], st);
            painter.line_segment([p(4.5, 0.0), p(2.2, 2.2)], st);
        }
        Icon::FitPage => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.0, -6.5), p(6.0, 6.5)),
                CornerRadius::same(1),
                thin,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-3.5, -3.5), p(3.5, 3.5)], thin);
            painter.line_segment([p(-3.5, -3.5), p(-1.0, -3.5)], thin);
            painter.line_segment([p(-3.5, -3.5), p(-3.5, -1.0)], thin);
            painter.line_segment([p(3.5, 3.5), p(1.0, 3.5)], thin);
            painter.line_segment([p(3.5, 3.5), p(3.5, 1.0)], thin);
        }
        Icon::ActualSize => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.8, -5.2), p(6.8, 5.2)),
                CornerRadius::same(2),
                thin,
                StrokeKind::Middle,
            );
            painter.text(
                pos2(c.x.round(), c.y.round()),
                Align2::CENTER_CENTER,
                "1:1",
                font_semibold(9.0),
                color,
            );
        }
        Icon::RotateLeft => {
            let pts: Vec<_> = (0..=14)
                .map(|i| {
                    let a = -0.3 + (i as f32 / 14.0) * std::f32::consts::PI * 1.45;
                    p(a.cos() * 5.2, a.sin() * 5.2)
                })
                .collect();
            for w in pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            painter.line_segment([p(-5.2, -1.0), p(-7.2, -3.4)], st);
            painter.line_segment([p(-5.2, -1.0), p(-2.6, -2.8)], st);
        }
        Icon::RotateRight => {
            let pts: Vec<_> = (0..=14)
                .map(|i| {
                    let a = std::f32::consts::PI + 0.3 - (i as f32 / 14.0) * std::f32::consts::PI * 1.45;
                    p(a.cos() * 5.2, a.sin() * 5.2)
                })
                .collect();
            for w in pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            painter.line_segment([p(5.2, -1.0), p(7.2, -3.4)], st);
            painter.line_segment([p(5.2, -1.0), p(2.6, -2.8)], st);
        }
        Icon::SinglePage => {
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, -6.5), p(4.8, 6.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-2.5, -2.2), p(2.5, -2.2)], thin);
            painter.line_segment([p(-2.5, 0.8), p(2.5, 0.8)], thin);
            painter.line_segment([p(-2.5, 3.8), p(1.0, 3.8)], thin);
        }
        Icon::Continuous => {
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, -7.0), p(4.8, -1.2)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, 1.2), p(4.8, 7.0)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
        }
        Icon::TwoPage => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.8, -5.5), p(-0.8, 5.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(0.8, -5.5), p(6.8, 5.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
        }
        Icon::TwoPageCont => {
            for r in [
                Rect::from_min_max(p(-6.8, -6.8), p(-1.0, -1.0)),
                Rect::from_min_max(p(1.0, -6.8), p(6.8, -1.0)),
                Rect::from_min_max(p(-6.8, 1.0), p(-1.0, 6.8)),
                Rect::from_min_max(p(1.0, 1.0), p(6.8, 6.8)),
            ] {
                painter.rect_stroke(r, CornerRadius::same(1), thin, StrokeKind::Middle);
            }
        }
        Icon::Slideshow => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.8, -5.2), p(6.8, 4.6)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-2.0, -2.5), p(2.8, -0.3)], thin);
            painter.line_segment([p(2.8, -0.3), p(-2.0, 1.9)], thin);
            painter.line_segment([p(-2.0, -2.5), p(-2.0, 1.9)], thin);
            painter.line_segment([p(-3.5, 6.8), p(3.5, 6.8)], st);
        }
        Icon::AutoScroll => {
            painter.line_segment([p(0.0, -6.5), p(0.0, 4.5)], st);
            painter.line_segment([p(-3.8, 1.0), p(0.0, 4.8)], st);
            painter.line_segment([p(3.8, 1.0), p(0.0, 4.8)], st);
            painter.line_segment([p(-5.0, 7.0), p(5.0, 7.0)], thin);
        }
        Icon::Pause => {
            painter.rect_filled(Rect::from_min_max(p(-4.2, -5.5), p(-1.4, 5.5)), 1.0, color);
            painter.rect_filled(Rect::from_min_max(p(1.4, -5.5), p(4.2, 5.5)), 1.0, color);
        }
        Icon::Thumbnails => {
            for r in [
                Rect::from_min_max(p(-6.2, -6.2), p(-1.0, -1.0)),
                Rect::from_min_max(p(1.0, -6.2), p(6.2, -1.0)),
                Rect::from_min_max(p(-6.2, 1.0), p(-1.0, 6.2)),
                Rect::from_min_max(p(1.0, 1.0), p(6.2, 6.2)),
            ] {
                painter.rect_stroke(r, CornerRadius::same(1), thin, StrokeKind::Middle);
            }
        }
        Icon::Bookmarks => {
            painter.line_segment([p(-4.8, -6.5), p(4.8, -6.5)], st);
            painter.line_segment([p(-4.8, -6.5), p(-4.8, 6.8)], st);
            painter.line_segment([p(4.8, -6.5), p(4.8, 6.8)], st);
            painter.line_segment([p(-4.8, 6.8), p(0.0, 3.0)], st);
            painter.line_segment([p(0.0, 3.0), p(4.8, 6.8)], st);
        }
        Icon::Signatures | Icon::Sign => {
            painter.line_segment([p(-6.2, 5.2), p(6.2, 5.2)], thin);
            painter.line_segment([p(-4.2, 2.8), p(3.8, -5.2)], st);
            painter.line_segment([p(3.8, -5.2), p(6.0, -3.0)], st);
            painter.line_segment([p(6.0, -3.0), p(-2.0, 5.0)], st);
            painter.line_segment([p(-4.2, 2.8), p(-2.0, 5.0)], st);
        }
        Icon::Info => {
            painter.circle_stroke(c, 6.6 * u, st);
            painter.circle_filled(p(0.0, -3.2), 1.0 * u, color);
            painter.line_segment([p(0.0, -0.5), p(0.0, 4.0)], st);
        }
        Icon::Save => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.2, -6.2), p(6.2, 6.2)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.5, -6.2), p(3.0, -1.8)),
                CornerRadius::ZERO,
                thin,
                StrokeKind::Middle,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.5, 1.5), p(3.5, 6.2)),
                CornerRadius::ZERO,
                thin,
                StrokeKind::Middle,
            );
        }
        Icon::Sun => {
            painter.circle_stroke(c, 3.3 * u, st);
            for i in 0..8 {
                let a = (i as f32) * std::f32::consts::FRAC_PI_4;
                painter.line_segment(
                    [p(a.cos() * 5.2, a.sin() * 5.2), p(a.cos() * 7.2, a.sin() * 7.2)],
                    thin,
                );
            }
        }
        Icon::Moon => {
            // Clean closed crescent moon using outer arc + inner concave arc
            let outer_r = 6.2;
            let inner_cx = 2.4;
            let inner_cy = -2.2;
            let inner_r = 4.9;
            let steps = 14;
            let outer_pts: Vec<_> = (0..=steps)
                .map(|i| {
                    let a = 0.25 + (i as f32 / steps as f32) * (std::f32::consts::PI * 1.52);
                    p(a.cos() * outer_r, a.sin() * outer_r)
                })
                .collect();
            for w in outer_pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            let start = outer_pts[0];
            let end = *outer_pts.last().unwrap();
            let a_end = ((end.y - c.y) / u - inner_cy).atan2((end.x - c.x) / u - inner_cx);
            let a_start = ((start.y - c.y) / u - inner_cy).atan2((start.x - c.x) / u - inner_cx);
            let mut diff = a_start - a_end;
            while diff > std::f32::consts::PI {
                diff -= std::f32::consts::TAU;
            }
            while diff < -std::f32::consts::PI {
                diff += std::f32::consts::TAU;
            }
            let inner_pts: Vec<_> = (0..=steps)
                .map(|i| {
                    let a = a_end + (i as f32 / steps as f32) * diff;
                    p(inner_cx + a.cos() * inner_r, inner_cy + a.sin() * inner_r)
                })
                .collect();
            for w in inner_pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
        }
        Icon::EyeCare => {
            let pts = [
                p(-7.0, 0.0),
                p(-3.5, -4.0),
                p(0.0, -4.8),
                p(3.5, -4.0),
                p(7.0, 0.0),
                p(3.5, 4.0),
                p(0.0, 4.8),
                p(-3.5, 4.0),
                p(-7.0, 0.0),
            ];
            for w in pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            painter.circle_stroke(c, 2.2 * u, st);
        }
        Icon::Sidebar => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.8, -5.5), p(6.8, 5.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-2.2, -5.5), p(-2.2, 5.5)], st);
        }
        Icon::FirstPage => {
            painter.line_segment([p(-4.2, -4.5), p(-4.2, 4.5)], st);
            painter.line_segment([p(3.2, -4.5), p(-1.5, 0.0)], st);
            painter.line_segment([p(-1.5, 0.0), p(3.2, 4.5)], st);
        }
        Icon::PrevPage => {
            painter.line_segment([p(2.2, -4.8), p(-2.8, 0.0)], st);
            painter.line_segment([p(-2.8, 0.0), p(2.2, 4.8)], st);
        }
        Icon::NextPage => {
            painter.line_segment([p(-2.2, -4.8), p(2.8, 0.0)], st);
            painter.line_segment([p(2.8, 0.0), p(-2.2, 4.8)], st);
        }
        Icon::LastPage => {
            painter.line_segment([p(4.2, -4.5), p(4.2, 4.5)], st);
            painter.line_segment([p(-3.2, -4.5), p(1.5, 0.0)], st);
            painter.line_segment([p(1.5, 0.0), p(-3.2, 4.5)], st);
        }
        Icon::ShieldOk | Icon::ShieldWarn | Icon::ShieldErr => {
            let pts = [
                p(0.0, -7.0),
                p(5.8, -4.6),
                p(5.2, 1.8),
                p(0.0, 6.8),
                p(-5.2, 1.8),
                p(-5.8, -4.6),
                p(0.0, -7.0),
            ];
            for w in pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            match icon {
                Icon::ShieldOk => {
                    painter.line_segment([p(-2.6, 0.2), p(-0.6, 2.2)], st);
                    painter.line_segment([p(-0.6, 2.2), p(2.8, -2.0)], st);
                }
                Icon::ShieldWarn => {
                    painter.line_segment([p(0.0, -3.0), p(0.0, 1.2)], st);
                    painter.circle_filled(p(0.0, 3.6), 0.9 * u, color);
                }
                _ => {
                    painter.line_segment([p(-2.2, -2.0), p(2.2, 2.4)], st);
                    painter.line_segment([p(2.2, -2.0), p(-2.2, 2.4)], st);
                }
            }
        }
        Icon::Globe => {
            painter.circle_stroke(c, 6.2 * u, st);
            painter.line_segment([p(-6.2, 0.0), p(6.2, 0.0)], thin);
            painter.line_segment([p(0.0, -6.2), p(0.0, 6.2)], thin);
        }
        Icon::Recent => {
            painter.circle_stroke(c, 6.2 * u, st);
            painter.line_segment([p(0.0, -3.8), p(0.0, 0.4)], st);
            painter.line_segment([p(0.0, 0.4), p(3.0, 2.2)], st);
        }
        Icon::Trash => {
            painter.line_segment([p(-5.8, -4.2), p(5.8, -4.2)], st);
            painter.line_segment([p(-2.2, -4.2), p(-2.2, -6.2)], thin);
            painter.line_segment([p(-2.2, -6.2), p(2.2, -6.2)], thin);
            painter.line_segment([p(2.2, -6.2), p(2.2, -4.2)], thin);
            painter.rect_stroke(
                Rect::from_min_max(p(-4.5, -4.2), p(4.5, 6.2)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-1.5, -1.2), p(-1.5, 3.8)], thin);
            painter.line_segment([p(1.5, -1.2), p(1.5, 3.8)], thin);
        }
        Icon::Document => {
            painter.line_segment([p(-5.0, -6.8), p(2.0, -6.8)], st);
            painter.line_segment([p(2.0, -6.8), p(5.2, -3.6)], st);
            painter.line_segment([p(5.2, -3.6), p(5.2, 6.8)], st);
            painter.line_segment([p(5.2, 6.8), p(-5.0, 6.8)], st);
            painter.line_segment([p(-5.0, 6.8), p(-5.0, -6.8)], st);
            painter.line_segment([p(2.0, -6.8), p(2.0, -3.6)], thin);
            painter.line_segment([p(2.0, -3.6), p(5.2, -3.6)], thin);
        }
        Icon::ChevronUp => {
            painter.line_segment([p(-4.2, 2.0), p(0.0, -2.4)], st);
            painter.line_segment([p(0.0, -2.4), p(4.2, 2.0)], st);
        }
        Icon::ChevronDown => {
            painter.line_segment([p(-4.2, -2.0), p(0.0, 2.4)], st);
            painter.line_segment([p(0.0, 2.4), p(4.2, -2.0)], st);
        }
        Icon::Print => {
            // Top paper tray
            painter.line_segment([p(-4.0, -2.5), p(-4.0, -6.6)], thin);
            painter.line_segment([p(-4.0, -6.6), p(4.0, -6.6)], thin);
            painter.line_segment([p(4.0, -6.6), p(4.0, -2.5)], thin);
            // Printer body (bottom edge split around output sheet)
            painter.line_segment([p(-6.8, -2.5), p(6.8, -2.5)], st);
            painter.line_segment([p(-6.8, -2.5), p(-6.8, 3.6)], st);
            painter.line_segment([p(6.8, -2.5), p(6.8, 3.6)], st);
            painter.line_segment([p(-6.8, 3.6), p(-4.0, 3.6)], st);
            painter.line_segment([p(4.0, 3.6), p(6.8, 3.6)], st);
            painter.circle_filled(p(4.4, -0.4), 0.75 * u, color);
            // Bottom output paper sheet with 2 short horizontal lines
            painter.rect_stroke(
                Rect::from_min_max(p(-4.0, 1.6), p(4.0, 6.8)),
                CornerRadius::ZERO,
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-2.2, 3.5), p(2.2, 3.5)], thin);
            painter.line_segment([p(-2.2, 5.1), p(1.4, 5.1)], thin);
        }
        Icon::Lock => {
            // Rounded padlock shackle
            let arc_pts: Vec<_> = (0..=10)
                .map(|i| {
                    let a = std::f32::consts::PI + (i as f32 / 10.0) * std::f32::consts::PI;
                    p(a.cos() * 3.3, -2.8 + a.sin() * 3.3)
                })
                .collect();
            for w in arc_pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            painter.line_segment([p(-3.3, -2.8), p(-3.3, -0.8)], st);
            painter.line_segment([p(3.3, -2.8), p(3.3, -0.8)], st);
            // Padlock body
            painter.rect_stroke(
                Rect::from_min_max(p(-5.2, -0.8), p(5.2, 6.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Middle,
            );
            // Keyhole
            painter.circle_filled(p(0.0, 2.3), 1.15 * u, color);
            painter.line_segment([p(0.0, 3.1), p(0.0, 4.7)], thin);
        }
        Icon::Crosshair => {
            // 4 corner framing brackets
            painter.line_segment([p(-6.5, -3.5), p(-6.5, -6.5)], st);
            painter.line_segment([p(-6.5, -6.5), p(-3.5, -6.5)], st);
            painter.line_segment([p(3.5, -6.5), p(6.5, -6.5)], st);
            painter.line_segment([p(6.5, -6.5), p(6.5, -3.5)], st);
            painter.line_segment([p(-6.5, 3.5), p(-6.5, 6.5)], st);
            painter.line_segment([p(-6.5, 6.5), p(-3.5, 6.5)], st);
            painter.line_segment([p(3.5, 6.5), p(6.5, 6.5)], st);
            painter.line_segment([p(6.5, 6.5), p(6.5, 3.5)], st);
            // Small center plus crosshair
            painter.line_segment([p(-2.8, 0.0), p(2.8, 0.0)], thin);
            painter.line_segment([p(0.0, -2.8), p(0.0, 2.8)], thin);
        }
        Icon::Highlight => {
            // Chisel-tip marker pen + highlight stroke below
            painter.line_segment([p(-1.5, -6.5), p(4.8, -0.2)], st);
            painter.line_segment([p(4.8, -0.2), p(0.2, 4.4)], st);
            painter.line_segment([p(0.2, 4.4), p(-6.1, -1.9)], st);
            painter.line_segment([p(-6.1, -1.9), p(-1.5, -6.5)], st);
            painter.line_segment([p(-4.5, 4.5), p(0.2, 4.4)], st);
            painter.line_segment([p(-6.5, 6.8), p(6.5, 6.8)], st);
        }
        Icon::Underline => {
            // U with underline
            painter.line_segment([p(-4.2, -6.2), p(-4.2, 0.6)], st);
            painter.line_segment([p(4.2, -6.2), p(4.2, 0.6)], st);
            painter.line_segment([p(-4.2, 0.6), p(-2.4, 3.0)], st);
            painter.line_segment([p(-2.4, 3.0), p(2.4, 3.0)], st);
            painter.line_segment([p(2.4, 3.0), p(4.2, 0.6)], st);
            painter.line_segment([p(-6.2, 6.4), p(6.2, 6.4)], st);
        }
        Icon::StrikeOut => {
            // S-like lines with horizontal strikethrough bar
            painter.line_segment([p(-3.5, -5.8), p(3.5, -5.8)], st);
            painter.line_segment([p(-3.5, -5.8), p(-3.5, -1.2)], st);
            painter.line_segment([p(-6.6, 0.0), p(6.6, 0.0)], st);
            painter.line_segment([p(3.5, 1.2), p(3.5, 5.8)], st);
            painter.line_segment([p(-3.5, 5.8), p(3.5, 5.8)], st);
        }
        Icon::TextNote => {
            // Sticky note / comment card with folded corner and 2 lines
            painter.line_segment([p(-6.0, -6.2), p(6.0, -6.2)], st);
            painter.line_segment([p(-6.0, -6.2), p(-6.0, 6.2)], st);
            painter.line_segment([p(-6.0, 6.2), p(2.4, 6.2)], st);
            painter.line_segment([p(6.0, -6.2), p(6.0, 2.4)], st);
            painter.line_segment([p(2.4, 6.2), p(6.0, 2.4)], st);
            painter.line_segment([p(2.4, 6.2), p(2.4, 2.4)], thin);
            painter.line_segment([p(2.4, 2.4), p(6.0, 2.4)], thin);
            painter.line_segment([p(-3.4, -2.5), p(3.4, -2.5)], thin);
            painter.line_segment([p(-3.4, 0.8), p(1.6, 0.8)], thin);
        }
        Icon::Keyboard => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7.5, -4.8), p(7.5, 4.8)),
                CornerRadius::same(2),
                st,
                StrokeKind::Middle,
            );
            for row_y in [-2.0, 0.6] {
                for key_x in [-4.5, -1.5, 1.5, 4.5] {
                    painter.circle_filled(p(key_x, row_y), (0.9 * u).max(0.8), color);
                }
            }
            painter.line_segment([p(-3.5, 2.9), p(3.5, 2.9)], thin);
        }
        Icon::NavBack | Icon::NavForward => {
            let d = if icon == Icon::NavBack { 1.0 } else { -1.0 };
            painter.line_segment([p(-6.0 * d, 0.0), p(6.0 * d, 0.0)], st);
            painter.line_segment([p(-6.0 * d, 0.0), p(-1.5 * d, -4.5)], st);
            painter.line_segment([p(-6.0 * d, 0.0), p(-1.5 * d, 4.5)], st);
        }
        Icon::Square => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.5, -5.0), p(6.5, 5.0)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
        }
        Icon::Arrow => {
            painter.line_segment([p(-6.0, 6.0), p(6.0, -6.0)], st);
            painter.line_segment([p(6.0, -6.0), p(0.5, -6.0)], st);
            painter.line_segment([p(6.0, -6.0), p(6.0, -0.5)], st);
        }
        Icon::TextBox => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7.0, -6.0), p(7.0, 6.0)),
                CornerRadius::same(1),
                thin,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-3.5, -3.0), p(3.5, -3.0)], st);
            painter.line_segment([p(0.0, -3.0), p(0.0, 3.6)], st);
        }
        Icon::Stamp => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.5, 2.0), p(6.5, 5.5)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-7.0, 7.2), p(7.0, 7.2)], thin);
            painter.line_segment([p(-1.6, 2.0), p(-1.6, -2.5)], st);
            painter.line_segment([p(1.6, 2.0), p(1.6, -2.5)], st);
            painter.circle_stroke(p(0.0, -4.5), 2.6 * u, st);
        }
        Icon::Camera => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7.5, -3.8), p(7.5, 6.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-3.0, -3.8), p(-1.8, -6.0)], st);
            painter.line_segment([p(-1.8, -6.0), p(1.8, -6.0)], st);
            painter.line_segment([p(1.8, -6.0), p(3.0, -3.8)], st);
            painter.circle_stroke(p(0.0, 1.2), 2.8 * u, st);
        }
        Icon::ZoomArea => {
            let dash = |a: egui::Pos2, b: egui::Pos2| {
                painter.add(egui::Shape::dashed_line(&[a, b], thin, 1.8 * u, 1.6 * u));
            };
            dash(p(-7.0, -7.0), p(3.0, -7.0));
            dash(p(-7.0, -7.0), p(-7.0, 3.0));
            dash(p(-7.0, 3.0), p(-3.0, 3.0));
            dash(p(3.0, -7.0), p(3.0, -3.0));
            painter.circle_stroke(p(1.5, 1.5), 3.6 * u, st);
            painter.line_segment([p(4.2, 4.2), p(7.2, 7.2)], st);
        }
        Icon::Paperclip => {
            painter.line_segment([p(2.8, -3.0), p(2.8, 4.0)], st);
            painter.line_segment([p(-2.8, -5.0), p(-2.8, 5.0)], st);
            painter.line_segment([p(0.0, -1.5), p(0.0, 3.0)], st);
            painter.add(egui::Shape::line(
                vec![p(-2.8, -5.0), p(-2.0, -6.8), p(0.0, -7.5), p(2.0, -6.8), p(2.8, -5.0), p(2.8, -3.0)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![p(-2.8, 5.0), p(-1.8, 6.6), p(0.0, 7.2), p(1.8, 6.6), p(2.8, 5.0), p(2.8, 4.0)],
                st,
            ));
        }
        Icon::Layers => {
            for dy in [-3.5_f32, 0.0, 3.5] {
                painter.add(egui::Shape::closed_line(
                    vec![p(0.0, dy - 3.2), p(7.0, dy), p(0.0, dy + 3.2), p(-7.0, dy)],
                    if dy < -1.0 { st } else { thin },
                ));
            }
        }
        Icon::Mail => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7.5, -5.0), p(7.5, 5.0)),
                CornerRadius::same(1),
                st,
                StrokeKind::Middle,
            );
            painter.line_segment([p(-7.5, -5.0), p(0.0, 1.0)], st);
            painter.line_segment([p(0.0, 1.0), p(7.5, -5.0)], st);
        }
        Icon::Reveal => {
            painter.add(egui::Shape::closed_line(
                vec![p(-7.5, -5.5), p(-2.5, -5.5), p(-1.0, -3.8), p(7.5, -3.8), p(7.5, 6.0), p(-7.5, 6.0)],
                st,
            ));
            painter.circle_stroke(p(-0.5, 1.2), 2.2 * u, thin);
            painter.line_segment([p(1.1, 2.8), p(3.2, 4.9)], thin);
        }
        Icon::Comments => {
            painter.add(egui::Shape::closed_line(
                vec![p(-7.0, -6.0), p(7.0, -6.0), p(7.0, 3.0), p(-1.0, 3.0), p(-4.5, 6.5), p(-4.5, 3.0), p(-7.0, 3.0)],
                st,
            ));
            painter.line_segment([p(-4.0, -3.0), p(4.0, -3.0)], thin);
            painter.line_segment([p(-4.0, 0.0), p(2.0, 0.0)], thin);
        }
        Icon::Settings => {
            painter.circle_stroke(c, 2.6 * u, st);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = a.sin_cos();
                painter.line_segment([p(cs * 4.6, sn * 4.6), p(cs * 7.2, sn * 7.2)], st);
            }
            painter.circle_stroke(c, 4.6 * u, thin);
        }
        Icon::Eraser => {
            painter.add(egui::Shape::closed_line(
                vec![p(-7.0, 2.5), p(1.5, -6.0), p(7.0, -0.5), p(1.5, 5.0), p(-1.5, 5.0)],
                st,
            ));
            painter.line_segment([p(-3.0, -1.5), p(3.5, 5.0)], thin);
            painter.line_segment([p(-1.5, 6.8), p(7.0, 6.8)], thin);
        }
        Icon::Eye | Icon::EyeOff => {
            painter.add(egui::Shape::line(
                vec![p(-7.5, 0.0), p(-4.0, -3.8), p(0.0, -5.0), p(4.0, -3.8), p(7.5, 0.0)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![p(-7.5, 0.0), p(-4.0, 3.8), p(0.0, 5.0), p(4.0, 3.8), p(7.5, 0.0)],
                st,
            ));
            painter.circle_stroke(c, 2.2 * u, st);
            if icon == Icon::EyeOff {
                painter.line_segment([p(-6.5, 6.5), p(6.5, -6.5)], st);
            }
        }
    }
}

/// Expose a custom-painted button to screen readers and draw a keyboard focus ring.
pub fn finish_a11y(ui: &Ui, resp: &Response, rect: Rect, label: &str, enabled: bool, accent: Color32) {
    let label = label.to_string();
    resp.widget_info(|| WidgetInfo::labeled(egui::Role::Button, enabled, label.clone()));
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(1.0),
            CornerRadius::same(6),
            Stroke::new(2.0, accent),
            StrokeKind::Outside,
        );
    }
}

pub fn ribbon_button(
    ui: &mut Ui,
    palette: &AppPalette,
    icon: Icon,
    label: &str,
    active: bool,
    enabled: bool,
) -> Response {
    let font = if active {
        font_semibold(12.0)
    } else {
        font_regular(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), palette.text);
    let width = (galley.size().x + 18.0).max(56.0);
    let size = vec2(width, 52.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);

    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        palette.accent_soft
    } else if resp.hovered() {
        palette.hover_fill
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    }
    if active && enabled {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, palette.accent.linear_multiply(0.55)),
            StrokeKind::Inside,
        );
    }

    let fg = if !enabled {
        palette.text_muted.linear_multiply(0.45)
    } else if active {
        palette.accent
    } else {
        palette.text
    };
    let icon_rect = Rect::from_center_size(
        pos2(rect.center().x.round(), (rect.top() + 18.0).round()),
        vec2(20.0, 20.0),
    );
    paint_icon(ui.painter(), icon_rect, icon, fg);
    ui.painter().text(
        pos2(rect.center().x.round(), (rect.bottom() - 10.0).round()),
        Align2::CENTER_CENTER,
        label,
        font,
        fg,
    );
    finish_a11y(ui, &resp, rect, label, enabled, palette.accent);

    resp
}

pub fn icon_button(
    ui: &mut Ui,
    palette: &AppPalette,
    icon: Icon,
    size: f32,
    active: bool,
    enabled: bool,
    tooltip: &str,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(size, size), sense);
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        palette.accent_soft
    } else if resp.hovered() {
        palette.hover_fill
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    }
    let fg = if !enabled {
        palette.text_muted.linear_multiply(0.4)
    } else if active {
        palette.accent
    } else {
        palette.text
    };
    let icon_rect = Rect::from_center_size(rect.center(), vec2(size * 0.62, size * 0.62));
    paint_icon(ui.painter(), icon_rect, icon, fg);
    finish_a11y(ui, &resp, rect, tooltip, enabled, palette.accent);
    if !tooltip.is_empty() {
        resp = resp.on_hover_text(tooltip);
    }
    resp
}

pub fn rail_button(
    ui: &mut Ui,
    palette: &AppPalette,
    icon: Icon,
    tooltip: &str,
    active: bool,
    dot_color: Option<Color32>,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::click());
    if active {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(7), palette.accent_soft);
        let bar = Rect::from_min_max(
            pos2(rect.left() - 2.0, rect.top() + 8.0),
            pos2(rect.left() + 1.5, rect.bottom() - 8.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), palette.accent);
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(7), palette.hover_fill);
    }
    let fg = if active {
        palette.accent
    } else {
        palette.text_muted
    };
    paint_icon(
        ui.painter(),
        Rect::from_center_size(rect.center(), vec2(19.0, 19.0)),
        icon,
        fg,
    );
    if let Some(dot) = dot_color {
        ui.painter()
            .circle_filled(pos2(rect.right() - 8.0, rect.top() + 8.0), 4.0, dot);
    }
    finish_a11y(ui, &resp, rect, tooltip, true, palette.accent);
    resp.on_hover_text(tooltip)
}

pub fn ribbon_divider(ui: &mut Ui, palette: &AppPalette) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 38.0), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(rect.center().x, rect.top() + 4.0),
            pos2(rect.center().x, rect.bottom() - 4.0),
        ],
        Stroke::new(1.0_f32, palette.border),
    );
}
