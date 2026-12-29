# Third-Party Notices

Azahar PDF Reader (`velopdf-engine`, `velopdf-arena`, `velopdf-sign`, `velopdf-i18n`, `velopdf-app`) is licensed under the [MIT License](LICENSE).

This project incorporates the following third-party Rust crates and bundled data assets from crates.io, whose respective licenses and copyright notices are acknowledged below:

## Hayro (`hayro-jbig2`, `hayro-jpeg2000`)
- **Author**: Laurenz Stampfl (Hayro project, https://github.com/LaurenzV/hayro)
- **License**: Dual-licensed under Apache-2.0 or MIT
- **Usage**: Pure-Rust `JBIG2Decode` (`hayro-jbig2`) and `JPXDecode` / JPEG 2000 (`hayro-jpeg2000`) image decoders.

## PDFium Standard 14 Fonts (`pdf-standard-fonts`)
- **Upstream origin**: Standard 14 Type 1/TrueType font data derived from Google PDFium / Foxit (bundled via the `pdf-standard-fonts` crate)
- **License**: Apache-2.0 / BSD-3-Clause (see the `pdf-standard-fonts` crate license and PDFium `NOTICE` / `LICENSE`)
- **Usage**: Fallback outlines and metrics for the 14 standard PDF fonts when not embedded in the document.

## zlib-rs (`flate2` with `zlib-rs` backend)
- **License**: zlib License (zlib-rs) / MIT OR Apache-2.0 (flate2)
- **Usage**: Pure-Rust SIMD `FlateDecode` decompression.

## Adobe CMap Resources (`adobe_japan1_ucs2.zlib`)
- **Upstream origin**: Adobe `cmap-resources` (`Adobe-Japan1-7/CMap/UniJIS-*`, https://github.com/adobe-type-tools/cmap-resources)
- **License**: BSD-3-Clause (Copyright Adobe Systems Incorporated)
- **Usage**: Compact Adobe-Japan1 CID-to-Unicode lookup table for non-embedded Japanese `CIDFont` fonts using `/Identity-H` / `/Identity-V` without `/ToUnicode`.

## Other notable Rust dependencies
- `ttf-parser` (MIT OR Apache-2.0) — TrueType/OpenType/CFF font outline parsing.
- `moxcms` (BSD-3-Clause OR Apache-2.0) — ICC color profile transforms.
- `image` / `zune-jpeg` (MIT OR Apache-2.0) — `DCTDecode` JPEG image decoding.
- `rayon` (MIT OR Apache-2.0) — Data-parallel rasterization and shading evaluation.
- `egui` / `eframe` (MIT OR Apache-2.0) — Native desktop UI (`velopdf-app`).
