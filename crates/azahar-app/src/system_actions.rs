//! Hand-offs to the operating system: web links, opening files, revealing them in the file
//! manager and composing an e-mail with a file attached.

use std::path::Path;

/// Only web and mail links are ever passed to the OS.
pub fn is_safe_uri(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

pub fn open_uri(url: &str) {
    if !is_safe_uri(url) {
        return;
    }
    shell_open(url.trim());
}

/// Open a local file with its default application.
pub fn open_path(path: &Path) {
    shell_open(&path.to_string_lossy());
}

#[cfg(target_os = "windows")]
fn wide(s: &str) -> Vec<u16> {
    s.chars()
        .filter(|&c| c != '\0')
        .chain(std::iter::once('\0'))
        .collect::<String>()
        .encode_utf16()
        .collect()
}

fn shell_open(target: &str) {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut core::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let op = wide("open");
        let target = wide(target);
        // SAFETY: Both strings are valid NUL-terminated UTF-16 buffers outliving the call.
        unsafe {
            ShellExecuteW(
                core::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                core::ptr::null(),
                core::ptr::null(),
                1, // SW_SHOWNORMAL
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(target).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

/// Show `path` selected in Finder / Explorer / the desktop file manager.
pub fn reveal_in_folder(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // explorer needs the quoted path glued to `/select,`.
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let uri = format!("file://{}", path.display());
        let selected = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
            ])
            .arg(format!("array:string:{uri}"))
            .arg("string:")
            .output()
            .is_ok_and(|out| out.status.success());
        if selected {
            return Ok(());
        }
        let parent = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Open a new message in the default mail client with `path` attached.
pub fn email_file(path: &Path, subject: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = subject;
        email_file_macos(path)
    }
    #[cfg(target_os = "windows")]
    {
        email_file_windows(path, subject)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-email")
            .arg("--subject")
            .arg(subject)
            .arg("--attach")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
fn email_file_macos(path: &Path) -> Result<(), String> {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSSharingService, NSSharingServiceNameComposeEmail};
    use objc2_foundation::{NSArray, NSString, NSURL};

    let path_str = NSString::from_str(&path.to_string_lossy());
    let url = NSURL::fileURLWithPath(&path_str);
    // SAFETY: The static is provided by AppKit and valid for the process lifetime.
    let name = unsafe { NSSharingServiceNameComposeEmail };
    let Some(service) = NSSharingService::sharingServiceNamed(name) else {
        return Err("no e-mail sharing service".to_string());
    };
    let item: Retained<AnyObject> = url.into();
    let items = NSArray::from_retained_slice(&[item]);
    // SAFETY: The array holds an NSURL, a documented item type for the compose-email service;
    // this runs on the main (UI) thread as AppKit requires.
    unsafe {
        if !service.canPerformWithItems(Some(&items)) {
            return Err("the mail service cannot attach this file".to_string());
        }
        service.performWithItems(&items);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn email_file_windows(path: &Path, subject: &str) -> Result<(), String> {
    use core::ffi::c_void;

    #[repr(C)]
    struct MapiFileDescW {
        ul_reserved: u32,
        fl_flags: u32,
        n_position: u32,
        lpsz_path_name: *const u16,
        lpsz_file_name: *const u16,
        lp_file_type: *const c_void,
    }
    #[repr(C)]
    struct MapiMessageW {
        ul_reserved: u32,
        lpsz_subject: *const u16,
        lpsz_note_text: *const u16,
        lpsz_message_type: *const u16,
        lpsz_date_received: *const u16,
        lpsz_conversation_id: *const u16,
        fl_flags: u32,
        lp_originator: *const c_void,
        n_recip_count: u32,
        lp_recips: *const c_void,
        n_file_count: u32,
        lp_files: *const MapiFileDescW,
    }
    type SendMailW = unsafe extern "system" fn(usize, usize, *const MapiMessageW, u32, u32) -> u32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    const MAPI_LOGON_UI: u32 = 0x1;
    const MAPI_DIALOG: u32 = 0x8;

    let path_w = wide(&path.to_string_lossy());
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let subject = subject.to_string();
    // Simple MAPI shows a modal compose window and blocks, so run it off the UI thread.
    std::thread::Builder::new()
        .name("azahar-mapi".to_string())
        .spawn(move || {
            let lib = wide("mapi32.dll");
            let name_w = wide(&file_name);
            let subject_w = wide(&subject);
            // SAFETY: Plain Win32 calls with NUL-terminated buffers that outlive them; the
            // function pointer type matches the documented MAPISendMailW signature.
            unsafe {
                let module = LoadLibraryW(lib.as_ptr());
                if module.is_null() {
                    return;
                }
                let proc_addr = GetProcAddress(module, b"MAPISendMailW\0".as_ptr());
                if proc_addr.is_null() {
                    return;
                }
                let send: SendMailW = core::mem::transmute(proc_addr);
                let file = MapiFileDescW {
                    ul_reserved: 0,
                    fl_flags: 0,
                    n_position: u32::MAX,
                    lpsz_path_name: path_w.as_ptr(),
                    lpsz_file_name: name_w.as_ptr(),
                    lp_file_type: core::ptr::null(),
                };
                let msg = MapiMessageW {
                    ul_reserved: 0,
                    lpsz_subject: subject_w.as_ptr(),
                    lpsz_note_text: core::ptr::null(),
                    lpsz_message_type: core::ptr::null(),
                    lpsz_date_received: core::ptr::null(),
                    lpsz_conversation_id: core::ptr::null(),
                    fl_flags: 0,
                    lp_originator: core::ptr::null(),
                    n_recip_count: 0,
                    lp_recips: core::ptr::null(),
                    n_file_count: 1,
                    lp_files: &file,
                };
                let _ = send(0, 0, &msg, MAPI_LOGON_UI | MAPI_DIALOG, 0);
            }
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// File types that can run code when opened; attachments of these types are only saved.
pub fn is_dangerous_extension(name: &str) -> bool {
    const DANGEROUS: &[&str] = &[
        "exe", "bat", "cmd", "com", "js", "jse", "vbs", "vbe", "ps1", "psm1", "msi", "msp", "scr",
        "jar", "app", "sh", "command", "lnk", "hta", "wsf", "wsh", "reg", "dll", "pif", "cpl",
        "url", "inf", "scf", "docm", "xlsm", "pptm", "iso", "img", "pkg", "dmg", "appimage",
        "desktop", "py", "pl", "rb",
    ];
    let lower = name
        .trim()
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    lower
        .rsplit_once('.')
        .is_some_and(|(_, ext)| DANGEROUS.contains(&ext))
}

/// Strip path separators and control characters from an embedded file name.
pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_unsafe_uris_and_dangerous_attachments() {
        assert!(is_safe_uri("https://example.com"));
        assert!(is_safe_uri(" MAILTO:a@b.c"));
        assert!(!is_safe_uri("file:///etc/passwd"));
        assert!(!is_safe_uri("javascript:alert(1)"));
        assert!(is_dangerous_extension("invoice.pdf.EXE"));
        assert!(is_dangerous_extension("run.bat. "));
        assert!(!is_dangerous_extension("report.xlsx"));
        assert_eq!(sanitize_file_name("../../evil/x.txt"), "x.txt");
        assert_eq!(sanitize_file_name("C:\\a\\b:c.txt"), "b_c.txt");
        assert_eq!(sanitize_file_name(".."), "attachment");
    }
}
