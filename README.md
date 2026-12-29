# Azahar PDF Reader

Lightweight, cross-platform PDF reader (Windows, macOS, Linux) written in **pure Rust**, featuring a custom rendering engine built to compete in [**PDF-Arena**](https://pdf-arena.com/), **electronic signature** support (PAdES-B / PKCS#7), and an extensible **multi-language** architecture (`es`, `en`).

## Features

- **Custom PDF engine (`velopdf-engine`)**
  - Written in pure, 100% memory-safe Rust (no `unsafe` code and no C/C++ dependencies like MuPDF or PDFium).
  - Checked arithmetic and defensive limits against malformed/hostile PDFs (cyclic `/Pages` trees, cyclic `/Prev` chains, decompression bombs, deep nesting).
  - Parser for classic `xref` tables, hybrid (`/XRefStm`), cross-reference streams (PDF 1.5+), and `ObjStm`.
  - Stream filters: `FlateDecode` (via `flate2`/`zlib-rs`, with TIFF and PNG predictors), `ASCIIHexDecode`, `ASCII85Decode`, `RunLengthDecode`, `LZWDecode`, `CCITTFaxDecode` (custom G3 1-D and G4 2-D), `JBIG2Decode` (via `hayro-jbig2`), `JPXDecode` (via `hayro-jpeg2000`), and `DCTDecode` (JPEG).
  - Standard RC4-40/128 and AES-128-CBC decryption (V1–V4 / R2–R4).
  - `f64` geometry, adaptive Bézier subdivision, zero-length round-cap strokes (`helipuerto`), subpixel dash ink-duty proportion (`guiones`), chained clip masks in parallel batches (`ClipMask`), isolated and non-isolated transparency groups (including nested knockout), and PDF blend modes.
  - Analytical rasterizer with 4× vertical supersampling and parallel band rendering via `rayon`.
  - Type 1–7 shadings (Function-based, Axial, Radial, Free-Form, Lattice, Coons, and Tensor-Product) and a bounded PostScript Type 4 compiler/VM.
  - Embedded TrueType/OpenType/CFF/Type 1/Type 3 fonts (`ttf-parser`), 14 standard fonts (`pdf-standard-fonts`, derived from PDFium), system font fallback, and annotation appearance painting (`/AP /N`, including visible signature stamps).

- **PDF-Arena adapter (`velopdf-arena`)**
  - Implements the exact `medir/adaptadores/comun.h` protocol (`motor`, `abrir`, `pagina`, `P6` PPM output outside the timer).
  - Ready-to-submit metadata in [`arena/azahar.json`](arena/azahar.json) and instructions in [`arena/README.md`](arena/README.md).

- **Electronic signatures (`velopdf-sign`)**
  - Loads `.p12`/`.pfx` certificates (RSA and ECDSA P-256/P-384, including BER normalization and real-world CA/FNMT chains) plus a built-in test `.p12` generator.
  - Signs via **incremental update** (preserving original bytes and previous signatures):
    - **PAdES-B (`ETSI.CAdES.detached`)** with the `id-aa-signingCertificateV2` attribute.
    - **PKCS#7 Detached (`adbe.pkcs7.detached`)**.
    - Optional visible signature stamp on the current page (`/AP /N`).
  - Full cryptographic verification of `/ByteRange`, `messageDigest`, and CMS signatures (RSA/ECDSA).

- **Multi-language UI (`velopdf-i18n`)**
  - Built-in Spanish (`es`) and English (`en`) with automatic system locale detection and live language switching.
  - Extensible by loading external JSON translation files (`Translator::from_file`).

- **Lightweight desktop app (`velopdf-app`)**
  - Native cross-platform UI built with `egui`/`eframe` (no WebView or Electron).
  - Official **Azahar PDF Reader** icon embedded in the executable (`.rsrc`), window chrome, and home screen.
  - Asynchronous render worker with LRU cache for smooth navigation.
  - Drag-and-drop `.pdf` opening, keyboard shortcuts (`Ctrl+O`, `Ctrl+/-`, `Ctrl+0`, `PgUp/PgDn`, `Home/End`), thumbnails, document properties, signature inspector, signing dialog, and light/dark themes.

## Build and usage

```sh
# Run the full workspace test suite
cargo test --workspace

# Build optimized release binaries
cargo build --release -p velopdf-arena -p velopdf-app

# Run the PDF-Arena adapter
./target/release/velopdf-arena document.pdf 1000 output 1

# Launch the desktop reader
./target/release/azahar-pdf-reader document.pdf
```

## Workspace layout

- `crates/velopdf-engine` — Pure-Rust PDF rendering engine
- `crates/velopdf-arena` — CLI adapter for PDF-Arena
- `crates/velopdf-i18n` — Typed translations (`es`, `en` + external JSON files)
- `crates/velopdf-sign` — PAdES-B / PKCS#7 electronic signing and verification
- `crates/velopdf-app` — Lightweight desktop UI (`egui`/`eframe`)
- `arena/` — Azahar metadata and PDF-Arena submission guide

## License and third-party notices

[MIT](LICENSE) — See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party component license notices (`hayro-jbig2`, `hayro-jpeg2000`, `pdf-standard-fonts`/PDFium, `zlib-rs`, etc.).
