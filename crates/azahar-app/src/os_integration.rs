use std::path::{Path, PathBuf};

const APP_DISPLAY_NAME: &str = "Azahar PDF Reader";
#[cfg(any(target_os = "windows", test))]
const PROG_ID: &str = "AzaharPDFReader.PDF";

fn opt_out_marker_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|base| PathBuf::from(base).join("AzaharPDFReader").join("no_auto_register"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("azahar-pdf-reader")
                .join("no_auto_register")
        })
    }
}

fn has_opt_out_marker() -> bool {
    opt_out_marker_path().is_some_and(|p| p.exists())
}

fn set_opt_out_marker(opt_out: bool) {
    let Some(path) = opt_out_marker_path() else {
        return;
    };
    if opt_out {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, b"1");
    } else {
        let _ = std::fs::remove_file(path);
    }
}

#[allow(dead_code)]
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[allow(dead_code)]
pub fn format_windows_open_command(exe_path: &Path) -> String {
    let clean = strip_windows_verbatim_prefix(exe_path);
    format!("\"{}\" \"%1\"", clean.display())
}

#[allow(dead_code)]
pub fn build_linux_desktop_entry(exe_path: &Path) -> String {
    let escaped = exe_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={APP_DISPLAY_NAME}\n\
         GenericName=PDF Reader\n\
         Comment=Lightweight PDF reader with digital signing\n\
         Exec=\"{escaped}\" %f\n\
         Icon=azahar-pdf-reader\n\
         Terminal=false\n\
         Categories=Office;Viewer;Graphics;\n\
         MimeType=application/pdf;\n\
         StartupNotify=true\n"
    )
}

#[allow(dead_code)]
pub fn build_macos_info_plist(version: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>CFBundleName</key>\n\
           <string>{APP_DISPLAY_NAME}</string>\n\
           <key>CFBundleDisplayName</key>\n\
           <string>{APP_DISPLAY_NAME}</string>\n\
           <key>CFBundleIdentifier</key>\n\
           <string>org.azahar.pdfreader</string>\n\
           <key>CFBundleExecutable</key>\n\
           <string>azahar-pdf-reader</string>\n\
           <key>CFBundleIconFile</key>\n\
           <string>icon.png</string>\n\
           <key>CFBundlePackageType</key>\n\
           <string>APPL</string>\n\
           <key>CFBundleShortVersionString</key>\n\
           <string>{version}</string>\n\
           <key>CFBundleVersion</key>\n\
           <string>{version}</string>\n\
           <key>CFBundleDocumentTypes</key>\n\
           <array>\n\
             <dict>\n\
               <key>CFBundleTypeName</key>\n\
               <string>PDF Document</string>\n\
               <key>CFBundleTypeRole</key>\n\
               <string>Viewer</string>\n\
               <key>LSHandlerRank</key>\n\
               <string>Alternate</string>\n\
               <key>LSItemContentTypes</key>\n\
               <array>\n\
                 <string>com.adobe.pdf</string>\n\
               </array>\n\
               <key>CFBundleTypeExtensions</key>\n\
               <array>\n\
                 <string>pdf</string>\n\
               </array>\n\
             </dict>\n\
           </array>\n\
         </dict>\n\
         </plist>\n"
    )
}

pub fn register_pdf_handler() -> Result<(), String> {
    platform::register()?;
    set_opt_out_marker(false);
    Ok(())
}

pub fn unregister_pdf_handler() -> Result<(), String> {
    platform::unregister()?;
    set_opt_out_marker(true);
    Ok(())
}

pub fn is_registered_for_current_exe() -> bool {
    platform::is_registered()
}

pub fn ensure_registered_if_allowed() -> bool {
    if !has_opt_out_marker() && !is_registered_for_current_exe() {
        let _ = register_pdf_handler();
    }
    is_registered_for_current_exe()
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use core::ffi::c_void;
    use std::ptr;

    type Hkey = *mut c_void;

    const HKEY_CURRENT_USER: Hkey = 0x8000_0001usize as Hkey;
    const KEY_READ: u32 = 0x20019;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_NONE: u32 = 0;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;

    const CAPABILITIES_KEY: &str = r"Software\AzaharPDFReader\Capabilities";
    const APP_ROOT_KEY: &str = r"Software\AzaharPDFReader";
    const PROG_ID_KEY: &str = r"Software\Classes\AzaharPDFReader.PDF";
    const OPEN_WITH_KEY: &str = r"Software\Classes\.pdf\OpenWithProgids";
    const REGISTERED_APPS_KEY: &str = r"Software\RegisteredApplications";
    const REGISTERED_APP_NAME: &str = "AzaharPDFReader";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut Hkey,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *const u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
        fn RegDeleteValueW(hkey: Hkey, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const c_void,
            dw_item2: *const c_void,
        );
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn create_key(subkey: &str) -> Result<Hkey, String> {
        let wide = to_wide_nul(subkey);
        let mut hkey: Hkey = ptr::null_mut();
        // SAFETY: Valid NUL-terminated UTF-16 string and valid out pointer.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide.as_ptr(),
                0,
                ptr::null(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW({subkey}) failed with code {status}"));
        }
        Ok(hkey)
    }

    fn set_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        let hkey = create_key(subkey)?;
        let wname = name.map(to_wide_nul);
        let name_ptr = wname.as_ref().map_or(ptr::null(), |v| v.as_ptr());
        let wval = to_wide_nul(value);
        let byte_len = (wval.len() * 2) as u32;
        // SAFETY: Valid open HKEY, optional NUL-terminated name, valid UTF-16 buffer.
        let status = unsafe {
            let st = RegSetValueExW(
                hkey,
                name_ptr,
                0,
                REG_SZ,
                wval.as_ptr() as *const u8,
                byte_len,
            );
            RegCloseKey(hkey);
            st
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegSetValueExW({subkey}) failed with code {status}"));
        }
        Ok(())
    }

    fn set_none(subkey: &str, name: &str) -> Result<(), String> {
        let hkey = create_key(subkey)?;
        let wname = to_wide_nul(name);
        // SAFETY: Valid open HKEY, NUL-terminated value name, empty REG_NONE payload.
        let status = unsafe {
            let st = RegSetValueExW(hkey, wname.as_ptr(), 0, REG_NONE, ptr::null(), 0);
            RegCloseKey(hkey);
            st
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegSetValueExW({subkey}\\{name}) failed with code {status}"));
        }
        Ok(())
    }

    fn query_default_sz(subkey: &str) -> Option<String> {
        let wsub = to_wide_nul(subkey);
        let mut hkey: Hkey = ptr::null_mut();
        // SAFETY: Valid NUL-terminated UTF-16 strings and properly sized buffers.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, wsub.as_ptr(), 0, KEY_READ, &mut hkey)
                != ERROR_SUCCESS
            {
                return None;
            }
            let mut val_type: u32 = 0;
            let mut buf_bytes: u32 = 0;
            let q1 = RegQueryValueExW(
                hkey,
                ptr::null(),
                ptr::null(),
                &mut val_type,
                ptr::null_mut(),
                &mut buf_bytes,
            );
            if q1 != ERROR_SUCCESS || val_type != REG_SZ || buf_bytes < 2 {
                RegCloseKey(hkey);
                return None;
            }
            let mut buf = vec![0u16; (buf_bytes as usize + 1) / 2];
            let q2 = RegQueryValueExW(
                hkey,
                ptr::null(),
                ptr::null(),
                &mut val_type,
                buf.as_mut_ptr() as *mut u8,
                &mut buf_bytes,
            );
            RegCloseKey(hkey);
            if q2 != ERROR_SUCCESS {
                return None;
            }
            let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    fn delete_tree(subkey: &str) {
        let wsub = to_wide_nul(subkey);
        // SAFETY: Valid NUL-terminated UTF-16 subkey path.
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, wsub.as_ptr());
        }
    }

    fn delete_value(subkey: &str, name: &str) {
        let wsub = to_wide_nul(subkey);
        let wname = to_wide_nul(name);
        let mut hkey: Hkey = ptr::null_mut();
        // SAFETY: Valid NUL-terminated UTF-16 strings; closes opened key.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, wsub.as_ptr(), 0, KEY_SET_VALUE, &mut hkey)
                == ERROR_SUCCESS
            {
                let _ = RegDeleteValueW(hkey, wname.as_ptr());
                RegCloseKey(hkey);
            }
        }
    }

    fn notify_shell() {
        // SAFETY: SHCNE_ASSOCCHANGED with SHCNF_IDLIST ignores both pointer arguments.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, ptr::null(), ptr::null());
        }
    }

    fn current_exe_clean() -> Result<PathBuf, String> {
        let raw = std::env::current_exe().map_err(|e| e.to_string())?;
        Ok(strip_windows_verbatim_prefix(&raw))
    }

    pub fn register() -> Result<(), String> {
        let exe = current_exe_clean()?;
        let exe_str = exe.to_string_lossy();
        let exe_name = exe
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "azahar-pdf-reader.exe".to_string());
        let icon_spec = format!("{exe_str},0");
        let cmd = format_windows_open_command(&exe);

        // 1. ProgID
        set_sz(PROG_ID_KEY, None, "PDF Document")?;
        set_sz(PROG_ID_KEY, Some("FriendlyTypeName"), "PDF Document")?;
        set_sz(&format!(r"{PROG_ID_KEY}\DefaultIcon"), None, &icon_spec)?;
        set_sz(&format!(r"{PROG_ID_KEY}\shell\open\command"), None, &cmd)?;

        // 2. Applications\<exe_name>
        let app_key = format!(r"Software\Classes\Applications\{exe_name}");
        set_sz(&app_key, Some("FriendlyAppName"), APP_DISPLAY_NAME)?;
        set_sz(&format!(r"{app_key}\DefaultIcon"), None, &icon_spec)?;
        set_sz(&format!(r"{app_key}\SupportedTypes"), Some(".pdf"), "")?;
        set_sz(&format!(r"{app_key}\shell\open\command"), None, &cmd)?;

        // 3. .pdf\OpenWithProgids
        set_none(OPEN_WITH_KEY, PROG_ID)?;

        // 4. Capabilities & RegisteredApplications (Windows Settings -> Default Apps)
        set_sz(CAPABILITIES_KEY, Some("ApplicationName"), APP_DISPLAY_NAME)?;
        set_sz(
            CAPABILITIES_KEY,
            Some("ApplicationDescription"),
            "Lightweight cross-platform PDF reader with digital signing",
        )?;
        set_sz(
            &format!(r"{CAPABILITIES_KEY}\FileAssociations"),
            Some(".pdf"),
            PROG_ID,
        )?;
        set_sz(REGISTERED_APPS_KEY, Some(REGISTERED_APP_NAME), CAPABILITIES_KEY)?;

        notify_shell();
        Ok(())
    }

    pub fn unregister() -> Result<(), String> {
        let exe_name = current_exe_clean()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "azahar-pdf-reader.exe".to_string());

        delete_tree(PROG_ID_KEY);
        delete_tree(&format!(r"Software\Classes\Applications\{exe_name}"));
        delete_tree(APP_ROOT_KEY);
        delete_value(OPEN_WITH_KEY, PROG_ID);
        delete_value(REGISTERED_APPS_KEY, REGISTERED_APP_NAME);

        notify_shell();
        Ok(())
    }

    pub fn is_registered() -> bool {
        let Ok(exe) = current_exe_clean() else {
            return false;
        };
        let expected = format_windows_open_command(&exe);
        let Some(actual) = query_default_sz(&format!(r"{PROG_ID_KEY}\shell\open\command")) else {
            return false;
        };
        actual.eq_ignore_ascii_case(&expected)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::process::Command;

    fn data_home() -> Option<PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg);
            if !p.as_os_str().is_empty() {
                return Some(p);
            }
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
    }

    fn desktop_path() -> Option<PathBuf> {
        Some(data_home()?.join("applications").join("azahar-pdf-reader.desktop"))
    }

    fn icon_path() -> Option<PathBuf> {
        Some(
            data_home()?
                .join("icons")
                .join("hicolor")
                .join("256x256")
                .join("apps")
                .join("azahar-pdf-reader.png"),
        )
    }

    fn refresh_caches(data_dir: &Path) {
        let apps_dir = data_dir.join("applications");
        let _ = Command::new("update-desktop-database").arg(&apps_dir).status();
        let icons_dir = data_dir.join("icons").join("hicolor");
        let _ = Command::new("gtk-update-icon-cache")
            .arg("-f")
            .arg("-t")
            .arg(&icons_dir)
            .status();
    }

    pub fn register() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let data = data_home().ok_or_else(|| "HOME / XDG_DATA_HOME not set".to_string())?;
        let dpath = desktop_path().unwrap();
        let ipath = icon_path().unwrap();
        if let Some(parent) = ipath.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&ipath, crate::APP_ICON_PNG).map_err(|e| e.to_string())?;
        if let Some(parent) = dpath.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dpath, build_linux_desktop_entry(&exe)).map_err(|e| e.to_string())?;
        refresh_caches(&data);
        Ok(())
    }

    pub fn unregister() -> Result<(), String> {
        if let Some(dpath) = desktop_path() {
            let _ = std::fs::remove_file(dpath);
        }
        if let Some(ipath) = icon_path() {
            let _ = std::fs::remove_file(ipath);
        }
        if let Some(data) = data_home() {
            refresh_caches(&data);
        }
        Ok(())
    }

    pub fn is_registered() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(dpath) = desktop_path() else {
            return false;
        };
        let Ok(contents) = std::fs::read_to_string(dpath) else {
            return false;
        };
        contents.contains(&exe.to_string_lossy().as_ref())
            && contents.contains("MimeType=application/pdf;")
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

    fn bundle_path() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Applications").join("Azahar PDF Reader.app"))
    }

    pub fn register() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let bundle = bundle_path().ok_or_else(|| "HOME not set".to_string())?;
        let contents = bundle.join("Contents");
        let macos_dir = contents.join("MacOS");
        let res_dir = contents.join("Resources");
        std::fs::create_dir_all(&macos_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&res_dir).map_err(|e| e.to_string())?;

        std::fs::write(
            contents.join("Info.plist"),
            build_macos_info_plist(env!("CARGO_PKG_VERSION")),
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(res_dir.join("icon.png"), crate::APP_ICON_PNG)
            .map_err(|e| e.to_string())?;

        let launcher = macos_dir.join("azahar-pdf-reader");
        let escaped = exe
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!("#!/bin/sh\nexec \"{escaped}\" \"$@\"\n");
        std::fs::write(&launcher, script).map_err(|e| e.to_string())?;
        let mut perms = std::fs::metadata(&launcher)
            .map_err(|e| e.to_string())?
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&launcher, perms).map_err(|e| e.to_string())?;

        let _ = Command::new(LSREGISTER).arg("-f").arg(&bundle).status();
        Ok(())
    }

    pub fn unregister() -> Result<(), String> {
        if let Some(bundle) = bundle_path() {
            let _ = Command::new(LSREGISTER).arg("-u").arg(&bundle).status();
            let _ = std::fs::remove_dir_all(&bundle);
        }
        Ok(())
    }

    pub fn is_registered() -> bool {
        bundle_path().is_some_and(|b| b.join("Contents").join("Info.plist").exists())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod platform {
    pub fn register() -> Result<(), String> {
        Err("OS integration is not supported on this platform".to_string())
    }
    pub fn unregister() -> Result<(), String> {
        Ok(())
    }
    pub fn is_registered() -> bool {
        false
    }
}
