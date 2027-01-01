use std::io::Read;

use flate2::read::ZlibDecoder;
use rayon::prelude::*;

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
/// `min_size`, as a fraction of the full image size per axis, lets the decoder skip wavelet
/// resolution levels as long as its output still covers at least that fraction.
pub fn decode_jpx(data: &[u8], min_size: Option<(f64, f64)>, limits: &Limits) -> Result<DecodedJpx> {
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
    let reduced = min_size
        .map(|(fx, fy)| (((orig_w as f64 * fx).ceil() as u32).max(1), ((orig_h as f64 * fy).ceil() as u32).max(1)))
        .filter(|&(tw, th)| tw <= orig_w / 2 && th <= orig_h / 2);
    let (est_w, est_h) = if downsampled || reduced.is_some() {
        settings.target_resolution = Some(match reduced {
            Some((tw, th)) if downsampled => (tw.min(2048), th.min(2048)),
            Some(t) => t,
            None => (2048, 2048),
        });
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

/// `min_size`, as a fraction of the full JPEG size per axis, lets the decoder use a reduced
/// IDCT (1/2, 1/4, or 1/8 scale) whose output still covers at least that fraction.
fn run_jpeg_decoder(bytes: &[u8], limits: &Limits, min_size: Option<(f64, f64)>) -> Result<DecodedJpeg> {
    if let Some(img) = run_zune_decoder(bytes, limits, min_size) {
        return Ok(img);
    }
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
    let (mut width, mut height) = (info.width, info.height);
    if let Some((fx, fy)) = min_size {
        // `Decoder::scale` accepts a scale when *either* axis reaches the request, so pick the
        // smallest scale (in eighths) that satisfies both axes and request exactly its size.
        let need = |full: u16, f: f64| (full as f64 * f).ceil() as u32;
        let scaled = |full: u16, s: u32| (full as u32 * s).div_ceil(8);
        let (nw, nh) = (need(info.width, fx), need(info.height, fy));
        let s = [1u32, 2, 4]
            .into_iter()
            .find(|&s| scaled(info.width, s) >= nw && scaled(info.height, s) >= nh)
            .unwrap_or(8);
        if s < 8 {
            let req = (scaled(info.width, s) as u16, scaled(info.height, s) as u16);
            match decoder.scale(req.0, req.1) {
                Ok((sw, sh)) if (sw as u32) >= nw && (sh as u32) >= nh => (width, height) = (sw, sh),
                _ => {
                    decoder
                        .scale(info.width, info.height)
                        .map_err(|e| PdfError::FilterError(format!("JPEG scale: {e}")))?;
                }
            }
        }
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
                width: width as u32,
                height: height as u32,
                channels: 1,
                data: out,
            });
        }
    };
    Ok(DecodedJpeg {
        width: width as u32,
        height: height as u32,
        channels,
        data: decoded,
    })
}

/// Colour model `jpeg-decoder` assigns to an 8-bit JPEG (component IDs, JFIF, then the Adobe
/// APP14 transform), or `None` when it would reject the file or the header is not plain
/// sequential/progressive Huffman 8-bit.
fn jpeg_decoder_color_model(data: &[u8]) -> Option<zune_jpeg::zune_core::colorspace::ColorSpace> {
    use zune_jpeg::zune_core::colorspace::ColorSpace as Zcs;
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let (mut ids, mut is_jfif, mut adobe): (Option<Vec<u8>>, bool, Option<u8>) = (None, false, None);
    let mut i = 2usize;
    loop {
        while i < data.len() && data[i] != 0xFF {
            i += 1;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        let marker = *data.get(i)?;
        i += 1;
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([*data.get(i)?, *data.get(i + 1)?]) as usize;
        let body = data.get(i + 2..i + len.max(2))?;
        match marker {
            0xC0..=0xC2 => {
                if body.len() < 6 || body[0] != 8 || ids.is_some() {
                    return None;
                }
                let nf = body[5] as usize;
                ids = Some((0..nf).map(|c| body.get(6 + c * 3).copied()).collect::<Option<_>>()?);
            }
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return None,
            0xE0 if body.len() >= 5 && &body[..5] == b"JFIF\0" => is_jfif = true,
            0xEE if body.len() >= 12 && &body[..6] == b"Adobe\0" => adobe = Some(body[11]),
            0xDA => break,
            _ => {}
        }
        i += len;
    }
    let ids = ids?;
    match ids.len() {
        1 => Some(Zcs::Luma),
        3 => match (ids[0], ids[1], ids[2]) {
            (1, 2, 3) => Some(Zcs::YCbCr),
            (82, 71, 66) => Some(Zcs::RGB),
            (1, 34, 35) | (114, 103, 98) => None,
            _ if is_jfif => Some(Zcs::YCbCr),
            _ => match adobe {
                Some(0) => Some(Zcs::RGB),
                Some(1) | None => Some(Zcs::YCbCr),
                _ => None,
            },
        },
        4 => match adobe {
            Some(0) | None => Some(Zcs::CMYK),
            Some(2) => Some(Zcs::YCCK),
            _ => None,
        },
        _ => None,
    }
}

/// Fast path for [`run_jpeg_decoder`] using `zune-jpeg`, returning samples in the same layout
/// as `jpeg-decoder` (four-component images as inverted CMYK, YCCK as `[R, G, B, 255 - K]`).
/// Returns `None` whenever the two decoders could disagree on the colour model, so the caller
/// falls back to `jpeg-decoder`.
fn run_zune_decoder(bytes: &[u8], limits: &Limits, min_size: Option<(f64, f64)>) -> Option<DecodedJpeg> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace as Zcs;
    use zune_jpeg::zune_core::options::DecoderOptions;
    use zune_jpeg::{JpegDecoder, JpegScale};

    let model = jpeg_decoder_color_model(bytes)?;
    let (out_cs, channels) = match model {
        Zcs::Luma => (Zcs::Luma, 1u8),
        Zcs::YCbCr | Zcs::RGB => (Zcs::RGB, 3),
        _ => (Zcs::CMYK, 4),
    };
    let options = DecoderOptions::default()
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .jpeg_set_out_colorspace(out_cs);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    if decoder.input_colorspace()? != model {
        return None;
    }
    let (fw, fh) = decoder.dimensions()?;
    if fw == 0 || fh == 0 || (fw as u64) * (fh as u64) > limits.max_image_pixels {
        return None;
    }
    let scale = min_size.and_then(|(fx, fy)| {
        let (nw, nh) = ((fw as f64 * fx).ceil() as usize, (fh as f64 * fy).ceil() as usize);
        [JpegScale::Eighth, JpegScale::Quarter, JpegScale::Half]
            .into_iter()
            .find(|&s| decoder.scaled_dimensions(s).is_some_and(|(sw, sh)| sw >= nw && sh >= nh))
    });
    let banded = (u64::from(fw as u32) * u64::from(fh as u32) >= 1 << 20)
        .then(|| decode_restart_bands(bytes, options, scale, (fw, fh), channels))
        .flatten()
        .filter(|&(w, h, _)| Some((w, h)) == scale.map_or(Some((fw, fh)), |s| decoder.scaled_dimensions(s)));
    let (width, height, mut data) = match (banded, scale) {
        (Some(b), _) => b,
        (None, Some(s)) => {
            let (sw, sh) = decoder.scaled_dimensions(s)?;
            let mut out = vec![0u8; decoder.scaled_output_buffer_size(s)?];
            decoder.decode_scaled_into(s, &mut out).ok()?;
            (sw, sh, out)
        }
        (None, None) => {
            let out = decoder.decode().ok()?;
            (fw, fh, out)
        }
    };
    if data.len() != width * height * channels as usize {
        return None;
    }
    if channels == 4 {
        for b in &mut data {
            *b = 255 - *b;
        }
    }
    Some(DecodedJpeg {
        width: width as u32,
        height: height as u32,
        channels,
        data,
    })
}

/// Decode a baseline JPEG whose restart intervals each cover whole MCU rows as horizontal bands
/// in parallel. Every band is a standalone JPEG (the original headers with the band height,
/// then its intervals with renumbered RST markers). Only unsubsampled images qualify: their
/// blocks share nothing across rows, so the stitched rows are exactly what decoding the whole
/// image gives. `None` when the image does not qualify or anything disagrees.
fn decode_restart_bands(
    bytes: &[u8],
    options: zune_jpeg::zune_core::options::DecoderOptions,
    scale: Option<zune_jpeg::JpegScale>,
    (fw, fh): (usize, usize),
    channels: u8,
) -> Option<(usize, usize, Vec<u8>)> {
    use rayon::prelude::*;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::JpegDecoder;

    if bytes.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let (mut sof_at, mut restart, mut sos_end) = (None, 0usize, None);
    let mut nf = 0u8;
    let mut i = 2usize;
    while sos_end.is_none() {
        if *bytes.get(i)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(i + 1)?;
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([*bytes.get(i + 2)?, *bytes.get(i + 3)?]));
        let body = bytes.get(i + 4..i + 2 + len)?;
        match marker {
            0xC0 | 0xC1 => {
                if body.len() < 6 || body[0] != 8 || sof_at.is_some() {
                    return None;
                }
                nf = body[5];
                let comps = body.get(6..6 + 3 * usize::from(nf))?;
                if nf == 0 || comps.chunks(3).any(|c| c[1] != 0x11) {
                    return None;
                }
                sof_at = Some(i + 5);
            }
            0xC2..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return None,
            0xDD => restart = usize::from(u16::from_be_bytes([*body.first()?, *body.get(1)?])),
            0xDA => {
                if body.first() != Some(&nf) {
                    return None;
                }
                sos_end = Some(i + 2 + len);
            }
            _ => {}
        }
        i += 2 + len;
    }
    let (sof_at, sos_end) = (sof_at?, sos_end?);
    let mcus_per_row = fw.div_ceil(8);
    if restart == 0 || restart % mcus_per_row != 0 {
        return None;
    }
    let rows_per_interval = restart / mcus_per_row;
    let mcu_rows = fh.div_ceil(8);

    // Entropy-coded intervals, split at RSTn markers.
    let mut intervals: Vec<&[u8]> = Vec::new();
    let (mut start, mut j) = (sos_end, sos_end);
    loop {
        let k = j + memchr_ff(bytes.get(j..)?)?;
        let next = *bytes.get(k + 1)?;
        match next {
            0x00 => j = k + 2,
            0xFF => j = k + 1,
            0xD0..=0xD7 => {
                intervals.push(&bytes[start..k]);
                start = k + 2;
                j = start;
            }
            0xD9 => {
                intervals.push(&bytes[start..k]);
                break;
            }
            _ => return None,
        }
    }
    if intervals.len() != mcu_rows.div_ceil(rows_per_interval) || intervals.len() < 4 {
        return None;
    }

    let bands = rayon::current_num_threads().clamp(1, intervals.len());
    let per_band = intervals.len().div_ceil(bands);
    let pieces: Vec<Option<(usize, usize, Vec<u8>)>> = intervals
        .par_chunks(per_band)
        .enumerate()
        .map(|(b, chunk)| {
            let row0 = b * per_band * rows_per_interval * 8;
            let row1 = ((b * per_band + chunk.len()) * rows_per_interval * 8).min(fh);
            let band_h = u16::try_from(row1.checked_sub(row0)?).ok()?;
            let mut jpeg = Vec::with_capacity(sos_end + chunk.iter().map(|c| c.len() + 2).sum::<usize>() + 2);
            jpeg.extend_from_slice(&bytes[..sos_end]);
            jpeg[sof_at..sof_at + 2].copy_from_slice(&band_h.to_be_bytes());
            for (n, data) in chunk.iter().enumerate() {
                if n > 0 {
                    jpeg.extend_from_slice(&[0xFF, 0xD0 + ((n - 1) % 8) as u8]);
                }
                jpeg.extend_from_slice(data);
            }
            jpeg.extend_from_slice(&[0xFF, 0xD9]);
            let mut dec = JpegDecoder::new_with_options(ZCursor::new(&jpeg[..]), options);
            dec.decode_headers().ok()?;
            match scale {
                Some(s) => {
                    let (w, h) = dec.scaled_dimensions(s)?;
                    let mut out = vec![0u8; dec.scaled_output_buffer_size(s)?];
                    dec.decode_scaled_into(s, &mut out).ok()?;
                    Some((w, h, out))
                }
                None => {
                    let (w, h) = dec.dimensions()?;
                    Some((w, h, dec.decode().ok()?))
                }
            }
        })
        .collect();
    let width = pieces.first()?.as_ref()?.0;
    let mut height = 0usize;
    let mut data = Vec::new();
    for piece in pieces {
        let (w, h, out) = piece?;
        if w != width || out.len() != w * h * usize::from(channels) {
            return None;
        }
        height += h;
        if data.is_empty() {
            data.reserve(out.len() * bands);
        }
        data.extend_from_slice(&out);
    }
    Some((width, height, data))
}

fn memchr_ff(data: &[u8]) -> Option<usize> {
    data.iter().position(|&b| b == 0xFF)
}

/// Decode a JPEG stream payload with optional PDF `/ColorTransform` override.
pub fn decode_jpeg_with_options(
    data: &[u8],
    color_transform: Option<i64>,
    limits: &Limits,
) -> Result<DecodedJpeg> {
    decode_jpeg_scaled(data, color_transform, None, limits)
}

/// Like [`decode_jpeg_with_options`], optionally decoding at a reduced DCT scale that keeps at
/// least `min_size` (fractions of the full width and height).
pub fn decode_jpeg_scaled(
    data: &[u8],
    color_transform: Option<i64>,
    min_size: Option<(f64, f64)>,
    limits: &Limits,
) -> Result<DecodedJpeg> {
    let trimmed = if data.starts_with(&[0xFF, 0xD8]) {
        data
    } else if let Some(pos) = data.windows(2).position(|w| w == [0xFF, 0xD8]) {
        &data[pos..]
    } else {
        data
    };

    // Per ISO 32000 §7.4.8, when /DecodeParms /ColorTransform is absent, honor an explicit
    // Adobe APP14 transform=0 (RGB/CMYK no transform) even when SOF uses IDs (1,2,3),
    // since `jpeg-decoder` otherwise assumes (1,2,3) means YCbCr.
    let eff_ct = color_transform.or_else(|| {
        if detect_adobe_app14_transform(trimmed) == Some(0) {
            Some(0)
        } else {
            None
        }
    });

    let patched: Option<Vec<u8>> = if let Some(ct) = eff_ct {
        if (ct == 0 || ct == 1) && trimmed.starts_with(&[0xFF, 0xD8]) {
            patch_jpeg_color_transform(trimmed, ct)
        } else {
            None
        }
    } else {
        None
    };

    let first_bytes = patched.as_deref().unwrap_or(trimmed);
    let mut last_err = match run_jpeg_decoder(first_bytes, limits, min_size) {
        Ok(img) => return Ok(img),
        Err(e) => e,
    };

    if patched.is_some() {
        match run_jpeg_decoder(trimmed, limits, min_size) {
            Ok(img) => return Ok(img),
            Err(e) => last_err = e,
        }
    }

    if !first_bytes.ends_with(&[0xFF, 0xD9]) {
        let mut with_eoi = Vec::with_capacity(first_bytes.len() + 2);
        with_eoi.extend_from_slice(first_bytes);
        with_eoi.extend_from_slice(&[0xFF, 0xD9]);
        if let Ok(img) = run_jpeg_decoder(&with_eoi, limits, min_size) {
            return Ok(img);
        }
    }

    Err(last_err)
}

/// Scan JPEG markers for an Adobe APP14 (`FF EE`, `"Adobe\0"`) color-transform byte.
fn detect_adobe_app14_transform(data: &[u8]) -> Option<u8> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2usize;
    while i + 2 <= data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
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
        if marker == 0xEE && seg_len >= 14 && &data[i + 2..i + 8] == b"Adobe\0" {
            return Some(data[i + 13]);
        }
        i += seg_len;
    }
    None
}

/// Patch a JPEG stream's headers to honor PDF `/DecodeParms /ColorTransform` (`0` = no transform
/// for RGB/CMYK, `1` = YCbCr/YCCK). `jpeg-decoder` prioritizes SOF component IDs `(1,2,3)` as YCbCr
/// and `(b'R',b'G',b'B')` as RGB ahead of Adobe APP14, so we rewrite 3-component IDs in SOF/SOS
/// headers and ensure Adobe APP14 matches the requested transform.
fn patch_jpeg_color_transform(data: &[u8], ct: i64) -> Option<Vec<u8>> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut out = data.to_vec();
    let mut modified = false;
    let mut saw_adobe = false;
    let mut remap_ids: Option<([u8; 3], [u8; 3])> = None;

    let mut i = 2usize;
    while i + 2 <= out.len() {
        if out[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < out.len() && out[i] == 0xFF {
            i += 1;
        }
        if i >= out.len() {
            break;
        }
        let marker = out[i];
        i += 1;
        if marker == 0xD9 {
            break;
        }
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > out.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([out[i], out[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > out.len() {
            break;
        }

        // SOF markers (baseline, extended, progressive, lossless)
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 8 {
            let nf = out[i + 7] as usize;
            if nf == 3 && seg_len >= 8 + 9 {
                let ids = [out[i + 8], out[i + 11], out[i + 14]];
                let target = if ct == 0 {
                    [b'R', b'G', b'B']
                } else {
                    [1, 2, 3]
                };
                if ids != target {
                    out[i + 8] = target[0];
                    out[i + 11] = target[1];
                    out[i + 14] = target[2];
                    remap_ids = Some((ids, target));
                    modified = true;
                }
            }
        } else if marker == 0xDA {
            // SOS marker: remap component selectors matching SOF
            if let Some((old_ids, new_ids)) = remap_ids {
                if seg_len >= 3 {
                    let ns = out[i + 2] as usize;
                    if seg_len >= 3 + ns * 2 {
                        for k in 0..ns {
                            let pos = i + 3 + k * 2;
                            for c in 0..3 {
                                if out[pos] == old_ids[c] {
                                    out[pos] = new_ids[c];
                                    modified = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            // Skip past SOS header + entropy-coded data to find any subsequent SOS scans (progressive)
            i += seg_len;
            while i + 1 < out.len() {
                if out[i] == 0xFF {
                    let next = out[i + 1];
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        i += 2;
                        continue;
                    }
                    if next == 0xFF {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            continue;
        } else if marker == 0xEE && seg_len >= 14 && &out[i + 2..i + 8] == b"Adobe\0" {
            saw_adobe = true;
            let desired = if ct == 0 { 0u8 } else { 1u8 };
            if out[i + 13] != desired {
                out[i + 13] = desired;
                modified = true;
            }
        }

        i += seg_len;
    }

    if !saw_adobe && ct == 0 {
        const ADOBE_APP14_NO_TRANSFORM: [u8; 16] = [
            0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut buf = Vec::with_capacity(out.len() + ADOBE_APP14_NO_TRANSFORM.len());
        buf.extend_from_slice(&out[..2]);
        buf.extend_from_slice(&ADOBE_APP14_NO_TRANSFORM);
        buf.extend_from_slice(&out[2..]);
        return Some(buf);
    }

    if modified {
        Some(out)
    } else {
        None
    }
}

/// Stream-decompress an 8-bpc FlateDecode image (supporting optional PNG/TIFF predictors)
/// directly into a box-averaged `(out_w, out_h)` downsampled buffer using O(width) RAM
/// and 2-stage inflate/unfilter+downsample pipelining instead of materializing multi-gigabyte
/// uncompressed images (e.g. 46341×46341 RGB).
///
/// With `grid = Some((x_edges, y_edges))` (`out_w + 1` / `out_h + 1` increasing source
/// coordinates) each output texel is instead the exact area average of the source over
/// `[x_edges[i], x_edges[i+1]] x [y_edges[j], y_edges[j+1]]`, partial source pixels weighted.
#[allow(clippy::too_many_arguments)]
pub fn decode_flate_image_downsampled(
    raw: &[u8],
    parms: Option<&Dict>,
    src_w: u32,
    src_h: u32,
    nc: usize,
    out_w: u32,
    out_h: u32,
    grid: Option<(&[f64], &[f64])>,
) -> Result<Vec<u8>> {
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 || nc == 0 || nc > 4 {
        return Err(PdfError::FilterError(
            "invalid downsampled image dims".to_string(),
        ));
    }
    let predictor = parms
        .and_then(|p| p.get("Predictor"))
        .and_then(|o| o.as_int())
        .unwrap_or(1);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let tw = out_w as usize;
    let th = out_h as usize;
    let row_bytes = sw
        .checked_mul(nc)
        .ok_or(PdfError::LimitExceeded("image row size"))?;

    let use_png = (10..=15).contains(&predictor);
    let use_tiff = predictor == 2;
    let bpp = nc;
    let raw_stride = if use_png { row_bytes + 1 } else { row_bytes };

    // Precompute source X range [sx0..sx1) for each destination column dx (zero divisions in hot loop).
    let x_ranges: Vec<(usize, usize)> = (0..tw)
        .map(|dx| {
            let x0 = ((dx as u64 * sw as u64) / tw as u64) as usize;
            let x1 = (((dx as u64 + 1) * sw as u64) / tw as u64)
                .max(x0 as u64 + 1)
                .min(sw as u64) as usize;
            (x0, x1)
        })
        .collect();

    // Batch size of ~64 rows (~8-9 MiB per batch for 46k-wide RGB) keeps inflate & filter overlapped.
    const BATCH_ROWS: usize = 64;
    let batch_bytes = raw_stride.saturating_mul(BATCH_ROWS);

    let mut frac = match grid {
        Some((xe, ye)) => {
            if xe.len() != tw + 1 || ye.len() != th + 1 {
                return Err(PdfError::FilterError("invalid area grid".to_string()));
            }
            Some(FracGrid::new(xe, ye, sw, tw, nc))
        }
        None => None,
    };
    let mut out = vec![0u8; tw * th * nc];
    let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(3);
    let (ret_tx, ret_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    for _ in 0..4 {
        let _ = ret_tx.send(vec![0u8; batch_bytes]);
    }

    let res: Result<()> = std::thread::scope(|scope| {
        // Producer thread: continuous single-stream zlib-rs inflate into recycled batch buffers.
        let producer = scope.spawn(move || -> Result<()> {
            let mut dec = ZlibDecoder::new(raw);
            let mut rows_sent = 0usize;
            while rows_sent < sh {
                let mut buf = match ret_rx.recv() {
                    Ok(b) => b,
                    Err(_) => return Ok(()),
                };
                let want_rows = (sh - rows_sent).min(BATCH_ROWS);
                let want_bytes = want_rows * raw_stride;
                let target = &mut buf[..want_bytes];
                let mut filled = 0usize;
                while filled < want_bytes {
                    match dec.read(&mut target[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            return Err(PdfError::FilterError(format!(
                                "FlateDecode stream: {e}"
                            )))
                        }
                    }
                }
                if filled == 0 {
                    break;
                }
                let full_rows = (filled + raw_stride - 1) / raw_stride;
                if filled < full_rows * raw_stride {
                    buf[filled..full_rows * raw_stride].fill(0);
                }
                rows_sent += full_rows;
                if tx.send((buf, full_rows)).is_err() {
                    break;
                }
            }
            Ok(())
        });

        // Consumer: in-place PNG/TIFF unfilter per batch + column-parallel Rayon box-average.
        let mut prev_row = vec![0u8; row_bytes];
        let mut accum = vec![0u32; tw * nc];
        let mut dy = 0usize;
        let mut sy0 = 0usize;
        let mut sy1 = if th > 0 {
            (sh as u64 / th as u64).max(1).min(sh as u64) as usize
        } else {
            0
        };
        let mut rows_in_band = 0u32;
        let mut src_y = 0usize;
        let data_off = if use_png { 1usize } else { 0usize };
        let use_par_accum = sw >= 4096 && tw >= 128;

        while let Ok((mut buf, n_rows)) = rx.recv() {
            // Pass 1: unfilter all rows in this batch in-place (zero per-row prev_row copies:
            // row r reads directly from row r-1 inside `buf`, copying `prev_row` only once/batch!).
            if use_png && n_rows > 0 {
                let ft0 = buf[0];
                unfilter_png_row_in_place(ft0, &mut buf[1..raw_stride], &prev_row, bpp);
                for r in 1..n_rows {
                    let row_start = r * raw_stride;
                    let (head, tail) = buf.split_at_mut(row_start);
                    let prev_slice = &head[row_start - raw_stride + 1..row_start];
                    let ft = tail[0];
                    let cur_slice = &mut tail[1..raw_stride];
                    unfilter_png_row_in_place(ft, cur_slice, prev_slice, bpp);
                }
                let last_start = (n_rows - 1) * raw_stride;
                prev_row.copy_from_slice(&buf[last_start + 1..last_start + raw_stride]);
            } else if use_tiff {
                for r in 0..n_rows {
                    let row = &mut buf[r * raw_stride..(r + 1) * raw_stride];
                    for i in nc..row_bytes {
                        row[i] = row[i].wrapping_add(row[i - nc]);
                    }
                }
            }

            if let Some(fg) = frac.as_mut() {
                fg.add_batch(&buf, raw_stride, data_off, n_rows, &mut out);
                let _ = ret_tx.send(buf);
                continue;
            }

            // Pass 2: accumulate each contiguous sub-range belonging to the same output row `dy`.
            let mut r = 0usize;
            while r < n_rows {
                while dy < th && src_y >= sy1 {
                    if rows_in_band > 0 {
                        flush_downsample_row(
                            &accum,
                            rows_in_band,
                            &x_ranges,
                            nc,
                            &mut out[dy * tw * nc..(dy + 1) * tw * nc],
                        );
                    }
                    accum.fill(0);
                    rows_in_band = 0;
                    dy += 1;
                    if dy < th {
                        sy0 = ((dy as u64 * sh as u64) / th as u64) as usize;
                        sy1 = (((dy as u64 + 1) * sh as u64) / th as u64)
                            .max(sy0 as u64 + 1)
                            .min(sh as u64) as usize;
                    }
                }
                if dy >= th {
                    break;
                }
                if src_y < sy0 {
                    let skip = (sy0 - src_y).min(n_rows - r);
                    r += skip;
                    src_y += skip;
                    continue;
                }
                let take = (sy1 - src_y).min(n_rows - r);
                let batch_slice = &buf[r * raw_stride..(r + take) * raw_stride];
                if use_par_accum && take >= 4 {
                    accumulate_rows_parallel(
                        batch_slice,
                        raw_stride,
                        data_off,
                        take,
                        &x_ranges,
                        nc,
                        &mut accum,
                    );
                } else {
                    for k in 0..take {
                        let active_row =
                            &batch_slice[k * raw_stride + data_off..(k + 1) * raw_stride];
                        accumulate_row_u32(active_row, &x_ranges, nc, &mut accum);
                    }
                }
                rows_in_band += take as u32;
                r += take;
                src_y += take;
            }
            let _ = ret_tx.send(buf);
        }

        if let Some(fg) = frac.as_mut() {
            fg.finish(&mut out);
        }
        if frac.is_none() && dy < th && rows_in_band > 0 {
            flush_downsample_row(
                &accum,
                rows_in_band,
                &x_ranges,
                nc,
                &mut out[dy * tw * nc..(dy + 1) * tw * nc],
            );
        }
        drop(rx);
        drop(ret_tx);
        match producer.join() {
            Ok(r) => r,
            Err(_) => Err(PdfError::FilterError("inflate thread panicked".to_string())),
        }
    });

    res?;
    Ok(out)
}

/// Exact area-weighted accumulation of streamed source rows onto a fractional output grid.
struct FracGrid<'a> {
    /// Per output column: first/last source column (exclusive end) and their partial weights.
    x_spans: Vec<(usize, usize, f32, f32)>,
    col_w: Vec<f32>,
    y_edges: &'a [f64],
    nc: usize,
    tw: usize,
    src_y: usize,
    dy: usize,
    row_w: f64,
    accum: Vec<f32>,
    sums: Vec<f32>,
}

impl<'a> FracGrid<'a> {
    fn new(x_edges: &[f64], y_edges: &'a [f64], sw: usize, tw: usize, nc: usize) -> Self {
        let mut x_spans = Vec::with_capacity(tw);
        let mut col_w = Vec::with_capacity(tw);
        for i in 0..tw {
            let lo = x_edges[i].clamp(0.0, sw as f64);
            let hi = x_edges[i + 1].clamp(lo, sw as f64);
            let s0 = (lo.floor() as usize).min(sw - 1);
            let s1 = (hi.ceil() as usize).clamp(s0 + 1, sw);
            let w_first = ((s0 + 1) as f64).min(hi) - lo;
            let w_last = hi - ((s1 - 1) as f64).max(lo);
            x_spans.push((s0, s1, w_first.max(0.0) as f32, w_last.max(0.0) as f32));
            col_w.push((hi - lo) as f32);
        }
        Self {
            x_spans,
            col_w,
            y_edges,
            nc,
            tw,
            src_y: 0,
            dy: 0,
            row_w: 0.0,
            accum: vec![0.0; tw * nc],
            sums: Vec::new(),
        }
    }

    fn row_sums(row: &[u8], spans: &[(usize, usize, f32, f32)], nc: usize, out: &mut [f32]) {
        for (dx, &(s0, s1, wf, wl)) in spans.iter().enumerate() {
            for c in 0..nc {
                let v = if s1 - s0 == 1 {
                    row[s0 * nc + c] as f32 * wf
                } else {
                    let mut mid = 0u32;
                    for sx in s0 + 1..s1 - 1 {
                        mid += row[sx * nc + c] as u32;
                    }
                    row[s0 * nc + c] as f32 * wf + mid as f32 + row[(s1 - 1) * nc + c] as f32 * wl
                };
                out[dx * nc + c] = v;
            }
        }
    }

    fn flush(&mut self, out: &mut [u8]) {
        let th = self.y_edges.len() - 1;
        if self.dy < th {
            let base = self.dy * self.tw * self.nc;
            for dx in 0..self.tw {
                let area = self.col_w[dx] as f64 * self.row_w;
                for c in 0..self.nc {
                    let i = dx * self.nc + c;
                    out[base + i] = if area > 1e-9 {
                        (self.accum[i] as f64 / area).round().clamp(0.0, 255.0) as u8
                    } else {
                        0
                    };
                }
            }
        }
        self.accum.fill(0.0);
        self.row_w = 0.0;
        self.dy += 1;
    }

    fn add_batch(&mut self, buf: &[u8], stride: usize, data_off: usize, n_rows: usize, out: &mut [u8]) {
        let th = self.y_edges.len() - 1;
        let row_len = self.tw * self.nc;
        self.sums.resize(n_rows * row_len, 0.0);
        let spans = &self.x_spans;
        let nc = self.nc;
        let y0 = self.src_y;
        let (lo, hi) = (self.y_edges[0], self.y_edges[th]);
        self.sums[..n_rows * row_len]
            .par_chunks_mut(row_len)
            .enumerate()
            .for_each(|(r, dst)| {
                let y = (y0 + r) as f64;
                if y + 1.0 > lo && y < hi {
                    Self::row_sums(&buf[r * stride + data_off..(r + 1) * stride], spans, nc, dst);
                }
            });
        for r in 0..n_rows {
            let y = self.src_y as f64;
            self.src_y += 1;
            while self.dy < th {
                let (e0, e1) = (self.y_edges[self.dy], self.y_edges[self.dy + 1]);
                let w = (y + 1.0).min(e1) - y.max(e0);
                if w > 0.0 {
                    let wf = w as f32;
                    let src = &self.sums[r * row_len..(r + 1) * row_len];
                    for (a, &v) in self.accum.iter_mut().zip(src) {
                        *a += v * wf;
                    }
                    self.row_w += w;
                }
                if e1 <= y + 1.0 {
                    self.flush(out);
                } else {
                    break;
                }
            }
        }
    }

    fn finish(&mut self, out: &mut [u8]) {
        let th = self.y_edges.len() - 1;
        if self.dy < th && self.row_w > 0.0 {
            self.flush(out);
        }
    }
}

#[inline]
fn unfilter_png_row_in_place(ft: u8, row: &mut [u8], prev: &[u8], bpp: usize) {
    let n = row.len();
    match (ft, bpp) {
        (0, _) => {}
        (1, 3) => {
            let (mut a0, mut a1, mut a2) = (0u8, 0u8, 0u8);
            for c in row.chunks_exact_mut(3) {
                a0 = c[0].wrapping_add(a0);
                a1 = c[1].wrapping_add(a1);
                a2 = c[2].wrapping_add(a2);
                c[0] = a0;
                c[1] = a1;
                c[2] = a2;
            }
        }
        (1, _) => {
            for i in bpp..n {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        (2, _) => {
            for (c, &p) in row.iter_mut().zip(prev.iter()) {
                *c = c.wrapping_add(p);
            }
        }
        (3, 3) => {
            let (mut a0, mut a1, mut a2) = (0u8, 0u8, 0u8);
            for (c, p) in row.chunks_exact_mut(3).zip(prev.chunks_exact(3)) {
                a0 = c[0].wrapping_add(((a0 as u16 + p[0] as u16) >> 1) as u8);
                a1 = c[1].wrapping_add(((a1 as u16 + p[1] as u16) >> 1) as u8);
                a2 = c[2].wrapping_add(((a2 as u16 + p[2] as u16) >> 1) as u8);
                c[0] = a0;
                c[1] = a1;
                c[2] = a2;
            }
        }
        (3, _) => {
            for i in 0..bpp.min(n) {
                row[i] = row[i].wrapping_add(prev[i] >> 1);
            }
            for i in bpp..n {
                let avg = ((row[i - bpp] as u16 + prev[i] as u16) >> 1) as u8;
                row[i] = row[i].wrapping_add(avg);
            }
        }
        (4, 3) => {
            let (mut a0, mut a1, mut a2) = (0u8, 0u8, 0u8);
            let (mut c0, mut c1, mut c2) = (0u8, 0u8, 0u8);
            for (dst, p) in row.chunks_exact_mut(3).zip(prev.chunks_exact(3)) {
                let (b0, b1, b2) = (p[0], p[1], p[2]);
                a0 = dst[0].wrapping_add(paeth(a0, b0, c0));
                a1 = dst[1].wrapping_add(paeth(a1, b1, c1));
                a2 = dst[2].wrapping_add(paeth(a2, b2, c2));
                c0 = b0;
                c1 = b1;
                c2 = b2;
                dst[0] = a0;
                dst[1] = a1;
                dst[2] = a2;
            }
        }
        (4, _) => {
            for i in 0..bpp.min(n) {
                row[i] = row[i].wrapping_add(paeth(0, prev[i], 0));
            }
            for i in bpp..n {
                row[i] = row[i].wrapping_add(paeth(row[i - bpp], prev[i], prev[i - bpp]));
            }
        }
        _ => {}
    }
}

fn accumulate_rows_parallel(
    batch_slice: &[u8],
    raw_stride: usize,
    data_off: usize,
    n_rows: usize,
    x_ranges: &[(usize, usize)],
    nc: usize,
    accum: &mut [u32],
) {
    let tw = x_ranges.len();
    let chunk_cols = ((tw + 7) / 8).max(32);
    accum
        .par_chunks_mut(chunk_cols * nc)
        .enumerate()
        .for_each(|(ci, acc_chunk)| {
            let col0 = ci * chunk_cols;
            let n_cols = acc_chunk.len() / nc;
            let xr = &x_ranges[col0..col0 + n_cols];
            for k in 0..n_rows {
                let row = &batch_slice[k * raw_stride + data_off..(k + 1) * raw_stride];
                accumulate_row_u32(row, xr, nc, acc_chunk);
            }
        });
}

#[inline]
fn accumulate_row_u32(row: &[u8], x_ranges: &[(usize, usize)], nc: usize, accum: &mut [u32]) {
    match nc {
        3 => {
            for (dx, &(x0, x1)) in x_ranges.iter().enumerate() {
                let mut s0 = 0u32;
                let mut s1 = 0u32;
                let mut s2 = 0u32;
                for px in row[x0 * 3..x1 * 3].chunks_exact(3) {
                    s0 += px[0] as u32;
                    s1 += px[1] as u32;
                    s2 += px[2] as u32;
                }
                let base = dx * 3;
                accum[base] += s0;
                accum[base + 1] += s1;
                accum[base + 2] += s2;
            }
        }
        1 => {
            for (dx, &(x0, x1)) in x_ranges.iter().enumerate() {
                let mut s0 = 0u32;
                for &v in &row[x0..x1] {
                    s0 += v as u32;
                }
                accum[dx] += s0;
            }
        }
        _ => {
            for (dx, &(x0, x1)) in x_ranges.iter().enumerate() {
                let base = dx * nc;
                for sx in x0..x1 {
                    let p = sx * nc;
                    for c in 0..nc {
                        accum[base + c] += row[p + c] as u32;
                    }
                }
            }
        }
    }
}

#[inline]
fn flush_downsample_row(
    accum: &[u32],
    rows_in_band: u32,
    x_ranges: &[(usize, usize)],
    nc: usize,
    dst_row: &mut [u8],
) {
    for (dx, &(x0, x1)) in x_ranges.iter().enumerate() {
        let cnt = rows_in_band * (x1 - x0) as u32;
        let half = cnt >> 1;
        let base = dx * nc;
        for c in 0..nc {
            dst_row[base + c] = ((accum[base + c] + half) / cnt).min(255) as u8;
        }
    }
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
        // TIFF Predictor 2 (horizontal differencing), supporting 1, 2, 4, 8, and 16 bpc.
        let mut out = data;
        match bpc {
            8 => {
                for row in out.chunks_mut(row_bytes) {
                    for i in colors..row.len() {
                        row[i] = row[i].wrapping_add(row[i - colors]);
                    }
                }
            }
            16 => {
                let stride = colors * 2;
                for row in out.chunks_mut(row_bytes) {
                    let mut i = stride;
                    while i + 1 < row.len() {
                        let cur = u16::from_be_bytes([row[i], row[i + 1]]);
                        let left = u16::from_be_bytes([row[i - stride], row[i - stride + 1]]);
                        let sum = cur.wrapping_add(left).to_be_bytes();
                        row[i] = sum[0];
                        row[i + 1] = sum[1];
                        i += 2;
                    }
                }
            }
            1 | 2 | 4 => {
                let mask = ((1u16 << bpc) - 1) as u8;
                let mut prev = vec![0u8; colors];
                let mut tmp = vec![0u8; row_bytes];
                for row in out.chunks_mut(row_bytes) {
                    prev.fill(0);
                    tmp[..row.len()].fill(0);
                    let max_bits = row.len() * 8;
                    for col in 0..columns {
                        for c in 0..colors {
                            let bit_pos = (col * colors + c) * bpc;
                            if bit_pos + bpc > max_bits {
                                break;
                            }
                            let byte_idx = bit_pos / 8;
                            let shift = 8 - bpc - (bit_pos % 8);
                            let diff = (row[byte_idx] >> shift) & mask;
                            let val = diff.wrapping_add(prev[c]) & mask;
                            prev[c] = val;
                            tmp[byte_idx] |= val << shift;
                        }
                    }
                    row.copy_from_slice(&tmp[..row.len()]);
                }
            }
            _ => {}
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

/// Width, height and component count from a JPEG's frame header (SOFn), if it has one.
pub(crate) fn jpeg_frame_size(data: &[u8]) -> Option<(u32, u32, u8)> {
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2usize;
    loop {
        while *data.get(i)? != 0xFF {
            i += 1;
        }
        while *data.get(i)? == 0xFF {
            i += 1;
        }
        let marker = data[i];
        i += 1;
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if matches!(marker, 0xD9 | 0xDA) {
            return None;
        }
        let len = u16::from_be_bytes([*data.get(i)?, *data.get(i + 1)?]) as usize;
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let body = data.get(i + 2..i + 8)?;
            let h = u16::from_be_bytes([body[1], body[2]]);
            let w = u16::from_be_bytes([body[3], body[4]]);
            return Some((u32::from(w), u32::from(h), body[5]));
        }
        i += len.max(2);
    }
}

#[cfg(test)]
mod tests {
    use super::decode_flate_image_downsampled;
    use std::io::Write;

    #[test]
    fn downsampled_grid_weights_partial_source_pixels() {
        let src = [0u8, 255, 0, 255, 255, 0, 255, 0];
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&src).unwrap();
        let raw = enc.finish().unwrap();
        let out = decode_flate_image_downsampled(&raw, None, 4, 2, 1, 2, 1, Some((&[0.0, 1.5, 4.0], &[0.0, 2.0])))
            .unwrap();
        // The two rows are complementary, so both texels average to 127.5.
        assert_eq!(out, vec![128, 128]);
        let out = decode_flate_image_downsampled(&raw, None, 4, 2, 1, 2, 1, Some((&[0.0, 1.5, 4.0], &[0.0, 1.0])))
            .unwrap();
        // Row 0 only: (0 * 1 + 255 * 0.5) / 1.5 and (255 * 0.5 + 0 + 255) / 2.5.
        assert_eq!(out, vec![85, 153]);
    }
}
