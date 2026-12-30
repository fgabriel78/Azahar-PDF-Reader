# Third-Party Notices

Azahar PDF Reader (`azahar-engine`, `azahar-arena`, `azahar-sign`, `azahar-i18n`, `azahar-app`) is licensed under the [MIT License](LICENSE).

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

## Adobe CMap Resources (`adobe_japan1_ucs2.zlib`, `predefined_cjk_cmaps.zlib`)
- **Upstream origin**: [Adobe CMap Resources](https://github.com/adobe-type-tools/cmap-resources), distributed with Poppler Data 0.4.12 for the predefined CJK pack.
- **Usage**: Adobe-Japan1 CID-to-Unicode fallback and bundled predefined Chinese, Japanese, and Korean CMaps.

Copyright 1990-2019 Adobe. All rights reserved.

Copyright 1990-2022 Adobe. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
3. Neither the name of Adobe nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

## Other notable Rust dependencies
- `ttf-parser` (MIT OR Apache-2.0) — TrueType/OpenType/CFF font outline parsing.
- `moxcms` (BSD-3-Clause OR Apache-2.0) — ICC color profile transforms.
- `image` / `zune-jpeg` (MIT OR Apache-2.0) — `DCTDecode` JPEG image decoding.
- `rayon` (MIT OR Apache-2.0) — Data-parallel rasterization and shading evaluation.
- `egui` / `eframe` (MIT OR Apache-2.0) — Native desktop UI (`azahar-app`).
