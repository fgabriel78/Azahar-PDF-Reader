use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let (machine, reloc_type, coff_chars): (u16, u16, u16) = match arch.as_str() {
        "x86_64" => (0x8664, 0x0003, 0),      // IMAGE_REL_AMD64_ADDR32NB
        "x86" => (0x014c, 0x0007, 0x0100),    // IMAGE_REL_I386_DIR32NB, IMAGE_FILE_32BIT_MACHINE
        "aarch64" => (0xAA64, 0x0002, 0),     // IMAGE_REL_ARM64_ADDR32NB
        _ => return,
    };

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("icon.ico");
    let ico = fs::read(&ico_path).expect("failed to read assets/icon.ico");
    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let version_info = build_version_info(&pkg_version);

    let (rsrc, relocs) = build_rsrc(&ico, &version_info);
    let coff = wrap_coff_rsrc(&rsrc, &relocs, machine, reloc_type, coff_chars);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ext = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        "azahar_icon.res.obj"
    } else {
        "azahar_icon.res.o"
    };
    let obj_path = out_dir.join(ext);
    fs::write(&obj_path, &coff).expect("failed to write COFF icon resource object");

    println!(
        "cargo:rustc-link-arg-bin=azahar-pdf-reader={}",
        obj_path.display()
    );
}

fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
    ])
}

fn push_dir_header(buf: &mut Vec<u8>, num_id_entries: u16) {
    buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    buf.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    buf.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // NumberOfNamedEntries
    buf.extend_from_slice(&num_id_entries.to_le_bytes()); // NumberOfIdEntries
}

fn write_u32_at(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn pad_to_4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

fn push_utf16_nul(buf: &mut Vec<u8>, s: &str) {
    for u in s.encode_utf16() {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
}

fn write_u16_at(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn build_string_entry(key: &str, value: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    let val_utf16_len = value.encode_utf16().count() as u16 + 1;
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength (patched)
    buf.extend_from_slice(&val_utf16_len.to_le_bytes()); // wValueLength (in WCHARs)
    buf.extend_from_slice(&1u16.to_le_bytes()); // wType = 1 (text)
    push_utf16_nul(&mut buf, key);
    pad_to_4(&mut buf);
    push_utf16_nul(&mut buf, value);
    let len = buf.len() as u16;
    write_u16_at(&mut buf, 0, len);
    buf
}

fn build_version_info(pkg_version: &str) -> Vec<u8> {
    let mut parts = pkg_version.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    let major: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let file_ver_str = format!("{major}.{minor}.{patch}.0");
    let prod_ver_str = format!("{major}.{minor}.{patch}");

    // VS_FIXEDFILEINFO (52 bytes)
    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes()); // dwSignature
    fixed.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwStrucVersion
    let ver_ms = ((major as u32) << 16) | (minor as u32);
    let ver_ls = (patch as u32) << 16;
    fixed.extend_from_slice(&ver_ms.to_le_bytes()); // dwFileVersionMS
    fixed.extend_from_slice(&ver_ls.to_le_bytes()); // dwFileVersionLS
    fixed.extend_from_slice(&ver_ms.to_le_bytes()); // dwProductVersionMS
    fixed.extend_from_slice(&ver_ls.to_le_bytes()); // dwProductVersionLS
    fixed.extend_from_slice(&0x0000_003Fu32.to_le_bytes()); // dwFileFlagsMask
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    fixed.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // dwFileOS = VOS_NT_WINDOWS32
    fixed.extend_from_slice(&1u32.to_le_bytes()); // dwFileType = VFT_APP
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    // StringTable ("040904B0" = en-US, UTF-16LE)
    let mut string_table = Vec::new();
    string_table.extend_from_slice(&0u16.to_le_bytes()); // wLength
    string_table.extend_from_slice(&0u16.to_le_bytes()); // wValueLength
    string_table.extend_from_slice(&1u16.to_le_bytes()); // wType
    push_utf16_nul(&mut string_table, "040904B0");
    let entries = [
        ("CompanyName", "Azahar PDF Reader Contributors"),
        ("FileDescription", "Azahar PDF Reader"),
        ("FileVersion", &file_ver_str),
        ("InternalName", "azahar-pdf-reader"),
        ("OriginalFilename", "azahar-pdf-reader.exe"),
        ("ProductName", "Azahar PDF Reader"),
        ("ProductVersion", &prod_ver_str),
    ];
    for (k, v) in entries {
        pad_to_4(&mut string_table);
        let child = build_string_entry(k, v);
        string_table.extend_from_slice(&child);
    }
    let st_len = string_table.len() as u16;
    write_u16_at(&mut string_table, 0, st_len);

    // StringFileInfo
    let mut sfi = Vec::new();
    sfi.extend_from_slice(&0u16.to_le_bytes()); // wLength
    sfi.extend_from_slice(&0u16.to_le_bytes()); // wValueLength
    sfi.extend_from_slice(&1u16.to_le_bytes()); // wType
    push_utf16_nul(&mut sfi, "StringFileInfo");
    pad_to_4(&mut sfi);
    sfi.extend_from_slice(&string_table);
    let sfi_len = sfi.len() as u16;
    write_u16_at(&mut sfi, 0, sfi_len);

    // Var ("Translation")
    let mut var = Vec::new();
    var.extend_from_slice(&0u16.to_le_bytes()); // wLength
    var.extend_from_slice(&4u16.to_le_bytes()); // wValueLength = 4 bytes
    var.extend_from_slice(&0u16.to_le_bytes()); // wType = 0 (binary)
    push_utf16_nul(&mut var, "Translation");
    pad_to_4(&mut var);
    var.extend_from_slice(&0x0409u16.to_le_bytes()); // LANG_ENGLISH / SUBLANG_ENGLISH_US
    var.extend_from_slice(&0x04B0u16.to_le_bytes()); // Unicode code page (1200)
    let var_len = var.len() as u16;
    write_u16_at(&mut var, 0, var_len);

    // VarFileInfo
    let mut vfi = Vec::new();
    vfi.extend_from_slice(&0u16.to_le_bytes()); // wLength
    vfi.extend_from_slice(&0u16.to_le_bytes()); // wValueLength
    vfi.extend_from_slice(&1u16.to_le_bytes()); // wType
    push_utf16_nul(&mut vfi, "VarFileInfo");
    pad_to_4(&mut vfi);
    vfi.extend_from_slice(&var);
    let vfi_len = vfi.len() as u16;
    write_u16_at(&mut vfi, 0, vfi_len);

    // VS_VERSIONINFO root
    let mut root = Vec::new();
    root.extend_from_slice(&0u16.to_le_bytes()); // wLength
    root.extend_from_slice(&(fixed.len() as u16).to_le_bytes()); // wValueLength
    root.extend_from_slice(&0u16.to_le_bytes()); // wType = 0 (binary fixed info)
    push_utf16_nul(&mut root, "VS_VERSION_INFO");
    pad_to_4(&mut root);
    root.extend_from_slice(&fixed);
    pad_to_4(&mut root);
    root.extend_from_slice(&sfi);
    pad_to_4(&mut root);
    root.extend_from_slice(&vfi);
    let root_len = root.len() as u16;
    write_u16_at(&mut root, 0, root_len);

    root
}

fn build_rsrc(ico: &[u8], version_info: &[u8]) -> (Vec<u8>, Vec<u32>) {
    assert!(ico.len() >= 6, "icon.ico too short");
    let reserved = read_u16_le(ico, 0);
    let ico_type = read_u16_le(ico, 2);
    let count = read_u16_le(ico, 4) as usize;
    assert_eq!(reserved, 0, "invalid ICO reserved field");
    assert_eq!(ico_type, 1, "expected ICO type 1");
    assert!(count >= 1, "ICO must contain at least one image");
    assert!(ico.len() >= 6 + count * 16, "ICO directory truncated");

    let mut payloads: Vec<&[u8]> = Vec::with_capacity(count + 2);
    let mut group_dir: Vec<u8> = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes());
    group_dir.extend_from_slice(&1u16.to_le_bytes());
    group_dir.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let entry_off = 6 + i * 16;
        let bytes_in_res = read_u32_le(ico, entry_off + 8) as usize;
        let image_offset = read_u32_le(ico, entry_off + 12) as usize;
        assert!(
            image_offset
                .checked_add(bytes_in_res)
                .is_some_and(|end| end <= ico.len()),
            "ICO image entry {i} out of bounds"
        );
        payloads.push(&ico[image_offset..image_offset + bytes_in_res]);

        // First 12 bytes match GRPICONDIRENTRY: width..bytes_in_res
        group_dir.extend_from_slice(&ico[entry_off..entry_off + 12]);
        group_dir.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }
    payloads.push(&group_dir);
    payloads.push(version_info);

    let mut rsrc = Vec::new();
    let mut relocs = Vec::new();

    // Level 1: Root directory (ID 3 = RT_ICON, ID 14 = RT_GROUP_ICON, ID 16 = RT_VERSION, sorted ascending).
    // Note: RT_MANIFEST is omitted here because rustc already embeds a default manifest
    // and winit configures PerMonitorV2 DPI awareness at startup; emitting a second
    // RT_MANIFEST causes MinGW ld `.rsrc merge failure: multiple non-default manifests`.
    push_dir_header(&mut rsrc, 3);
    rsrc.extend_from_slice(&3u32.to_le_bytes());
    let l1_icon_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&14u32.to_le_bytes());
    let l1_group_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&16u32.to_le_bytes());
    let l1_version_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());

    // Level 2: RT_ICON directory (IDs 1..=count)
    let off_l2_icon = rsrc.len() as u32;
    write_u32_at(&mut rsrc, l1_icon_patch, 0x8000_0000 | off_l2_icon);
    push_dir_header(&mut rsrc, count as u16);
    let mut l2_icon_patches = Vec::with_capacity(count);
    for i in 0..count {
        rsrc.extend_from_slice(&((i + 1) as u32).to_le_bytes());
        l2_icon_patches.push(rsrc.len());
        rsrc.extend_from_slice(&0u32.to_le_bytes());
    }

    // Level 2: RT_GROUP_ICON directory (ID 1)
    let off_l2_group = rsrc.len() as u32;
    write_u32_at(&mut rsrc, l1_group_patch, 0x8000_0000 | off_l2_group);
    push_dir_header(&mut rsrc, 1);
    rsrc.extend_from_slice(&1u32.to_le_bytes());
    let l2_group_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());

    // Level 2: RT_VERSION directory (ID 1)
    let off_l2_version = rsrc.len() as u32;
    write_u32_at(&mut rsrc, l1_version_patch, 0x8000_0000 | off_l2_version);
    push_dir_header(&mut rsrc, 1);
    rsrc.extend_from_slice(&1u32.to_le_bytes());
    let l2_version_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());

    // Level 3: Language directories (0x0409 = en-US) for count RT_ICONs + 1 RT_GROUP_ICON + 1 RT_VERSION
    let total_items = count + 2;
    let mut l3_data_patches = Vec::with_capacity(total_items);
    for i in 0..total_items {
        let off_l3 = rsrc.len() as u32;
        if i < count {
            write_u32_at(&mut rsrc, l2_icon_patches[i], 0x8000_0000 | off_l3);
        } else if i == count {
            write_u32_at(&mut rsrc, l2_group_patch, 0x8000_0000 | off_l3);
        } else {
            write_u32_at(&mut rsrc, l2_version_patch, 0x8000_0000 | off_l3);
        }
        push_dir_header(&mut rsrc, 1);
        rsrc.extend_from_slice(&0x0409u32.to_le_bytes());
        l3_data_patches.push(rsrc.len());
        rsrc.extend_from_slice(&0u32.to_le_bytes());
    }

    // IMAGE_RESOURCE_DATA_ENTRY table
    let mut data_offset_patches = Vec::with_capacity(total_items);
    for i in 0..total_items {
        let off_entry = rsrc.len() as u32;
        write_u32_at(&mut rsrc, l3_data_patches[i], off_entry);
        let offset_to_data_pos = rsrc.len();
        relocs.push(offset_to_data_pos as u32);
        data_offset_patches.push(offset_to_data_pos);
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // OffsetToData (patched below)
        rsrc.extend_from_slice(&(payloads[i].len() as u32).to_le_bytes()); // Size
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // CodePage
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // Reserved
    }

    // Resource payloads, 4-byte aligned
    for (i, payload) in payloads.iter().enumerate() {
        pad_to_4(&mut rsrc);
        let off_payload = rsrc.len() as u32;
        write_u32_at(&mut rsrc, data_offset_patches[i], off_payload);
        rsrc.extend_from_slice(payload);
    }
    pad_to_4(&mut rsrc);

    (rsrc, relocs)
}

fn wrap_coff_rsrc(
    rsrc: &[u8],
    relocs: &[u32],
    machine: u16,
    reloc_type: u16,
    coff_chars: u16,
) -> Vec<u8> {
    let raw_data_ptr: u32 = 20 + 40;
    let reloc_ptr: u32 = raw_data_ptr + rsrc.len() as u32;
    let symtab_ptr: u32 = reloc_ptr + (relocs.len() * 10) as u32;

    let mut coff = Vec::with_capacity(symtab_ptr as usize + 18 + 4);

    // 20-byte COFF File Header
    coff.extend_from_slice(&machine.to_le_bytes()); // Machine
    coff.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    coff.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    coff.extend_from_slice(&symtab_ptr.to_le_bytes()); // PointerToSymbolTable
    coff.extend_from_slice(&1u32.to_le_bytes()); // NumberOfSymbols
    coff.extend_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    coff.extend_from_slice(&coff_chars.to_le_bytes()); // Characteristics

    // 40-byte .rsrc Section Header
    coff.extend_from_slice(b".rsrc\0\0\0"); // Name
    coff.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
    coff.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    coff.extend_from_slice(&(rsrc.len() as u32).to_le_bytes()); // SizeOfRawData
    coff.extend_from_slice(&raw_data_ptr.to_le_bytes()); // PointerToRawData
    coff.extend_from_slice(&reloc_ptr.to_le_bytes()); // PointerToRelocations
    coff.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    coff.extend_from_slice(&(relocs.len() as u16).to_le_bytes()); // NumberOfRelocations
    coff.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    coff.extend_from_slice(&0x4000_0040u32.to_le_bytes()); // IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ

    // Section data
    coff.extend_from_slice(rsrc);

    // Relocation table
    for &va in relocs {
        coff.extend_from_slice(&va.to_le_bytes()); // VirtualAddress
        coff.extend_from_slice(&0u32.to_le_bytes()); // SymbolTableIndex (.rsrc = 0)
        coff.extend_from_slice(&reloc_type.to_le_bytes()); // Type
    }

    // Symbol table (1 entry: .rsrc static section symbol)
    coff.extend_from_slice(b".rsrc\0\0\0"); // Name
    coff.extend_from_slice(&0u32.to_le_bytes()); // Value
    coff.extend_from_slice(&1i16.to_le_bytes()); // SectionNumber (1-based)
    coff.extend_from_slice(&0u16.to_le_bytes()); // Type
    coff.push(3u8); // StorageClass = IMAGE_SYM_CLASS_STATIC
    coff.push(0u8); // NumberOfAuxSymbols

    // Empty string table (4-byte size field)
    coff.extend_from_slice(&4u32.to_le_bytes());

    coff
}
