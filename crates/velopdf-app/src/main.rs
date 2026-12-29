#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bottom_bar;
mod document_tab;
mod home;
mod icons;
mod outline;
mod recent;
mod ribbon;
mod sidebar;
mod sign_dialog;
mod theme;
mod viewport;

use std::path::PathBuf;

use app::AzaharPdfApp;
use eframe::egui;

pub(crate) const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

fn main() -> eframe::Result<()> {
    let initial_pdf = std::env::args().nth(1).map(PathBuf::from);
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Azahar PDF Reader")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([800.0, 540.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        dithering: false,
        multisampling: 0,
        ..Default::default()
    };

    eframe::run_native(
        "Azahar PDF Reader",
        options,
        Box::new(move |cc| Ok(Box::new(AzaharPdfApp::new(cc, initial_pdf)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use theme::{composite_page_rgba, ReadingMode};
    use velopdf_engine::Document;

    #[test]
    fn embedded_app_icon_decodes_cleanly() {
        let icon = eframe::icon_data::from_png_bytes(APP_ICON_PNG)
            .expect("embedded icon-256.png should decode cleanly");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn reading_mode_composites_over_paper_correctly() {
        // One transparent pixel + one solid black pixel
        let raw = [0, 0, 0, 0, 0, 0, 0, 255];

        let day = composite_page_rgba(&raw, ReadingMode::Day);
        assert_eq!(&day[0..4], &[255, 255, 255, 255]);
        assert_eq!(&day[4..8], &[0, 0, 0, 255]);

        let eye = composite_page_rgba(&raw, ReadingMode::EyeProtection);
        assert_eq!(&eye[0..4], &[204, 232, 207, 255]);
        assert_eq!(&eye[4..8], &[0, 0, 0, 255]);

        let parch = composite_page_rgba(&raw, ReadingMode::Parchment);
        assert_eq!(&parch[0..4], &[245, 236, 215, 255]);
        assert_eq!(&parch[4..8], &[0, 0, 0, 255]);

        let night = composite_page_rgba(&raw, ReadingMode::Night);
        // Transparent (white paper) becomes dark bg; black ink becomes bright text
        assert!(night[0] < 50 && night[1] < 50 && night[2] < 50 && night[3] == 255);
        assert!(night[4] > 200 && night[5] > 200 && night[6] > 200 && night[7] == 255);
    }

    #[test]
    fn extract_outline_handles_simple_pdf() {
        let pdf = velopdf_engine::build_simple_pdf(200.0, 200.0, b"");
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let items = outline::extract_outline(&doc);
        assert!(items.is_empty());
    }

    #[test]
    fn recent_files_dedup_and_cap() {
        let mut rf = recent::RecentFiles::default();
        for i in 0..20 {
            let p = PathBuf::from(format!("C:\\docs\\file_{i}.pdf"));
            rf.record_no_save(&p, i + 1, (i as u64) * 100);
        }
        assert_eq!(rf.entries.len(), recent::MAX_RECENT_FILES);
        assert_eq!(rf.entries[0].file_name, "file_19.pdf");

        let dup = PathBuf::from("C:\\docs\\file_15.pdf");
        rf.record_no_save(&dup, 42, 9999);
        assert_eq!(rf.entries.len(), recent::MAX_RECENT_FILES);
        assert_eq!(rf.entries[0].file_name, "file_15.pdf");
        assert_eq!(rf.entries[0].page_count, 42);
    }

    #[test]
    fn native_fonts_load_into_definitions() {
        let defs = theme::build_font_definitions();
        let semi_family = egui::FontFamily::Name(std::sync::Arc::from(theme::FONT_SEMIBOLD));
        assert!(
            defs.families.contains_key(&semi_family),
            "semibold font family should be registered"
        );
        #[cfg(target_os = "windows")]
        {
            let win_dir = std::env::var_os("WINDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            if win_dir.join("Fonts").join("segoeui.ttf").exists() {
                let data = defs
                    .font_data
                    .get("azahar_ui_regular")
                    .expect("azahar_ui_regular should be loaded");
                assert_eq!(data.tweak.hinting, Some(true));
                assert_eq!(data.tweak.subpixel_binning, Some(false));
            }
            if win_dir.join("Fonts").join("seguisb.ttf").exists() {
                let data = defs
                    .font_data
                    .get("azahar_ui_semibold")
                    .expect("azahar_ui_semibold should be loaded");
                assert_eq!(data.tweak.hinting, Some(true));
                assert_eq!(data.tweak.subpixel_binning, Some(false));
            }
        }
    }

    #[test]
    fn long_tab_title_truncates_to_single_line_with_ellipsis() {
        let ctx = egui::Context::default();
        theme::configure_fonts(&ctx);
        let _ = theme::apply_theme(&ctx, false);

        let mut job = egui::text::LayoutJob::single_section(
            "Martin_Jacques_-__8203_When_China_Rules_the_World.pdf".to_string(),
            egui::TextFormat::simple(theme::font_semibold(13.0), egui::Color32::BLACK),
        );
        job.wrap = egui::text::TextWrapping {
            max_width: 140.0,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };

        let mut row_count = 0;
        let mut elided = false;
        let mut width = 0.0_f32;
        let mut text = String::new();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let galley = ui.painter().layout_job(job.clone());
            row_count = galley.rows.len();
            elided = galley.elided;
            width = galley.size().x;
            text = galley.rows[0].text().to_string();
        });
        out.textures_delta.clear();

        assert_eq!(row_count, 1, "tab title must stay on a single row");
        assert!(elided, "long tab title should be elided");
        assert!(
            width <= 141.0,
            "truncated tab title width {width} should fit inside 140px budget"
        );
        assert!(
            text.ends_with('…'),
            "truncated tab title should end with ellipsis, got {text:?}"
        );
    }
}
