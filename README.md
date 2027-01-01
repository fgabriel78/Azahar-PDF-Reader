# Azahar PDF Reader

Lightweight, cross-platform PDF reader (Windows, macOS, Linux) written in **pure Rust**, featuring a custom rendering engine built to compete in [**PDF-Arena**](https://pdf-arena.com/), **electronic signature** support (PAdES-B / PKCS#7), and an extensible **multi-language** architecture (`es`, `en`).

## Features

- **Custom PDF engine (`azahar-engine`)**
  - Written in pure, 100% memory-safe Rust (no `unsafe` code and no C/C++ dependencies like MuPDF or PDFium).
  - Checked arithmetic and defensive limits against malformed/hostile PDFs (cyclic `/Pages` trees, cyclic `/Prev` chains, decompression bombs, deep nesting).
  - Parser for classic `xref` tables, hybrid (`/XRefStm`), cross-reference streams (PDF 1.5+), and `ObjStm`.
  - Recovers compressed objects from the final cross-reference stream when a damaged `startxref` points to a missing section.
  - Lazy lookup for large page trees, with a bounded index that retains page-tree metadata independently of decoded object streams.
  - Large Flate images drawn at small sizes can be downsampled while decoding and reused across repeated placements within the existing image cache budget.
  - RGB ICC color spaces support matrix-based profiles and embedded color lookup tables, including scanner profiles with a Lab connection space.
  - Stream filters: `FlateDecode` (via `flate2`/`zlib-rs`, with TIFF and PNG predictors), `ASCIIHexDecode`, `ASCII85Decode`, `RunLengthDecode`, `LZWDecode`, `CCITTFaxDecode` (custom G3 1-D and G4 2-D), `JBIG2Decode` (via `hayro-jbig2`), `JPXDecode` (via `hayro-jpeg2000`), and `DCTDecode` (JPEG).
  - Standard security handler decryption: RC4-40/128, AES-128-CBC, and AES-256-CBC (V1–V5 / R2–R6), including documents that encrypt only streams or only strings.
  - `f64` geometry, adaptive Bézier subdivision, zero-length round-cap strokes (`helipuerto`), subpixel dash ink-duty proportion (`guiones`), chained clip masks in parallel batches (`ClipMask`), isolated and non-isolated transparency groups (including nested knockout), and PDF blend modes.
  - Analytical rasterizer with 4× vertical supersampling and parallel band rendering via `rayon`.
  - Fills with 2048 or more sloped edges count the exact winding number at 4 × 256 samples per pixel, so overlapping or repeated sub-pixel slivers (`ovillo`) cover their union under either fill rule.
  - Cached isolated groups are rasterized on the target's pixel grid when axis-aligned (drawn back 1:1, faded to their bbox at the border); groups that only place other groups, and everything nested in them, are cached at 4× (at least 512 px), so nested levels (`fractal`, `infinito`) don't compound resample blur.
  - Image color conversion (JPEG, JPEG 2000, and raw samples) runs in parallel row bands, with byte lookup tables and caches for repeated colors.
  - Images drawn far below their resolution are decoded at a reduced JPEG DCT scale (at least 1.25× their device size) and kept area-averaged at twice their device size; zooming in decodes them again at full detail.
  - Content streams are parsed with allocation-free fast paths for common text (`Tj`, `TJ`, `Tf`, `Td`, `Tm`, `BT`/`ET`) and curve operators and a tight inline number lexer, falling back to the general parser for escapes, `#` names, or values over the lexer limits.
  - Dashed strokes preserve the configured line join when a dash crosses a path vertex.
  - Type 1–7 shadings (Function-based, Axial, Radial, Free-Form, Lattice, Coons, and Tensor-Product) and a bounded PostScript Type 4 compiler/VM.
  - Embedded TrueType/OpenType/CFF/Type 1/Type 3 fonts (`ttf-parser`), 14 standard fonts (`pdf-standard-fonts`, derived from PDFium), system font fallback, and annotation appearance painting (`/AP /N`, including visible signature stamps).
  - Embedded font support includes legacy Cyrillic and Greek glyph names, CID-keyed OpenType CFF fonts, and subtraction, division, and negation in Type 2 charstrings.
  - Uses the standard Symbol encoding, prefers matching Arial Black and bold italic serif and sans-serif system fonts when available, and composites uniformly filled translucent text as a unit when text knockout (`/TK`) is enabled.
  - Uses StandardEncoding for non-symbolic, unembedded TrueType fonts when no base encoding is specified.
  - Type 0 fonts support inherited embedded and bundled Adobe CJK CMaps, mixed one- to four-byte character codes, supplementary Unicode in `/ToUnicode` maps, and per-CID vertical metrics (`/W2`).
  - Adobe-Japan1 font substitution maps proportional Roman character IDs to Unicode even without an embedded font or `/ToUnicode`.

- **PDF-Arena adapter (`azahar-arena`)**
  - Implements the exact `medir/adaptadores/comun.h` protocol (`motor`, `abrir`, `pagina`, `P6` PPM output outside the timer).
  - Ready-to-submit metadata in [`arena/azahar.json`](arena/azahar.json) and instructions in [`arena/README.md`](arena/README.md).

- **Electronic signatures (`azahar-sign`)**
  - Loads `.p12`/`.pfx` certificates (RSA and ECDSA P-256/P-384, including BER normalization and real-world CA/FNMT chains) plus a built-in test `.p12` generator.
  - Signs via **incremental update** (preserving original bytes and previous signatures):
    - **PAdES-B (`ETSI.CAdES.detached`)** with the `id-aa-signingCertificateV2` attribute.
    - **PKCS#7 Detached (`adbe.pkcs7.detached`)**.
    - Optional visible signature stamp on the current page (`/AP /N`).
  - Full cryptographic verification of `/ByteRange`, `messageDigest`, and CMS signatures (RSA/ECDSA).
  - **Signing keys from anywhere**: `.p12`/`.pfx` files, the OS certificate store (macOS Keychain identities; Windows "MY" store via CNG) and smart cards / DNIe / tokens via **PKCS#11** (OpenSC, DNIe or any user-chosen module, with PIN entry). The last choice is remembered.
  - **PAdES-B-T**: optional RFC 3161 timestamp from a configurable TSA (default `http://timestamp.digicert.com`), embedded as `id-aa-signatureTimeStampToken`.
  - **Signer trust validation**: builds the certificate chain from the CMS certificates and trust anchors (OS root store + user-trusted certificates), checks signatures, validity at signing time (trusted timestamp or claimed signing time), basic constraints and key usage. Timestamp tokens and document timestamps (`ETSI.RFC3161`) are verified.
  - **Revocation**: embedded data first (DSS, `adbe-revocationInfoArchival`, CMS CRLs), then online **OCSP** with **CRL** fallback on a background thread — the offline result is shown instantly and refined when the network answers.
  - Green / yellow / red status distinguishes "intact and trusted" from "intact but signer not trusted or revocation unknown" and "revoked / tampered"; the signatures panel shows chain, revocation and timestamp details and lets you trust a signer's root or import certificates (`.cer/.crt/.pem`) and EU/national **Trusted Lists (TSL XML)**. *The TSL's own XML signature is not verified, so importing a list is an explicit user decision.* User anchors live in `trusted-certs/` inside the app config folder.

- **Multi-language UI (`azahar-i18n`)**
  - Built-in Spanish (`es`) and English (`en`) with automatic system locale detection and live language switching.
  - Extensible by loading external JSON translation files (`Translator::from_file`).

- **Lightweight desktop app (`azahar-app`)**
  - Native cross-platform UI built with `egui`/`eframe` (no WebView or Electron).
  - Official **Azahar PDF Reader** icon embedded in the executable (`.rsrc`), window chrome, and home screen.
  - Asynchronous render worker with LRU cache for smooth navigation.
  - Drag-and-drop `.pdf` opening, thumbnails, document properties, signature inspector, signing dialog, and light/dark themes.
  - Back/forward navigation history across link, outline, thumbnail and go-to-page jumps.
  - Page labels (`/PageLabels`): roman numerals and prefixed labels appear in the page box, the thumbnails, and go-to-page input.
  - Open documents reload automatically when the file changes on disk, keeping the page and zoom; unsaved annotations or form input are never discarded without asking (`F5` reloads manually).
  - Search with match case, whole words and ignore accents options, plus a sidebar list of every match with its surrounding text.
  - Annotations: highlight, underline, strike-out, freehand, sticky notes, text boxes, rectangles, arrows and stamps (Approved, Reviewed, Confidential…) with a colour palette and a configurable author. Pending annotations can be selected, moved, recoloured and deleted; existing ones can be deleted too.
  - Comments sidebar listing every annotation (author, date, text) with a filter and jump-to; embedded attachments sidebar (open or save, with a safety prompt and executables only saveable); optional content (layers) sidebar to show/hide layers.
  - `Save` writes changes (annotations, deletions, form input) back to the file atomically; `Save copy` writes elsewhere. Required form fields are checked before saving, forms can be reset, and closing a tab or the app with unsaved changes asks first.
  - Snapshot tool (copy an area or page as an image), export page as PNG, zoom-to-area tool, email the document (system mail client) and show it in the file manager.
  - External links ask for confirmation before opening (configurable). Preferences dialog: default zoom on open, annotation author, high-contrast mode and link confirmation. Screen-reader labels and keyboard focus rings on toolbar buttons.
  - Keyboard shortcuts (`Cmd` replaces `Ctrl` on macOS); press `F1` or the keyboard button in the top bar to see them in the app:

    | Shortcut | Action |
    | --- | --- |
    | `Ctrl+O` / `Ctrl+W` | Open a PDF / close the current tab |
    | `Ctrl+S` / `Ctrl+Shift+S` / `Ctrl+P` | Save / save a copy / print |
    | `Ctrl+F`, `F3` / `Shift+F3` | Find in document, next / previous match |
    | `Ctrl+G` | Go to page |
    | `Ctrl+A` / `Ctrl+C` | Select all text on the page / copy selection |
    | `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
    | `Ctrl++` / `Ctrl+-` / `Ctrl+0`, `Ctrl`+scroll wheel | Zoom in / out / actual size, smooth zoom |
    | `PgDn` / `PgUp`, `→` / `←` | Next / previous page |
    | `Home` / `End` | First / last page |
    | `↑` / `↓` | Scroll the page |
    | `Del` / `⌫` | Delete the selected annotation |
    | `Alt+←` / `Alt+→` (also `Cmd+[` / `Cmd+]` on macOS, mouse back/forward buttons) | Back / forward in navigation history |
    | `F5` | Reload the document from disk |
    | `F11` | Slideshow (full screen) |
    | `Esc` | Cancel tool, close search, clear selection, or exit slideshow |
    | `F1` | Show keyboard shortcuts |

## Build and usage

```sh
# Run the full workspace test suite
cargo test --workspace

# Build optimized release binaries
cargo build --release -p azahar-arena -p azahar-app

# Run the PDF-Arena adapter
./target/release/azahar-arena document.pdf 1000 output 1

# Launch the desktop reader
./target/release/azahar-pdf-reader document.pdf
```

## Workspace layout

- `crates/azahar-engine` — Pure-Rust PDF rendering engine
- `crates/azahar-arena` — CLI adapter for PDF-Arena
- `crates/azahar-i18n` — Typed translations (`es`, `en` + external JSON files)
- `crates/azahar-sign` — PAdES-B/B-T / PKCS#7 signing (files, OS store, PKCS#11), verification, trust and revocation
- `crates/azahar-app` — Lightweight desktop UI (`egui`/`eframe`)
- `arena/` — Azahar metadata and PDF-Arena submission guide

## License and third-party notices

[MIT](LICENSE) — See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party component license notices (`hayro-jbig2`, `hayro-jpeg2000`, `pdf-standard-fonts`/PDFium, `zlib-rs`, etc.).
