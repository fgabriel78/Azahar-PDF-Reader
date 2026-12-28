use std::io::Read;

use flate2::read::ZlibDecoder;

use crate::limits::{Limits, PdfError, Result};
use crate::object::{Dict, PdfObject};

/// Decoded image pixels returned by DCTDecode (or other image-only filters).
#[derive(Debug, Clone)]
pub struct DecodedJpeg {
    pub width: u32,
    pub height: u32,
    pub channels: u8, // 1=Gray, 3=RGB, 4=CMYK
    pub data: Vec<u8>,
}

/// Decoded image pixels returned by JPXDecode (via pure-Rust `hayro-jpeg2000`).
#[derive(Debug, Clone)]
pub struct DecodedJpx {
    pub width: u32,
    pub height: u32,
    pub channels: u8, // color channels (excluding optional alpha)
    pub has_alpha: bool,
    pub data: Vec<u8>, // interleaved u8: `channels + usize::from(has_alpha)` bytes/px
}

/// Extract ordered list of filter names and optional DecodeParms dictionaries.
pub fn extract_filters<'a>(dict: &'a Dict) -> (Vec<&'a str>, Vec<Option<&'a Dict>>) {
    let names: Vec<&str> = match dict.get("Filter") {
        Some(PdfObject::Name(n)) => vec![n.as_str()],
        Some(PdfObject::Array(arr)) => arr.iter().filter_map(|o| o.as_name()).collect(),
        _ => Vec::new(),
    };
    let parms: Vec<Option<&Dict>> = match dict.get("DecodeParms") {
        Some(PdfObject::Dict(d)) => vec![Some(d)],
        Some(PdfObject::Array(arr)) => arr.iter().map(|o| o.as_dict()).collect(),
        _ => Vec::new(),
    };
    (names, parms)
}

/// Apply all non-image stream filters in sequence, bounded by `limits.max_stream_decode_bytes`.
pub fn decode_stream_bytes(raw: &[u8], dict: &Dict, limits: &Limits) -> Result<Vec<u8>> {
    let (names, parms) = extract_filters(dict);
    if names.is_empty() {
        if raw.len() > limits.max_stream_decode_bytes {
            return Err(PdfError::LimitExceeded("raw stream size"));
        }
        return Ok(raw.to_vec());
    }
    let mut current = raw.to_vec();
    for (idx, name) in names.iter().enumerate() {
        let parm = parms.get(idx).copied().flatten();
        current = match *name {
            "FlateDecode" | "Fl" => decode_flate(&current, parm, limits)?,
            "ASCIIHexDecode" | "AHx" => decode_ascii_hex(&current, limits)?,
            "ASCII85Decode" | "A85" => decode_ascii85(&current, limits)?,
            "RunLengthDecode" | "RL" => decode_run_length(&current, limits)?,
            "LZWDecode" | "LZW" => decode_lzw(&current, parm, limits)?,
            "CCITTFaxDecode" | "CCF" => crate::ccitt::decode_ccitt(&current, parm, limits)?,
            "JBIG2Decode" => decode_jbig2(&current, None, limits)?,
            "DCTDecode" | "DCT" | "JPXDecode" => {
                // Leave image-only filters intact if caller wants raw bytes.
                return Ok(current);
            }
            other => return Err(PdfError::UnsupportedFilter(other.to_string())),
        };
    }
    Ok(current)
}

/// Decode a JBIG2Decode stream using pure-Rust `hayro-jbig2` (MIT/Apache-2.0, `#![forbid(unsafe_code)]`),
/// returning packed 1-bit-per-pixel rows (MSB first, PDF polarity: 0=black, 1=white).
pub fn decode_jbig2(raw: &[u8], globals_data: Option<&[u8]>, limits: &Limits) -> Result<Vec<u8>> {
    let settings = hayro_jbig2::DecodeSettings {
        strict: false,
        memory_limit: Some(limits.max_stream_decode_bytes.min(256 * 1024 * 1024)),
        cancel: None,
    };
    let globals = match globals_data {
        Some(g) if !g.is_empty() => Some(
            hayro_jbig2::Globals::new(g, &settings)
                .map_err(|e| PdfError::FilterError(format!("JBIG2 globals: {e:?}")))?,
        ),
        _ => None,
    };
    let page = hayro_jbig2::Page::new_embedded(raw, globals.as_ref(), &settings)
        .map_err(|e| PdfError::FilterError(format!("JBIG2 page parse: {e:?}")))?;
    let w = page.width();
    let h = page.height();
    if w == 0 || h == 0 {
        return Ok(Vec::new());
    }
    if (w as u64).saturating_mul(h as u64) > limits.max_image_pixels {
        return Err(PdfError::LimitExceeded("JBIG2 image pixel count"));
    }
    let bitmap = page
        .decode()
        .map_err(|e| PdfError::FilterError(format!("JBIG2 decode: {e:?}")))?;
    let row_bytes = (w as usize + 7) / 8;
    let out_len = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| PdfError::LimitExceeded("JBIG2 output size"))?;
    let mut out = Vec::with_capacity(out_len);
    for row in bitmap.rows() {
        let mut emitted = 0usize;
        for &word in row {
            // `hayro-jbig2` stores 1=black, 0=white; PDF expects 0=black, 1=white.
            let inv = (!word).to_be_bytes();
            let take = (row_bytes - emitted).min(4);
            out.extend_from_slice(&inv[..take]);
            emitted += take;
            if emitted >= row_bytes {
                break;
            }
        }
        while emitted < row_bytes {
            out.push(0xFF);
            emitted += 1;
        }
    }
    Ok(out)
}

/// Decode a JPEG 2000 stream payload using pure-Rust `hayro-jpeg2000` (MIT/Apache-2.0, `#![forbid(unsafe_code)]`).
pub fn decode_jpx(data: &[u8], limits: &Limits) -> Result<DecodedJpx> {
    let mut settings = hayro_jpeg2000::DecodeSettings {
        resolve_palette_indices: true,
        strict: false,
        target_resolution: None,
        cancel: None,
    };
    let mut image = hayro_jpeg2000::Image::new(data, &settings)
        .map_err(|e| PdfError::FilterError(format!("JPX header: {e:?}")))?;
    let orig_w = image.width();
    let orig_h = image.height();
    if orig_w == 0 || orig_h == 0 {
        return Err(PdfError::FilterError("JPX empty dimensions".to_string()));
    }
    if (orig_w as u64).saturating_mul(orig_h as u64) > limits.max_image_pixels {
        return Err(PdfError::LimitExceeded("JPX image pixel count"));
    }
    let has_alpha = image.has_alpha();
    let channels = match image.color_space() {
        hayro_jpeg2000::ColorSpace::Gray => 1u8,
        hayro_jpeg2000::ColorSpace::RGB => 3u8,
        hayro_jpeg2000::ColorSpace::CMYK => 4u8,
        hayro_jpeg2000::ColorSpace::Unknown { num_channels } => *num_channels,
        hayro_jpeg2000::ColorSpace::Icc { num_channels, .. } => *num_channels,
    };
    if channels == 0 || channels > 8 {
        return Err(PdfError::LimitExceeded("JPX component count"));
    }
    let max_bytes = limits.max_stream_decode_bytes.min(256 * 1024 * 1024) as u64;
    let downsampled = (orig_w as u64).saturating_mul(orig_h as u64) > 16_000_000;
    let (est_w, est_h) = if downsampled {
        settings.target_resolution = Some((2048, 2048));
        image = hayro_jpeg2000::Image::new(data, &settings)
            .map_err(|e| PdfError::FilterError(format!("JPX header: {e:?}")))?;
        (image.width(), image.height())
    } else {
        (orig_w, orig_h)
    };
    let est_bytes = (est_w as u64)
        .saturating_mul(est_h as u64)
        .saturating_mul((channels as u64 + u64::from(has_alpha)).max(1))
        .saturating_mul(4);
    if est_bytes > max_bytes {
        return Err(PdfError::LimitExceeded("JPX decoded buffer size"));
    }
    let mut ctx = hayro_jpeg2000::DecoderContext::default();
    let decoded = image
        .decode(&mut ctx)
        .map_err(|e| PdfError::FilterError(format!("JPX decode: {e:?}")))?;
    let bytes = decoded
        .data_u8()
        .map_err(|e| PdfError::FilterError(format!("JPX data_u8: {e:?}")))?;
    let stride = (channels as usize + usize::from(has_alpha)).max(1);
    let pixels = bytes.len() / stride;
    let (dec_w, dec_h) = if pixels == (est_w as usize) * (est_h as usize) {
        (est_w, est_h)
    } else {
        // DWT resolution reductions halve dimensions (ceil) per level.
        let mut found = None;
        for r in 0..16u32 {
            let d = 1u64 << r;
            let w = ((orig_w as u64 + d - 1) / d) as u32;
            let h = ((orig_h as u64 + d - 1) / d) as u32;
            if (w as usize) * (h as usize) == pixels {
                found = Some((w, h));
                break;
            }
        }
        found.ok_or_else(|| PdfError::FilterError("JPX decoded size mismatch".to_string()))?
    };
    Ok(DecodedJpx {
        width: dec_w,
        height: dec_h,
        channels,
        has_alpha,
        data: bytes,
    })
}

/// Decode a JPEG stream payload with `jpeg-decoder`.
pub fn decode_jpeg(data: &[u8], limits: &Limits) -> Result<DecodedJpeg> {
    decode_jpeg_with_options(data, None, limits)
}

fn run_jpeg_decoder(bytes: &[u8], limits: &Limits) -> Result<DecodedJpeg> {
    let mut decoder = jpeg_decoder::Decoder::new(bytes);
    decoder
        .read_info()
        .map_err(|e| PdfError::FilterError(format!("JPEG header: {e}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| PdfError::FilterError("missing JPEG info".to_string()))?;
    let pixels = (info.width as u64) * (info.height as u64);
    if pixels > limits.max_image_pixels {
        return Err(PdfError::LimitExceeded("JPEG image pixel count"));
    }
    let decoded = decoder
        .decode()
        .map_err(|e| PdfError::FilterError(format!("JPEG decode: {e}")))?;
    let channels = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => 1,
        jpeg_decoder::PixelFormat::RGB24 => 3,
        jpeg_decoder::PixelFormat::CMYK32 => 4,
        jpeg_decoder::PixelFormat::L16 => {
            let out: Vec<u8> = decoded.chunks_exact(2).map(|c| c[0]).collect();
            return Ok(DecodedJpeg {
                width: info.width as u32,
                height: info.height as u32,
                channels: 1,
                data: out,
            });
        }
    };
    Ok(DecodedJpeg {
        width: info.width as u32,
        height: info.height as u32,
        channels,
        data: decoded,
    })
}

/// Decode a JPEG stream payload with optional PDF `/ColorTransform` override.
pub fn decode_jpeg_with_options(
    data: &[u8],
    color_transform: Option<i64>,
    limits: &Limits,
) -> Result<DecodedJpeg> {
    let trimmed = if data.starts_with(&[0xFF, 0xD8]) {
        data
    } else if let Some(pos) = data.windows(2).position(|w| w == [0xFF, 0xD8]) {
        &data[pos..]
    } else {
        data
    };

    let patched: Option<Vec<u8>> = if color_transform == Some(0)
        && trimmed.starts_with(&[0xFF, 0xD8])
        && !has_adobe_app14(trimmed)
    {
        const ADOBE_APP14_NO_TRANSFORM: [u8; 16] = [
            0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut buf = Vec::with_capacity(trimmed.len() + ADOBE_APP14_NO_TRANSFORM.len());
        buf.extend_from_slice(&trimmed[..2]);
        buf.extend_from_slice(&ADOBE_APP14_NO_TRANSFORM);
        buf.extend_from_slice(&trimmed[2..]);
        Some(buf)
    } else {
        None
    };

    let first_bytes = patched.as_deref().unwrap_or(trimmed);
    let mut last_err = match run_jpeg_decoder(first_bytes, limits) {
        Ok(img) => return Ok(img),
        Err(e) => e,
    };

    if patched.is_some() {
        match run_jpeg_decoder(trimmed, limits) {
            Ok(img) => return Ok(img),
            Err(e) => last_err = e,
        }
    }

    if !first_bytes.ends_with(&[0xFF, 0xD9]) {
        let mut with_eoi = Vec::with_capacity(first_bytes.len() + 2);
        with_eoi.extend_from_slice(first_bytes);
        with_eoi.extend_from_slice(&[0xFF, 0xD9]);
        if let Ok(img) = run_jpeg_decoder(&with_eoi, limits) {
            return Ok(img);
        }
    }

    Err(last_err)
}

fn has_adobe_app14(data: &[u8]) -> bool {
    let mut i = 2usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            break;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if marker == 0xEE && seg_len >= 7 && &data[i + 2..i + 7] == b"Adobe" {
            return true;
        }
        i += seg_len;
    }
    false
}

pub fn decode_flate(raw: &[u8], parms: Option<&Dict>, limits: &Limits) -> Result<Vec<u8>> {
    let cap = limits.max_stream_decode_bytes;
    let decoder = ZlibDecoder::new(raw);
    let mut limited = decoder.take((cap as u64).saturating_add(1));
    let mut out = Vec::new();
    let res = limited.read_to_end(&mut out);
    if out.len() > cap {
        return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
    }
    if res.is_err() {
        // Fallback 1: if the stream has a valid zlib header but failed on a corrupt trailing
        // Adler-32 checksum (or truncated buffer), decode the inner deflate payload directly
        // so the final block is not discarded.
        if raw.len() > 2
            && (raw[0] & 0x0F) == 8
            && ((u16::from(raw[0]) * 256 + u16::from(raw[1])) % 31) == 0
        {
            let hdr = if (raw[1] & 0x20) != 0 { 6 } else { 2 };
            if hdr < raw.len() {
                let mut alt = Vec::new();
                let mut dec = flate2::read::DeflateDecoder::new(&raw[hdr..])
                    .take((cap as u64).saturating_add(1));
                let _ = dec.read_to_end(&mut alt);
                if alt.len() > cap {
                    return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
                }
                if alt.len() > out.len() {
                    out = alt;
                }
            }
        }
        // Fallback 2: try raw deflate from byte 0 (some PDFs omit the zlib header).
        if out.is_empty() {
            let mut raw_dec =
                flate2::read::DeflateDecoder::new(raw).take((cap as u64).saturating_add(1));
            raw_dec
                .read_to_end(&mut out)
                .map_err(|e| PdfError::FilterError(format!("FlateDecode: {e}")))?;
            if out.len() > cap {
                return Err(PdfError::LimitExceeded("FlateDecode bomb limit"));
            }
        }
    }
    apply_predictor(out, parms)
}

fn apply_predictor(data: Vec<u8>, parms: Option<&Dict>) -> Result<Vec<u8>> {
    let Some(p) = parms else {
        return Ok(data);
    };
    let predictor = p.get("Predictor").and_then(|o| o.as_int()).unwrap_or(1);
    if predictor == 1 {
        return Ok(data);
    }
    let colors = p.get("Colors").and_then(|o| o.as_int()).unwrap_or(1).clamp(1, 256) as usize;
    let bpc = p
        .get("BitsPerComponent")
        .and_then(|o| o.as_int())
        .unwrap_or(8)
        .clamp(1, 32) as usize;
    let columns = p.get("Columns").and_then(|o| o.as_int()).unwrap_or(1).max(1) as usize;
    if columns > 1_000_000 {
        return Err(PdfError::LimitExceeded("predictor columns"));
    }
    let bpp = (colors.saturating_mul(bpc) + 7) / 8;
    let row_bytes = (columns
        .saturating_mul(colors)
        .saturating_mul(bpc)
        .saturating_add(7))
        / 8;
    if row_bytes == 0 || row_bytes > 64 * 1024 * 1024 {
        return Ok(data);
    }

    if predictor == 2 {
        // TIFF Predictor 2 (horizontal differencing)
        let mut out = data;
        if bpc == 8 {
            for row in out.chunks_mut(row_bytes) {
                for i in colors..row.len() {
                    row[i] = row[i].wrapping_add(row[i - colors]);
                }
            }
        }
        return Ok(out);
    }

    if (10..=15).contains(&predictor) {
        let stride = row_bytes
            .checked_add(1)
            .ok_or_else(|| PdfError::LimitExceeded("PNG predictor stride"))?;
        if row_bytes > data.len().saturating_add(1) && data.len() > 0 {
            // Malformed or huge /Columns claiming more bytes per row than the entire stream.
            return Err(PdfError::LimitExceeded("PNG predictor row exceeds stream"));
        }
        let n_rows = (data.len() + stride - 1) / stride;
        let out_len = n_rows
            .checked_mul(row_bytes)
            .ok_or_else(|| PdfError::LimitExceeded("PNG predictor output size"))?;
        if out_len > 512 * 1024 * 1024 {
            return Err(PdfError::LimitExceeded("PNG predictor output size"));
        }
        let mut out = Vec::with_capacity(out_len);
        let mut prev = vec![0u8; row_bytes];
        let mut cur = vec![0u8; row_bytes];
        for r in 0..n_rows {
            let start = r * stride;
            if start >= data.len() {
                break;
            }
            let filter_type = data[start];
            let src_end = (start + 1 + row_bytes).min(data.len());
            let src = &data[start + 1..src_end];
            cur.fill(0);
            let len = src.len();
            match filter_type {
                0 => cur[..len].copy_from_slice(src),
                1 => {
                    for i in 0..len {
                        let left = if i >= bpp { cur[i - bpp] } else { 0 };
                        cur[i] = src[i].wrapping_add(left);
                    }
                }
                2 => {
                    for i in 0..len {
                        cur[i] = src[i].wrapping_add(prev[i]);
                    }
                }
                3 => {
                    for i in 0..len {
                        let left = if i >= bpp { cur[i - bpp] as u16 } else { 0 };
                        let up = prev[i] as u16;
                        cur[i] = src[i].wrapping_add(((left + up) / 2) as u8);
                    }
                }
                4 => {
                    for i in 0..len {
                        let left = if i >= bpp { cur[i - bpp] } else { 0 };
                        let up = prev[i];
                        let ul = if i >= bpp { prev[i - bpp] } else { 0 };
                        cur[i] = src[i].wrapping_add(paeth(left, up, ul));
                    }
                }
                _ => {
                    cur[..len].copy_from_slice(src);
                }
            }
            out.extend_from_slice(&cur[..len]);
            std::mem::swap(&mut prev, &mut cur);
        }
        return Ok(out);
    }

    Ok(data)
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i32;
    let b = b as i32;
    let c = c as i32;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

pub fn decode_ascii_hex(raw: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() / 2);
    let mut high: Option<u8> = None;
    for &b in raw {
        if b == b'>' {
            break;
        }
        if let Some(v) = crate::lexer::hex_val(b) {
            if let Some(h) = high.take() {
                out.push((h << 4) | v);
            } else {
                high = Some(v);
            }
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("ASCIIHexDecode size"));
            }
        }
    }
    if let Some(h) = high {
        out.push(h << 4);
    }
    Ok(out)
}

pub fn decode_ascii85(raw: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() * 4 / 5);
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if matches!(b, 0 | 9 | 10 | 12 | 13 | 32) {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && count == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("ASCII85Decode size"));
            }
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            continue;
        }
        group[count] = (b - b'!') as u32;
        count += 1;
        if count == 5 {
            let mut val: u64 = 0;
            for &g in &group {
                val = val * 85 + g as u64;
            }
            if val > u32::MAX as u64 {
                return Err(PdfError::FilterError("ASCII85 overflow".to_string()));
            }
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("ASCII85Decode size"));
            }
        }
    }
    if count >= 2 {
        for slot in &mut group[count..] {
            *slot = 84;
        }
        let mut val: u64 = 0;
        for &g in &group {
            val = val * 85 + g as u64;
        }
        let bytes = (val.min(u32::MAX as u64) as u32).to_be_bytes();
        out.extend_from_slice(&bytes[..count - 1]);
    }
    Ok(out)
}

pub fn decode_run_length(raw: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let len = raw[i];
        i += 1;
        if len == 128 {
            break;
        } else if len < 128 {
            let n = (len as usize) + 1;
            let end = (i + n).min(raw.len());
            out.extend_from_slice(&raw[i..end]);
            i = end;
        } else {
            let n = 257 - (len as usize);
            let Some(&byte) = raw.get(i) else {
                break;
            };
            i += 1;
            if out.len().saturating_add(n) > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("RunLengthDecode size"));
            }
            out.resize(out.len() + n, byte);
        }
        if out.len() > limits.max_stream_decode_bytes {
            return Err(PdfError::LimitExceeded("RunLengthDecode size"));
        }
    }
    Ok(out)
}

pub fn decode_lzw(raw: &[u8], parms: Option<&Dict>, limits: &Limits) -> Result<Vec<u8>> {
    let early_change = parms
        .and_then(|d| d.get("EarlyChange"))
        .and_then(|o| o.as_int())
        .unwrap_or(1)
        != 0;
    let mut reader = BitReader::new(raw);
    let mut code_size = 9usize;
    let mut table: Vec<Vec<u8>> = (0..=255u8).map(|b| vec![b]).collect();
    table.push(Vec::new()); // 256: clear
    table.push(Vec::new()); // 257: EOD

    let mut out = Vec::new();
    let mut prev: Option<Vec<u8>> = None;

    while let Some(code) = reader.read_bits(code_size) {
        if code == 257 {
            break;
        }
        if code == 256 {
            table.truncate(258);
            code_size = 9;
            prev = None;
            continue;
        }
        let entry = if (code as usize) < table.len() {
            table[code as usize].clone()
        } else if (code as usize) == table.len() {
            if let Some(ref p) = prev {
                let mut e = p.clone();
                if let Some(&first) = p.first() {
                    e.push(first);
                }
                e
            } else {
                return Err(PdfError::FilterError("LZW invalid code".to_string()));
            }
        } else {
            return Err(PdfError::FilterError("LZW code out of range".to_string()));
        };
        if out.len().saturating_add(entry.len()) > limits.max_stream_decode_bytes {
            return Err(PdfError::LimitExceeded("LZWDecode size"));
        }
        out.extend_from_slice(&entry);
        if let Some(ref p) = prev {
            if table.len() < 4096 {
                let mut new_entry = p.clone();
                if let Some(&first) = entry.first() {
                    new_entry.push(first);
                }
                table.push(new_entry);
                let next_len = table.len() + usize::from(early_change);
                if next_len == 512 && code_size == 9 {
                    code_size = 10;
                } else if next_len == 1024 && code_size == 10 {
                    code_size = 11;
                } else if next_len == 2048 && code_size == 11 {
                    code_size = 12;
                }
            }
        }
        prev = Some(entry);
    }

    apply_predictor(out, parms)
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let total_bits = self.data.len() * 8;
        if self.bit_pos + n > total_bits {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            let byte = self.data[self.bit_pos / 8];
            let shift = 7 - (self.bit_pos % 8);
            val = (val << 1) | (((byte >> shift) & 1) as u32);
            self.bit_pos += 1;
        }
        Some(val)
    }
}
