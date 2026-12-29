use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;

use azahar_engine::Document;
use eframe::egui;

#[derive(Debug, Clone)]
pub struct PrintJobResult {
    pub printed_pages: usize,
    pub error: Option<String>,
    pub cancelled: bool,
}

/// Resolve a print dialog page range into an inclusive 0-based `(start, end)` pair.
///
/// Returns `None` if `page_count == 0`. When `use_range` is `false`, returns
/// `(0, page_count - 1)`. When `use_range` is `true`, swaps if `from_page > to_page`,
/// converts 1-based page numbers to 0-based indices, and clamps cleanly to
/// `0..page_count`.
pub fn resolve_page_range(
    use_range: bool,
    from_page: u16,
    to_page: u16,
    page_count: usize,
) -> Option<(usize, usize)> {
    if page_count == 0 {
        return None;
    }
    let last = page_count - 1;
    if !use_range {
        return Some((0, last));
    }
    let (lo, hi) = if from_page <= to_page {
        (from_page, to_page)
    } else {
        (to_page, from_page)
    };
    let start = (lo as usize).saturating_sub(1).min(last);
    let end = (hi as usize).saturating_sub(1).min(last);
    Some((start.min(end), start.max(end)))
}

/// Compute a centered destination rectangle `(dest_x, dest_y, dest_w, dest_h)`
/// that fits `(page_w, page_h)` inside `(area_w, area_h)` while preserving
/// aspect ratio with no clipping.
pub fn compute_print_fit_rect(
    page_w: u32,
    page_h: u32,
    area_w: i32,
    area_h: i32,
) -> (i32, i32, i32, i32) {
    if page_w == 0 || page_h == 0 || area_w <= 0 || area_h <= 0 {
        return (0, 0, area_w.max(0), area_h.max(0));
    }
    let pw = page_w as f64;
    let ph = page_h as f64;
    let aw = area_w as f64;
    let ah = area_h as f64;
    let scale = (aw / pw).min(ah / ph);
    let dest_w = ((pw * scale).round() as i32).clamp(1, area_w);
    let dest_h = ((ph * scale).round() as i32).clamp(1, area_h);
    let dest_x = (area_w - dest_w) / 2;
    let dest_y = (area_h - dest_h) / 2;
    (dest_x, dest_y, dest_w, dest_h)
}

pub fn spawn_print_dialog(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
    tx: Sender<PrintJobResult>,
    ctx: egui::Context,
) {
    if doc.page_count() == 0 {
        let _ = tx.send(PrintJobResult {
            printed_pages: 0,
            error: Some("empty document".to_string()),
            cancelled: false,
        });
        ctx.request_repaint();
        return;
    }

    let tx_err = tx.clone();
    let ctx_err = ctx.clone();
    let spawn_res = thread::Builder::new()
        .name("azahar-printer".to_string())
        .spawn(move || {
            let result = run_print_job(doc, raw_bytes, title, current_page, extra_rot);
            let _ = tx.send(result);
            ctx.request_repaint();
        });

    if let Err(err) = spawn_res {
        let _ = tx_err.send(PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to start print thread: {err}")),
            cancelled: false,
        });
        ctx_err.request_repaint();
    }
}

#[cfg(target_os = "windows")]
mod win {
    use core::ffi::c_void;
    use core::mem::size_of;
    use core::ptr;
    use std::sync::Arc;

    use azahar_engine::Document;

    use super::{compute_print_fit_rect, resolve_page_range, PrintJobResult};
    use crate::theme::{composite_page_rgba, ReadingMode};

    const PD_ALLPAGES: u32 = 0x0;
    const PD_PAGENUMS: u32 = 0x2;
    const PD_NOSELECTION: u32 = 0x4;
    const PD_RETURNDC: u32 = 0x100;
    const PD_USEDEVMODECOPIESANDCOLLATE: u32 = 0x40000;

    const HORZRES: i32 = 8;
    const VERTRES: i32 = 10;
    const LOGPIXELSX: i32 = 88;
    const LOGPIXELSY: i32 = 90;

    const DIB_RGB_COLORS: u32 = 0;
    const SRCCOPY: u32 = 0x00CC0020;
    const BI_RGB: u32 = 0;

    const MAX_PRINT_DPI: f64 = 300.0;
    const MAX_PRINT_SIDE_PX: f64 = 3600.0;

    #[cfg_attr(target_arch = "x86", repr(C, packed(1)))]
    #[cfg_attr(not(target_arch = "x86"), repr(C))]
    // Win32 ABI fields mirror `<commdlg.h>` `PRINTDLGW` and are read by `comdlg32::PrintDlgW`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct PrintDlgW {
        pub(super) lStructSize: u32,
        pub(super) hwndOwner: *mut c_void,
        pub(super) hDevMode: *mut c_void,
        pub(super) hDevNames: *mut c_void,
        pub(super) hDC: *mut c_void,
        pub(super) Flags: u32,
        pub(super) nFromPage: u16,
        pub(super) nToPage: u16,
        pub(super) nMinPage: u16,
        pub(super) nMaxPage: u16,
        pub(super) nCopies: u16,
        pub(super) hInstance: *mut c_void,
        pub(super) lCustData: isize,
        pub(super) lpfnPrintHook: *mut c_void,
        pub(super) lpfnSetupHook: *mut c_void,
        pub(super) lpPrintTemplateName: *const u16,
        pub(super) lpSetupTemplateName: *const u16,
        pub(super) hPrintTemplate: *mut c_void,
        pub(super) hSetupTemplate: *mut c_void,
    }

    #[repr(C)]
    // Win32 ABI fields mirror `<wingdi.h>` `DOCINFOW` and are read by `gdi32::StartDocW`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct DocInfoW {
        pub(super) cbSize: i32,
        pub(super) lpszDocName: *const u16,
        pub(super) lpszOutput: *const u16,
        pub(super) lpszDatatype: *const u16,
        pub(super) fwType: u32,
    }

    #[repr(C)]
    // Win32 ABI fields mirror `<wingdi.h>` `BITMAPINFOHEADER` and are read by `gdi32::StretchDIBits`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct BitmapInfoHeader {
        pub(super) biSize: u32,
        pub(super) biWidth: i32,
        pub(super) biHeight: i32,
        pub(super) biPlanes: u16,
        pub(super) biBitCount: u16,
        pub(super) biCompression: u32,
        pub(super) biSizeImage: u32,
        pub(super) biXPelsPerMeter: i32,
        pub(super) biYPelsPerMeter: i32,
        pub(super) biClrUsed: u32,
        pub(super) biClrImportant: u32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn PrintDlgW(lppd: *mut PrintDlgW) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn StartDocW(hdc: *mut c_void, lpdi: *const DocInfoW) -> i32;
        fn StartPage(hdc: *mut c_void) -> i32;
        fn EndPage(hdc: *mut c_void) -> i32;
        fn EndDoc(hdc: *mut c_void) -> i32;
        fn AbortDoc(hdc: *mut c_void) -> i32;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn GetDeviceCaps(hdc: *mut c_void, index: i32) -> i32;
        fn StretchDIBits(
            hdc: *mut c_void,
            x_dest: i32,
            y_dest: i32,
            dest_width: i32,
            dest_height: i32,
            x_src: i32,
            y_src: i32,
            src_width: i32,
            src_height: i32,
            lp_bits: *const c_void,
            lpbmi: *const BitmapInfoHeader,
            i_usage: u32,
            rop: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }

    fn free_dev_handles(h_dev_mode: *mut c_void, h_dev_names: *mut c_void) {
        if !h_dev_mode.is_null() {
            // SAFETY: `h_dev_mode` is a non-null global handle returned by `PrintDlgW` and freed once.
            unsafe {
                GlobalFree(h_dev_mode);
            }
        }
        if !h_dev_names.is_null() {
            // SAFETY: `h_dev_names` is a non-null global handle returned by `PrintDlgW` and freed once.
            unsafe {
                GlobalFree(h_dev_names);
            }
        }
    }

    fn cleanup_dc_and_handles(
        hdc: *mut c_void,
        h_dev_mode: *mut c_void,
        h_dev_names: *mut c_void,
    ) {
        if !hdc.is_null() {
            // SAFETY: `hdc` is a valid printer DC returned by `PrintDlgW` and deleted once.
            unsafe {
                DeleteDC(hdc);
            }
        }
        free_dev_handles(h_dev_mode, h_dev_names);
    }

    fn abort_and_cleanup(
        hdc: *mut c_void,
        h_dev_mode: *mut c_void,
        h_dev_names: *mut c_void,
        msg: String,
    ) -> PrintJobResult {
        // SAFETY: `hdc` is an active printer DC with a started document.
        unsafe {
            AbortDoc(hdc);
        }
        cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
        PrintJobResult {
            printed_pages: 0,
            error: Some(msg),
            cancelled: false,
        }
    }

    pub(super) fn run_print_job(
        doc: Arc<Document>,
        raw_bytes: Vec<u8>,
        title: String,
        current_page: usize,
        extra_rot: i32,
    ) -> PrintJobResult {
        let _ = raw_bytes;
        let page_count = doc.page_count();
        if page_count == 0 {
            return PrintJobResult {
                printed_pages: 0,
                error: Some("empty document".to_string()),
                cancelled: false,
            };
        }

        let max_p = page_count.min(u16::MAX as usize) as u16;
        let initial_from = current_page.saturating_add(1).clamp(1, max_p as usize) as u16;

        let mut pd = PrintDlgW {
            lStructSize: size_of::<PrintDlgW>() as u32,
            hwndOwner: ptr::null_mut(),
            hDevMode: ptr::null_mut(),
            hDevNames: ptr::null_mut(),
            hDC: ptr::null_mut(),
            Flags: PD_ALLPAGES | PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE | PD_NOSELECTION,
            nFromPage: initial_from,
            nToPage: max_p,
            nMinPage: 1,
            nMaxPage: max_p,
            nCopies: 1,
            hInstance: ptr::null_mut(),
            lCustData: 0,
            lpfnPrintHook: ptr::null_mut(),
            lpfnSetupHook: ptr::null_mut(),
            lpPrintTemplateName: ptr::null(),
            lpSetupTemplateName: ptr::null(),
            hPrintTemplate: ptr::null_mut(),
            hSetupTemplate: ptr::null_mut(),
        };

        // SAFETY: `pd` is fully initialized with the exact ABI layout and size expected by `PrintDlgW`.
        let dlg_ok = unsafe { PrintDlgW(&mut pd) };
        let h_dev_mode = pd.hDevMode;
        let h_dev_names = pd.hDevNames;
        let hdc = pd.hDC;

        if dlg_ok == 0 {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: None,
                cancelled: true,
            };
        }

        if hdc.is_null() {
            free_dev_handles(h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("PrintDlgW returned a null device context".to_string()),
                cancelled: false,
            };
        }

        let use_range = (pd.Flags & PD_PAGENUMS) != 0;
        let Some((start_idx, end_idx)) =
            resolve_page_range(use_range, pd.nFromPage, pd.nToPage, page_count)
        else {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("empty document".to_string()),
                cancelled: false,
            };
        };

        let doc_name_w: Vec<u16> = title
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(core::iter::once(0))
            .collect();

        let doc_info = DocInfoW {
            cbSize: size_of::<DocInfoW>() as i32,
            lpszDocName: doc_name_w.as_ptr(),
            lpszOutput: ptr::null(),
            lpszDatatype: ptr::null(),
            fwType: 0,
        };

        // SAFETY: `hdc` is a valid printer DC and `doc_info` points to a NUL-terminated UTF-16 buffer valid for the call.
        let job_id = unsafe { StartDocW(hdc, &doc_info) };
        if job_id <= 0 {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("StartDocW failed".to_string()),
                cancelled: false,
            };
        }

        let norm_rot = ((extra_rot % 360) + 360) % 360;
        let mut printed_pages = 0usize;

        for page_idx in start_idx..=end_idx {
            // SAFETY: `hdc` has an active print job started by `StartDocW`.
            if unsafe { StartPage(hdc) } <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("StartPage failed on page {}", page_idx + 1),
                );
            }

            // SAFETY: `hdc` is a valid printer DC.
            let (horz_res, vert_res, dpi_x, dpi_y) = unsafe {
                (
                    GetDeviceCaps(hdc, HORZRES),
                    GetDeviceCaps(hdc, VERTRES),
                    GetDeviceCaps(hdc, LOGPIXELSX),
                    GetDeviceCaps(hdc, LOGPIXELSY),
                )
            };

            if horz_res <= 0 || vert_res <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    "printer reported invalid printable dimensions".to_string(),
                );
            }

            let entry = match doc.page_info(page_idx) {
                Ok(e) => e,
                Err(err) => {
                    return abort_and_cleanup(
                        hdc,
                        h_dev_mode,
                        h_dev_names,
                        format!("failed to read page {}: {err}", page_idx + 1),
                    );
                }
            };

            let (raw_w_pt, raw_h_pt) = entry.size_pt();
            let (w_pt, h_pt) = if norm_rot == 90 || norm_rot == 270 {
                (raw_h_pt, raw_w_pt)
            } else {
                (raw_w_pt, raw_h_pt)
            };

            let target_dpi = if dpi_x > 0 || dpi_y > 0 {
                (dpi_x.max(dpi_y) as f64).clamp(72.0, MAX_PRINT_DPI)
            } else {
                MAX_PRINT_DPI
            };
            let desired_w_px = w_pt * target_dpi / 72.0;
            let desired_h_px = h_pt * target_dpi / 72.0;
            let max_side = desired_w_px
                .max(desired_h_px)
                .round()
                .clamp(1.0, MAX_PRINT_SIDE_PX) as u32;
            let (wpx, hpx) = azahar_engine::fit_dimensions(w_pt, h_pt, max_side);

            let pix = match doc.render_page_size(page_idx, wpx, hpx, extra_rot) {
                Ok(p) => p,
                Err(err) => {
                    return abort_and_cleanup(
                        hdc,
                        h_dev_mode,
                        h_dev_names,
                        format!("failed to render page {}: {err}", page_idx + 1),
                    );
                }
            };

            if pix.width == 0 || pix.height == 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("rendered empty image for page {}", page_idx + 1),
                );
            }

            let mut bgra = composite_page_rgba(&pix.data, ReadingMode::Day);
            let expected_len = (pix.width as usize)
                .saturating_mul(pix.height as usize)
                .saturating_mul(4);
            if bgra.len() < expected_len {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("rendered buffer truncated for page {}", page_idx + 1),
                );
            }
            for px in bgra.chunks_exact_mut(4) {
                px.swap(0, 2);
            }

            let bmi = BitmapInfoHeader {
                biSize: size_of::<BitmapInfoHeader>() as u32,
                biWidth: pix.width as i32,
                biHeight: -(pix.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: u32::try_from(bgra.len()).unwrap_or(0),
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };

            let (dest_x, dest_y, dest_w, dest_h) =
                compute_print_fit_rect(pix.width, pix.height, horz_res, vert_res);

            // SAFETY: `hdc` is active after `StartPage`, `bgra` holds at least `pix.width * pix.height * 4`
            // bytes of 32-bpp BGRA pixels matching the top-down `BitmapInfoHeader` descriptor.
            let drawn = unsafe {
                StretchDIBits(
                    hdc,
                    dest_x,
                    dest_y,
                    dest_w,
                    dest_h,
                    0,
                    0,
                    pix.width as i32,
                    pix.height as i32,
                    bgra.as_ptr() as *const c_void,
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if drawn <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("StretchDIBits failed on page {}", page_idx + 1),
                );
            }

            // SAFETY: `hdc` has an open page started by `StartPage`.
            if unsafe { EndPage(hdc) } <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("EndPage failed on page {}", page_idx + 1),
                );
            }

            printed_pages += 1;
        }

        // SAFETY: `hdc` has an active print job with all pages ended cleanly.
        let end_res = unsafe { EndDoc(hdc) };
        cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);

        if end_res <= 0 {
            return PrintJobResult {
                printed_pages: 0,
                error: Some("EndDoc failed".to_string()),
                cancelled: false,
            };
        }

        PrintJobResult {
            printed_pages,
            error: None,
            cancelled: false,
        }
    }
}

#[cfg(target_os = "windows")]
fn run_print_job(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
) -> PrintJobResult {
    win::run_print_job(doc, raw_bytes, title, current_page, extra_rot)
}

#[cfg(not(target_os = "windows"))]
fn run_print_job(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
) -> PrintJobResult {
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Write};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    let _ = (title, current_page, extra_rot);
    let page_count = doc.page_count();
    if page_count == 0 {
        return PrintJobResult {
            printed_pages: 0,
            error: Some("empty document".to_string()),
            cancelled: false,
        };
    }

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = std::env::temp_dir().join(format!(
        "azahar-print-{}-{nanos}-{seq}.pdf",
        std::process::id()
    ));

    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut file| file.write_all(&raw_bytes));
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to write temporary print file: {err}")),
            cancelled: false,
        };
    }

    let status_res = match Command::new("lp").arg(&tmp_path).status() {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            Command::new("lpr").arg(&tmp_path).status()
        }
        other => other,
    };

    let _ = std::fs::remove_file(&tmp_path);

    match status_res {
        Ok(status) if status.success() => PrintJobResult {
            printed_pages: page_count,
            error: None,
            cancelled: false,
        },
        Ok(status) => PrintJobResult {
            printed_pages: 0,
            error: Some(format!("print command exited with status {status}")),
            cancelled: false,
        },
        Err(err) => PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to launch print command: {err}")),
            cancelled: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_page_range_handles_all_and_clamped_ranges() {
        assert_eq!(resolve_page_range(false, 1, 1, 0), None);
        assert_eq!(resolve_page_range(true, 1, 3, 0), None);

        assert_eq!(resolve_page_range(false, 3, 4, 5), Some((0, 4)));
        assert_eq!(resolve_page_range(true, 2, 4, 5), Some((1, 3)));
        assert_eq!(resolve_page_range(true, 4, 2, 5), Some((1, 3)));
        assert_eq!(resolve_page_range(true, 0, 99, 5), Some((0, 4)));
        assert_eq!(resolve_page_range(true, 10, 20, 5), Some((4, 4)));
        assert_eq!(resolve_page_range(true, 1, 1, 1), Some((0, 0)));
    }

    #[test]
    fn compute_print_fit_rect_centers_portrait_and_landscape() {
        // Portrait page inside landscape area.
        assert_eq!(compute_print_fit_rect(600, 800, 1000, 800), (200, 0, 600, 800));
        // Landscape page inside portrait area.
        assert_eq!(compute_print_fit_rect(800, 600, 800, 1000), (0, 200, 800, 600));
        // Exact aspect match fills the entire printable area.
        assert_eq!(compute_print_fit_rect(300, 400, 600, 800), (0, 0, 600, 800));
        // Degenerate inputs never panic or produce negative sizes.
        assert_eq!(compute_print_fit_rect(0, 800, 600, 800), (0, 0, 600, 800));
        assert_eq!(compute_print_fit_rect(600, 800, 0, 800), (0, 0, 0, 800));
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[test]
    fn windows_print_struct_layouts_match_abi() {
        use core::mem::{offset_of, size_of};

        use super::win::{BitmapInfoHeader, DocInfoW, PrintDlgW};

        assert_eq!(size_of::<PrintDlgW>(), 120);
        assert_eq!(offset_of!(PrintDlgW, lStructSize), 0);
        assert_eq!(offset_of!(PrintDlgW, hwndOwner), 8);
        assert_eq!(offset_of!(PrintDlgW, hDevMode), 16);
        assert_eq!(offset_of!(PrintDlgW, hDevNames), 24);
        assert_eq!(offset_of!(PrintDlgW, hDC), 32);
        assert_eq!(offset_of!(PrintDlgW, Flags), 40);
        assert_eq!(offset_of!(PrintDlgW, nFromPage), 44);
        assert_eq!(offset_of!(PrintDlgW, nToPage), 46);
        assert_eq!(offset_of!(PrintDlgW, nMinPage), 48);
        assert_eq!(offset_of!(PrintDlgW, nMaxPage), 50);
        assert_eq!(offset_of!(PrintDlgW, nCopies), 52);

        assert_eq!(size_of::<DocInfoW>(), 40);
        assert_eq!(offset_of!(DocInfoW, cbSize), 0);
        assert_eq!(offset_of!(DocInfoW, lpszDocName), 8);
        assert_eq!(offset_of!(DocInfoW, lpszOutput), 16);
        assert_eq!(offset_of!(DocInfoW, lpszDatatype), 24);
        assert_eq!(offset_of!(DocInfoW, fwType), 32);

        assert_eq!(size_of::<BitmapInfoHeader>(), 40);
        assert_eq!(offset_of!(BitmapInfoHeader, biSize), 0);
        assert_eq!(offset_of!(BitmapInfoHeader, biWidth), 4);
        assert_eq!(offset_of!(BitmapInfoHeader, biHeight), 8);
        assert_eq!(offset_of!(BitmapInfoHeader, biPlanes), 12);
        assert_eq!(offset_of!(BitmapInfoHeader, biBitCount), 14);
        assert_eq!(offset_of!(BitmapInfoHeader, biCompression), 16);
        assert_eq!(offset_of!(BitmapInfoHeader, biSizeImage), 20);
    }
}
