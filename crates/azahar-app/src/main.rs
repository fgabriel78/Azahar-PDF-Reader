#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bottom_bar;
mod confirm_dialog;
mod document_tab;
mod file_watch;
mod home;
mod icons;
#[cfg(target_os = "macos")]
mod macos_open;
mod os_integration;
mod outline;
mod password_dialog;
mod prefs;
mod print;
mod recent;
mod ribbon;
mod shortcuts;
mod sidebar;
mod settings_dialog;
mod sig_trust_ui;
mod sign_dialog;
mod single_instance;
mod system_actions;
mod theme;
mod trust_check;
mod trust_dialog;
mod viewport;

use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

use app::AzaharPdfApp;
use eframe::egui;

pub(crate) const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

const DEFAULT_INNER_W: f32 = 1280.0;
const DEFAULT_INNER_H: f32 = 820.0;
const MIN_INNER_W: f32 = 800.0;
const MIN_INNER_H: f32 = 540.0;

#[allow(dead_code)]
fn compute_centered_rect(
    work_left: f32,
    work_top: f32,
    work_w: f32,
    work_h: f32,
    side_frame: f32,
    top_frame: f32,
) -> ([f32; 2], [f32; 2]) {
    let inner_w = DEFAULT_INNER_W
        .min((work_w - side_frame * 2.0 - 24.0).max(MIN_INNER_W))
        .round();
    let inner_h = DEFAULT_INNER_H
        .min((work_h - top_frame - 24.0).max(MIN_INNER_H))
        .round();

    let outer_w = inner_w + side_frame * 2.0;
    let visible_h = inner_h + top_frame + 1.0;

    let x = (work_left + ((work_w - outer_w) * 0.5).max(0.0)).round();
    let y = (work_top + ((work_h - visible_h) * 0.5).max(0.0)).round();
    ([inner_w, inner_h], [x, y])
}

#[cfg(target_os = "windows")]
fn compute_initial_window_geometry() -> ([f32; 2], Option<[f32; 2]>) {
    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut Rect,
            f_win_ini: u32,
        ) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn GetDC(hwnd: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn ReleaseDC(hwnd: *mut core::ffi::c_void, hdc: *mut core::ffi::c_void) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetDeviceCaps(hdc: *mut core::ffi::c_void, index: i32) -> i32;
    }

    const SPI_GETWORKAREA: u32 = 0x0030;
    const SM_CYCAPTION: i32 = 4;
    const SM_CXSIZEFRAME: i32 = 32;
    const SM_CYSIZEFRAME: i32 = 33;
    const SM_CXPADDEDBORDER: i32 = 92;
    const LOGPIXELSX: i32 = 88;

    let mut rect = Rect::default();
    // SAFETY: Valid Win32 queries with properly initialized stack pointers and matched GetDC/ReleaseDC.
    let (ok, scale, side_frame, top_frame) = unsafe {
        let ok = SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect, 0) != 0;
        let hdc = GetDC(core::ptr::null_mut());
        let dpi = if !hdc.is_null() {
            let d = GetDeviceCaps(hdc, LOGPIXELSX);
            ReleaseDC(core::ptr::null_mut(), hdc);
            d
        } else {
            96
        };
        let scale = (dpi as f32 / 96.0).max(1.0);
        let padded = GetSystemMetrics(SM_CXPADDEDBORDER);
        let cx_frame = GetSystemMetrics(SM_CXSIZEFRAME) + padded;
        let cy_frame = GetSystemMetrics(SM_CYSIZEFRAME) + padded;
        let cy_caption = GetSystemMetrics(SM_CYCAPTION);
        let side_frame = cx_frame as f32 / scale;
        let top_frame = (cy_caption + cy_frame) as f32 / scale;
        (ok, scale, side_frame, top_frame)
    };

    if !ok || rect.right <= rect.left || rect.bottom <= rect.top {
        return ([DEFAULT_INNER_W, DEFAULT_INNER_H], None);
    }

    let work_left = rect.left as f32 / scale;
    let work_top = rect.top as f32 / scale;
    let work_w = (rect.right - rect.left) as f32 / scale;
    let work_h = (rect.bottom - rect.top) as f32 / scale;

    let (inner, pos) =
        compute_centered_rect(work_left, work_top, work_w, work_h, side_frame, top_frame);
    (inner, Some(pos))
}

#[cfg(not(target_os = "windows"))]
fn compute_initial_window_geometry() -> ([f32; 2], Option<[f32; 2]>) {
    ([DEFAULT_INNER_W, DEFAULT_INNER_H], None)
}

/// Set on a relaunched child so it never collects Apple Events (and cannot loop).
#[cfg(target_os = "macos")]
const MACOS_NO_COLLECT_ENV: &str = "AZAHAR_SKIP_LAUNCH_DOCUMENTS";

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--register") {
        match os_integration::register_pdf_handler() {
            Ok(()) => println!("Registered Azahar PDF Reader as a PDF handler."),
            Err(e) => {
                eprintln!("Failed to register Azahar PDF Reader: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--unregister") {
        match os_integration::unregister_pdf_handler() {
            Ok(()) => println!("Unregistered Azahar PDF Reader as a PDF handler."),
            Err(e) => {
                eprintln!("Failed to unregister Azahar PDF Reader: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    let pdfs: Vec<PathBuf> = args
        .into_iter()
        .filter(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .collect();
    // Finder sends documents as an Apple Event instead of arguments. If another instance is
    // running, this process exits without starting winit, so receive them here first.
    #[cfg(target_os = "macos")]
    if pdfs.is_empty()
        && std::env::var_os(MACOS_NO_COLLECT_ENV).is_none()
        && single_instance::existing_instance_alive()
    {
        let docs = macos_open::collect_launch_documents(std::time::Duration::from_secs(2));
        let forwarded = if docs.is_empty() {
            single_instance::try_forward_to_existing(None)
        } else {
            docs.iter()
                .all(|p| single_instance::try_forward_to_existing(Some(p)))
        };
        if forwarded {
            return Ok(());
        }
        // AppKit has already finished launching in this process, so winit cannot start
        // here; open the documents in a fresh copy instead.
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .args(&docs)
                .env(MACOS_NO_COLLECT_ENV, "1")
                .spawn();
        }
        return Ok(());
    }
    let forwarded = if pdfs.is_empty() {
        single_instance::try_forward_to_existing(None)
    } else {
        pdfs.iter()
            .all(|p| single_instance::try_forward_to_existing(Some(p)))
    };
    if forwarded {
        return Ok(());
    }
    let mut pdfs = pdfs.into_iter();
    let initial_pdf = pdfs.next();
    let (ipc_tx, ipc_rx) = mpsc::channel::<Option<PathBuf>>();
    for extra in pdfs {
        let _ = ipc_tx.send(Some(extra));
    }
    let wake_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    #[cfg(target_os = "macos")]
    macos_open::install(ipc_tx.clone(), Arc::clone(&wake_ctx));
    let _single_instance = single_instance::SingleInstanceServer::start(ipc_tx, Arc::clone(&wake_ctx));

    let (inner_size, initial_pos) = compute_initial_window_geometry();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Azahar PDF Reader")
        .with_inner_size(inner_size)
        .with_min_inner_size([MIN_INNER_W, MIN_INNER_H]);
    if let Some(pos) = initial_pos {
        viewport = viewport.with_position(pos);
    }
    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        centered: initial_pos.is_none(),
        persist_window: false,
        dithering: false,
        multisampling: 0,
        ..Default::default()
    };

    eframe::run_native(
        "Azahar PDF Reader",
        options,
        Box::new(move |cc| Ok(Box::new(AzaharPdfApp::new(cc, initial_pdf, ipc_rx, wake_ctx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use theme::{composite_page_rgba, ReadingMode};
    use azahar_engine::Document;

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
        let pdf = azahar_engine::build_simple_pdf(200.0, 200.0, b"");
        let doc = Document::from_bytes(Arc::new(pdf)).unwrap();
        let items = outline::extract_outline(&doc);
        assert!(items.is_empty());
    }

    fn test_tab(page_count: usize) -> document_tab::DocTab {
        let pdf = azahar_engine::build_simple_pdf(200.0, 200.0, b"");
        let doc = Arc::new(Document::from_bytes(Arc::new(pdf.clone())).unwrap());
        let mut tab =
            document_tab::DocTab::new(1, None, "t".into(), pdf, doc, Vec::new(), None);
        tab.page_count = page_count;
        tab
    }

    #[test]
    fn navigation_history_back_and_forward() {
        let mut tab = test_tab(10);
        tab.jump_to_page(4);
        tab.jump_to_page(7);
        tab.go_to_page(8); // sequential navigation is not recorded
        assert_eq!(tab.nav_back, vec![0, 4]);

        tab.go_back();
        assert_eq!(tab.current_page, 4);
        tab.go_back();
        assert_eq!(tab.current_page, 0);
        assert!(!tab.can_go_back());
        tab.go_forward();
        assert_eq!(tab.current_page, 4);
        assert!(tab.can_go_forward());

        // A new jump discards the forward stack.
        tab.jump_to_page(2);
        assert!(!tab.can_go_forward());
        tab.go_back();
        assert_eq!(tab.current_page, 4);
    }

    #[test]
    fn page_input_resolves_labels_then_numbers() {
        let mut tab = test_tab(4);
        tab.page_labels = Some(vec!["i".into(), "ii".into(), "1".into(), "A-1".into()]);
        assert_eq!(tab.resolve_page_input("ii"), Some(1));
        assert_eq!(tab.resolve_page_input("a-1"), Some(3));
        assert_eq!(tab.resolve_page_input(" 1 "), Some(2)); // label wins over physical number
        assert_eq!(tab.resolve_page_input("4"), Some(3));
        assert_eq!(tab.resolve_page_input("9"), None);
        assert_eq!(tab.page_label(0), "i");
    }

    #[test]
    fn recent_files_dedup_and_cap() {
        let mut rf = recent::RecentFiles::default();
        for i in 0..20 {
            let p = PathBuf::from("docs").join(format!("file_{i}.pdf"));
            rf.record_no_save(&p, i + 1, (i as u64) * 100);
        }
        assert_eq!(rf.entries.len(), recent::MAX_RECENT_FILES);
        assert_eq!(rf.entries[0].file_name, "file_19.pdf");

        let dup = PathBuf::from("docs").join("file_15.pdf");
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
        let _ = theme::apply_theme(&ctx, false, false);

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

    #[test]
    fn centered_window_fits_inside_work_area() {
        // Windows 11 1920x1080 @ 96 DPI with 48px taskbar -> work area 1920x1032
        let ([iw, ih], [x, y]) = compute_centered_rect(0.0, 0.0, 1920.0, 1032.0, 8.0, 31.0);
        assert_eq!((iw, ih), (1280.0, 820.0));
        assert_eq!((x, y), (312.0, 90.0));
        let top_margin = y;
        let bottom_margin = 1032.0 - (y + ih + 31.0 + 1.0);
        assert_eq!(top_margin, bottom_margin);

        // Smaller laptop work area 1366x728 -> clamps cleanly inside
        let ([sw, sh], [sx, sy]) = compute_centered_rect(0.0, 0.0, 1366.0, 728.0, 8.0, 31.0);
        assert!(sw <= 1366.0 - 16.0);
        assert!(sh <= 728.0 - 31.0);
        assert!(sx >= 0.0 && sy >= 0.0);
        assert!(sy + sh + 31.0 + 1.0 <= 728.0);
    }

    #[test]
    fn windows_open_command_strips_verbatim_prefix() {
        let p = std::path::Path::new(r"\\?\C:\Program Files\Azahar\azahar-pdf-reader.exe");
        assert_eq!(
            os_integration::format_windows_open_command(p),
            "\"C:\\Program Files\\Azahar\\azahar-pdf-reader.exe\" \"%1\""
        );
    }

    #[test]
    fn linux_desktop_entry_declares_pdf_mime() {
        let entry = os_integration::build_linux_desktop_entry(std::path::Path::new(
            "/opt/azahar/azahar-pdf-reader",
        ));
        assert!(entry.contains("Name=Azahar PDF Reader"));
        assert!(entry.contains("Exec=\"/opt/azahar/azahar-pdf-reader\" %f"));
        assert!(entry.contains("MimeType=application/pdf;"));
        assert!(entry.contains("Icon=azahar-pdf-reader"));
    }

    #[test]
    fn macos_info_plist_declares_pdf_uti() {
        let plist = os_integration::build_macos_info_plist("0.3.0");
        assert!(plist.contains("<string>Azahar PDF Reader</string>"));
        assert!(plist.contains("<string>com.adobe.pdf</string>"));
        assert!(plist.contains("<string>pdf</string>"));
        assert!(plist.contains("<string>0.3.0</string>"));
    }
}
