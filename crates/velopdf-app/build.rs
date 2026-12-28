use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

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

    let (rsrc, relocs) = build_icon_rsrc(&ico);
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

fn build_manifest_xml() -> &'static [u8] {
    br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.1.0.0" processorArchitecture="*" name="Azahar.PDFReader" type="win32"/>
  <description>Azahar PDF Reader</description>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#
}

fn build_icon_rsrc(ico: &[u8]) -> (Vec<u8>, Vec<u32>) {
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
    payloads.push(build_manifest_xml());

    let mut rsrc = Vec::new();
    let mut relocs = Vec::new();

    // Level 1: Root directory (ID 3 = RT_ICON, ID 14 = RT_GROUP_ICON, ID 24 = RT_MANIFEST, sorted ascending)
    let _off_l1 = rsrc.len();
    push_dir_header(&mut rsrc, 3);
    rsrc.extend_from_slice(&3u32.to_le_bytes());
    let l1_icon_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&14u32.to_le_bytes());
    let l1_group_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&24u32.to_le_bytes());
    let l1_manifest_patch = rsrc.len();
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

    // Level 2: RT_MANIFEST directory (ID 1 = CREATEPROCESS_MANIFEST_RESOURCE_ID)
    let off_l2_manifest = rsrc.len() as u32;
    write_u32_at(&mut rsrc, l1_manifest_patch, 0x8000_0000 | off_l2_manifest);
    push_dir_header(&mut rsrc, 1);
    rsrc.extend_from_slice(&1u32.to_le_bytes());
    let l2_manifest_patch = rsrc.len();
    rsrc.extend_from_slice(&0u32.to_le_bytes());

    // Level 3: Language directories (0x0409 = en-US) for count RT_ICONs + 1 RT_GROUP_ICON + 1 RT_MANIFEST
    let total_items = count + 2;
    let mut l3_data_patches = Vec::with_capacity(total_items);
    for i in 0..total_items {
        let off_l3 = rsrc.len() as u32;
        if i < count {
            write_u32_at(&mut rsrc, l2_icon_patches[i], 0x8000_0000 | off_l3);
        } else if i == count {
            write_u32_at(&mut rsrc, l2_group_patch, 0x8000_0000 | off_l3);
        } else {
            write_u32_at(&mut rsrc, l2_manifest_patch, 0x8000_0000 | off_l3);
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
