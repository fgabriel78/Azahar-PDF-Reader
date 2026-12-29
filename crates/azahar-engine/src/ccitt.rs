//! Pure-Rust CCITT Fax decoder supporting Group 3 1-D (T.4, `/K 0`) and Group 4 2-D (T.6, `/K < 0`).
//!
//! Includes strict defensive limits against malformed/hostile streams (`ccitt_gigante`,
//! `ccitt_tramos_cero`, `ccitt_filas`, `ccitt_ampliado`).

use crate::limits::{Limits, PdfError, Result};
use crate::object::Dict;

// Standard CCITT T.4 terminating & makeup Huffman tables: (code_bits, bit_len, run_len).
const WHITE_TERM: &[(u16, u8, u16)] = &[
    (0b00110101, 8, 0),
    (0b000111, 6, 1),
    (0b0111, 4, 2),
    (0b1000, 4, 3),
    (0b1011, 4, 4),
    (0b1100, 4, 5),
    (0b1110, 4, 6),
    (0b1111, 4, 7),
    (0b10011, 5, 8),
    (0b10100, 5, 9),
    (0b00111, 5, 10),
    (0b01000, 5, 11),
    (0b001000, 6, 12),
    (0b000011, 6, 13),
    (0b110100, 6, 14),
    (0b110101, 6, 15),
    (0b101010, 6, 16),
    (0b101011, 6, 17),
    (0b0100111, 7, 18),
    (0b0001100, 7, 19),
    (0b0001000, 7, 20),
    (0b0010111, 7, 21),
    (0b0000011, 7, 22),
    (0b0000100, 7, 23),
    (0b0101000, 7, 24),
    (0b0101011, 7, 25),
    (0b0010011, 7, 26),
    (0b0100100, 7, 27),
    (0b0011000, 7, 28),
    (0b00000010, 8, 29),
    (0b00000011, 8, 30),
    (0b00011010, 8, 31),
    (0b00011011, 8, 32),
    (0b00010010, 8, 33),
    (0b00010011, 8, 34),
    (0b00010100, 8, 35),
    (0b00010101, 8, 36),
    (0b00010110, 8, 37),
    (0b00010111, 8, 38),
    (0b00101000, 8, 39),
    (0b00101001, 8, 40),
    (0b00101010, 8, 41),
    (0b00101011, 8, 42),
    (0b00101100, 8, 43),
    (0b00101101, 8, 44),
    (0b00000100, 8, 45),
    (0b00000101, 8, 46),
    (0b00001010, 8, 47),
    (0b00001011, 8, 48),
    (0b01010010, 8, 49),
    (0b01010011, 8, 50),
    (0b01010100, 8, 51),
    (0b01010101, 8, 52),
    (0b00100100, 8, 53),
    (0b00100101, 8, 54),
    (0b01011000, 8, 55),
    (0b01011001, 8, 56),
    (0b01011010, 8, 57),
    (0b01011011, 8, 58),
    (0b01001010, 8, 59),
    (0b01001011, 8, 60),
    (0b00110010, 8, 61),
    (0b00110011, 8, 62),
    (0b00110100, 8, 63),
];

const WHITE_MAKEUP: &[(u16, u8, u16)] = &[
    (0b11011, 5, 64),
    (0b10010, 5, 128),
    (0b010111, 6, 192),
    (0b0110111, 7, 256),
    (0b00110110, 8, 320),
    (0b00110111, 8, 384),
    (0b01100100, 8, 448),
    (0b01100101, 8, 512),
    (0b01101000, 8, 576),
    (0b01100111, 8, 640),
    (0b011001100, 9, 704),
    (0b011001101, 9, 768),
    (0b011010010, 9, 832),
    (0b011010011, 9, 896),
    (0b011010100, 9, 960),
    (0b011010101, 9, 1024),
    (0b011010110, 9, 1088),
    (0b011010111, 9, 1152),
    (0b011011000, 9, 1216),
    (0b011011001, 9, 1280),
    (0b011011010, 9, 1344),
    (0b011011011, 9, 1408),
    (0b010011000, 9, 1472),
    (0b010011001, 9, 1536),
    (0b010011010, 9, 1600),
    (0b011000, 6, 1664),
    (0b010011011, 9, 1728),
];

const BLACK_TERM: &[(u16, u8, u16)] = &[
    (0b0000110111, 10, 0),
    (0b010, 3, 1),
    (0b11, 2, 2),
    (0b10, 2, 3),
    (0b011, 3, 4),
    (0b0011, 4, 5),
    (0b0010, 4, 6),
    (0b00011, 5, 7),
    (0b000101, 6, 8),
    (0b000100, 6, 9),
    (0b0000100, 7, 10),
    (0b0000101, 7, 11),
    (0b0000111, 7, 12),
    (0b00000100, 8, 13),
    (0b00000111, 8, 14),
    (0b000011000, 9, 15),
    (0b0000010111, 10, 16),
    (0b0000011000, 10, 17),
    (0b0000001000, 10, 18),
    (0b00001100111, 11, 19),
    (0b00001101000, 11, 20),
    (0b00001101100, 11, 21),
    (0b00000110111, 11, 22),
    (0b00000101000, 11, 23),
    (0b00000010111, 11, 24),
    (0b00000011000, 11, 25),
    (0b000011001010, 12, 26),
    (0b000011001011, 12, 27),
    (0b000011001100, 12, 28),
    (0b000011001101, 12, 29),
    (0b000001101000, 12, 30),
    (0b000001101001, 12, 31),
    (0b000001101010, 12, 32),
    (0b000001101011, 12, 33),
    (0b000011010010, 12, 34),
    (0b000011010011, 12, 35),
    (0b000011010100, 12, 36),
    (0b000011010101, 12, 37),
    (0b000011010110, 12, 38),
    (0b000011010111, 12, 39),
    (0b000001101100, 12, 40),
    (0b000001101101, 12, 41),
    (0b000011011010, 12, 42),
    (0b000011011011, 12, 43),
    (0b000001010100, 12, 44),
    (0b000001010101, 12, 45),
    (0b000001010110, 12, 46),
    (0b000001010111, 12, 47),
    (0b000001100100, 12, 48),
    (0b000001100101, 12, 49),
    (0b000001010010, 12, 50),
    (0b000001010011, 12, 51),
    (0b000000100100, 12, 52),
    (0b000000110111, 12, 53),
    (0b000000111000, 12, 54),
    (0b000000100111, 12, 55),
    (0b000000101000, 12, 56),
    (0b000001011000, 12, 57),
    (0b000001011001, 12, 58),
    (0b000000101011, 12, 59),
    (0b000000101100, 12, 60),
    (0b000001011010, 12, 61),
    (0b000001100110, 12, 62),
    (0b000001100111, 12, 63),
];

const BLACK_MAKEUP: &[(u16, u8, u16)] = &[
    (0b0000001111, 10, 64),
    (0b000011001000, 12, 128),
    (0b000011001001, 12, 192),
    (0b000001011011, 12, 256),
    (0b000000110011, 12, 320),
    (0b000000110100, 12, 384),
    (0b000000110101, 12, 448),
    (0b0000001101100, 13, 512),
    (0b0000001101101, 13, 576),
    (0b0000001001010, 13, 640),
    (0b0000001001011, 13, 704),
    (0b0000001001100, 13, 768),
    (0b0000001001101, 13, 832),
    (0b0000001110010, 13, 896),
    (0b0000001110011, 13, 960),
    (0b0000001110100, 13, 1024),
    (0b0000001110101, 13, 1088),
    (0b0000001110110, 13, 1152),
    (0b0000001110111, 13, 1216),
    (0b0000001010010, 13, 1280),
    (0b0000001010011, 13, 1344),
    (0b0000001010100, 13, 1408),
    (0b0000001010101, 13, 1472),
    (0b0000001011010, 13, 1536),
    (0b0000001011011, 13, 1600),
    (0b0000001100100, 13, 1664),
    (0b0000001100101, 13, 1728),
];

const COMMON_MAKEUP: &[(u16, u8, u16)] = &[
    (0b00000001000, 11, 1792),
    (0b00000001100, 11, 1856),
    (0b00000001101, 11, 1920),
    (0b000000010010, 12, 1984),
    (0b000000010011, 12, 2048),
    (0b000000010100, 12, 2112),
    (0b000000010101, 12, 2176),
    (0b000000010110, 12, 2240),
    (0b000000010111, 12, 2304),
    (0b000000011100, 12, 2368),
    (0b000000011101, 12, 2432),
    (0b000000011110, 12, 2496),
    (0b000000011111, 12, 2560),
];

struct BitCursor<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn total_bits(&self) -> usize {
        self.data.len() * 8
    }

    fn peek_bits(&self, n: u8) -> Option<u32> {
        let rem = self.total_bits().saturating_sub(self.bit_pos);
        if rem == 0 {
            return None;
        }
        let take = (n as usize).min(rem);
        let mut val = 0u32;
        for i in 0..take {
            let p = self.bit_pos + i;
            let b = (self.data[p / 8] >> (7 - (p % 8))) & 1;
            val = (val << 1) | b as u32;
        }
        if take < n as usize {
            val <<= (n as usize) - take;
        }
        Some(val)
    }

    fn consume(&mut self, n: usize) {
        self.bit_pos = self.bit_pos.saturating_add(n).min(self.total_bits());
    }

    fn align_byte(&mut self) {
        let r = self.bit_pos % 8;
        if r != 0 {
            self.bit_pos += 8 - r;
        }
    }

    fn at_eof(&self) -> bool {
        self.bit_pos >= self.total_bits()
    }
}

fn match_code(cur: &BitCursor<'_>, table: &[(u16, u8, u16)]) -> Option<(u16, u8)> {
    let bits = cur.peek_bits(13)?;
    for &(code, len, val) in table {
        let rem = cur.total_bits().saturating_sub(cur.bit_pos);
        if rem < len as usize {
            continue;
        }
        if (bits >> (13 - len)) == code as u32 {
            return Some((val, len));
        }
    }
    None
}

fn has_eol_ahead(cur: &BitCursor<'_>) -> bool {
    let rem = cur.total_bits().saturating_sub(cur.bit_pos);
    if rem < 12 {
        return false;
    }
    let limit = rem.min(64);
    let mut zeros = 0usize;
    for i in 0..limit {
        let p = cur.bit_pos + i;
        let b = (cur.data[p / 8] >> (7 - (p % 8))) & 1;
        if b == 0 {
            zeros += 1;
        } else {
            return zeros >= 11;
        }
    }
    false
}

fn read_run_length(cur: &mut BitCursor<'_>, is_white: bool, max_iters: usize) -> Option<usize> {
    let mut total = 0usize;
    let term = if is_white { WHITE_TERM } else { BLACK_TERM };
    let makeup = if is_white { WHITE_MAKEUP } else { BLACK_MAKEUP };
    for _ in 0..max_iters {
        // Check EOL (0..* + 000000000001)
        if has_eol_ahead(cur) {
            return None;
        }
        if let Some((val, len)) = match_code(cur, COMMON_MAKEUP) {
            cur.consume(len as usize);
            total = total.saturating_add(val as usize);
            continue;
        }
        if let Some((val, len)) = match_code(cur, makeup) {
            cur.consume(len as usize);
            total = total.saturating_add(val as usize);
            continue;
        }
        if let Some((val, len)) = match_code(cur, term) {
            cur.consume(len as usize);
            total = total.saturating_add(val as usize);
            return Some(total);
        }
        return None;
    }
    None
}

fn skip_eol(cur: &mut BitCursor<'_>) -> bool {
    let mut zeros = 0usize;
    while !cur.at_eof() {
        let Some(b) = cur.peek_bits(1) else {
            return false;
        };
        cur.consume(1);
        if b == 0 {
            zeros += 1;
            if zeros > 64 {
                return false;
            }
        } else {
            return zeros >= 11;
        }
    }
    false
}

fn decode_1d_row(cur: &mut BitCursor<'_>, cur_line: &mut [u8], cols: usize) {
    cur_line.fill(0);
    let mut x = 0usize;
    let mut is_white = true;
    let mut guard = 0usize;
    while x < cols {
        guard += 1;
        if guard > cols + 64 {
            break;
        }
        let Some(run) = read_run_length(cur, is_white, 64) else {
            break;
        };
        let end = x.saturating_add(run).min(cols);
        if !is_white {
            cur_line[x..end].fill(1);
        }
        x = end;
        is_white = !is_white;
    }
}

fn decode_2d_row(cur: &mut BitCursor<'_>, ref_line: &[u8], cur_line: &mut [u8], cols: usize) {
    cur_line.fill(0);
    let mut a0: isize = -1;
    let mut color: u8 = 0; // 0 = white, 1 = black
    let mut guard = 0usize;
    while (a0 < cols as isize) && !cur.at_eof() {
        guard += 1;
        if guard > cols * 2 + 64 {
            break;
        }
        if has_eol_ahead(cur) {
            break;
        }
        let b1 = find_b1(ref_line, a0, color, cols);
        let b2 = find_next_change(ref_line, b1, cols);
        let start_x = a0.max(0) as usize;

        let Some(bits) = cur.peek_bits(7) else {
            break;
        };
        let rem = cur.total_bits().saturating_sub(cur.bit_pos);
        // Vertical(0): 1
        if (bits >> 6) == 1 && rem >= 1 {
            cur.consume(1);
            let end = b1.min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if (bits >> 4) == 0b001 && rem >= 3 {
            // Horizontal: 001 + run(color) + run(1^color)
            cur.consume(3);
            let Some(r1) = read_run_length(cur, color == 0, 64) else {
                break;
            };
            let Some(r2) = read_run_length(cur, color != 0, 64) else {
                break;
            };
            let end1 = start_x.saturating_add(r1).min(cols);
            if start_x < end1 {
                cur_line[start_x..end1].fill(color);
            }
            let end2 = end1.saturating_add(r2).min(cols);
            if end1 < end2 {
                cur_line[end1..end2].fill(color ^ 1);
            }
            a0 = end2 as isize;
        } else if (bits >> 3) == 0b0001 && rem >= 4 {
            // Pass: 0001
            cur.consume(4);
            let end = b2.min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
        } else if (bits >> 4) == 0b011 && rem >= 3 {
            // V(R1): 011
            cur.consume(3);
            let end = b1.saturating_add(1).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if (bits >> 4) == 0b010 && rem >= 3 {
            // V(L1): 010
            cur.consume(3);
            let end = b1.saturating_sub(1).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if (bits >> 1) == 0b000011 && rem >= 6 {
            // V(R2): 000011
            cur.consume(6);
            let end = b1.saturating_add(2).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if (bits >> 1) == 0b000010 && rem >= 6 {
            // V(L2): 000010
            cur.consume(6);
            let end = b1.saturating_sub(2).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if bits == 0b0000011 && rem >= 7 {
            // V(R3): 0000011
            cur.consume(7);
            let end = b1.saturating_add(3).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else if bits == 0b0000010 && rem >= 7 {
            // V(L3): 0000010
            cur.consume(7);
            let end = b1.saturating_sub(3).min(cols);
            if start_x < end {
                cur_line[start_x..end].fill(color);
            }
            a0 = end as isize;
            color ^= 1;
        } else {
            break;
        }
    }
}

/// Decode a CCITTFaxDecode stream into packed 1-bit-per-pixel rows (MSB first).
pub fn decode_ccitt(raw: &[u8], parms: Option<&Dict>, limits: &Limits) -> Result<Vec<u8>> {
    decode_ccitt_counted(raw, parms, limits).map(|(out, _)| out)
}

/// Like [`decode_ccitt`], but also returns how many input bytes the decoder consumed
/// (used to find the true end of an inline image whose data may contain a fake ` EI `).
pub fn decode_ccitt_counted(
    raw: &[u8],
    parms: Option<&Dict>,
    limits: &Limits,
) -> Result<(Vec<u8>, usize)> {
    let k = parms.and_then(|d| d.get("K")).and_then(|o| o.as_int()).unwrap_or(0);
    let cols = parms
        .and_then(|d| d.get("Columns"))
        .and_then(|o| o.as_int())
        .unwrap_or(1728)
        .max(1) as usize;
    let rows_opt = parms
        .and_then(|d| d.get("Rows"))
        .and_then(|o| o.as_int())
        .and_then(|v| (v > 0).then_some(v as usize));
    let black_is_1 = parms
        .and_then(|d| d.get("BlackIs1"))
        .and_then(|o| o.as_bool())
        .unwrap_or(false);
    let end_of_block = parms
        .and_then(|d| d.get("EndOfBlock"))
        .and_then(|o| o.as_bool())
        .unwrap_or(true);
    let encoded_byte_align = parms
        .and_then(|d| d.get("EncodedByteAlign"))
        .and_then(|o| o.as_bool())
        .unwrap_or(false);

    if cols > 100_000 {
        return Err(PdfError::LimitExceeded("CCITT columns"));
    }
    let row_bytes = (cols + 7) / 8;
    let max_rows = (limits.max_stream_decode_bytes / row_bytes.max(1)).min(100_000);
    let target_rows = rows_opt.unwrap_or(max_rows).min(max_rows);

    let mut cur = BitCursor::new(raw);
    let mut ref_line = vec![0u8; cols]; // 0 = white, 1 = black
    let mut cur_line = vec![0u8; cols];
    let mut out = Vec::with_capacity(row_bytes.saturating_mul(rows_opt.unwrap_or(64).min(4096)));

    if k == 0 {
        // Group 3 1-D (T.4)
        let mut consecutive_eols = 0usize;
        for _row in 0..target_rows {
            if cur.at_eof() {
                break;
            }
            if encoded_byte_align {
                cur.align_byte();
            }
            let mut saw_eol = false;
            if has_eol_ahead(&cur) {
                saw_eol = true;
                let _ = skip_eol(&mut cur);
                consecutive_eols += 1;
                if cur.at_eof() {
                    break;
                }
                if end_of_block && consecutive_eols >= 3 {
                    break;
                }
                if has_eol_ahead(&cur) {
                    continue;
                }
            }
            consecutive_eols = 0;
            decode_1d_row(&mut cur, &mut cur_line, cols);
            let _ = saw_eol;
            pack_row(&cur_line, black_is_1, &mut out);
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("CCITT output size"));
            }
        }
    } else if k > 0 {
        // Group 3 2-D (T.4 2-D, /K > 0)
        let mut consecutive_eols = 0usize;
        for _row in 0..target_rows {
            if cur.at_eof() {
                break;
            }
            if encoded_byte_align {
                cur.align_byte();
            }
            let mut saw_eol = false;
            if has_eol_ahead(&cur) {
                saw_eol = true;
                let _ = skip_eol(&mut cur);
                consecutive_eols += 1;
                if cur.at_eof() {
                    break;
                }
                if end_of_block && consecutive_eols >= 3 {
                    break;
                }
                if has_eol_ahead(&cur) {
                    continue;
                }
            }
            consecutive_eols = 0;
            let Some(tag) = cur.peek_bits(1) else {
                break;
            };
            cur.consume(1);
            if tag == 1 {
                decode_1d_row(&mut cur, &mut cur_line, cols);
            } else {
                decode_2d_row(&mut cur, &ref_line, &mut cur_line, cols);
            }
            if saw_eol && !cur.at_eof() && !has_eol_ahead(&cur) {
                let max_scan = (cols * 4 + 256).min(cur.total_bits().saturating_sub(cur.bit_pos));
                for _ in 0..max_scan {
                    if has_eol_ahead(&cur) {
                        break;
                    }
                    cur.consume(1);
                }
            }
            pack_row(&cur_line, black_is_1, &mut out);
            std::mem::swap(&mut ref_line, &mut cur_line);
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("CCITT output size"));
            }
        }
    } else {
        // Group 4 2-D (T.6, /K < 0)
        for _row in 0..target_rows {
            if cur.at_eof() {
                break;
            }
            if encoded_byte_align {
                cur.align_byte();
            }
            // Check 24-bit EOFB (000000000001 000000000001)
            if end_of_block && cur.total_bits().saturating_sub(cur.bit_pos) >= 24 {
                if let Some(p) = cur.peek_bits(24) {
                    if p == 0x001001 {
                        break;
                    }
                }
            }
            decode_2d_row(&mut cur, &ref_line, &mut cur_line, cols);
            pack_row(&cur_line, black_is_1, &mut out);
            std::mem::swap(&mut ref_line, &mut cur_line);
            if out.len() > limits.max_stream_decode_bytes {
                return Err(PdfError::LimitExceeded("CCITT output size"));
            }
        }
    }

    let consumed = cur.bit_pos.div_ceil(8).min(raw.len());
    Ok((out, consumed))
}

fn find_b1(ref_line: &[u8], a0: isize, a0_color: u8, cols: usize) -> usize {
    let mut i = if a0 < 0 { 0 } else { (a0 as usize).min(cols) };
    // Skip any run in ref_line that starts at a0 with color != a0_color? Per T.6:
    // b1 is the first changing element on ref_line strictly to the right of a0 with color opposite a0_color.
    if a0 >= 0 && i < cols && ref_line[i] != a0_color {
        let c = ref_line[i];
        while i < cols && ref_line[i] == c {
            i += 1;
        }
    }
    while i < cols && ref_line[i] == a0_color {
        i += 1;
    }
    i
}

fn find_next_change(ref_line: &[u8], start: usize, cols: usize) -> usize {
    if start >= cols {
        return cols;
    }
    let c = ref_line[start];
    let mut i = start;
    while i < cols && ref_line[i] == c {
        i += 1;
    }
    i
}

fn pack_row(line: &[u8], black_is_1: bool, out: &mut Vec<u8>) {
    let mut byte = 0u8;
    let mut bit = 0usize;
    for &px in line {
        // PDF default (BlackIs1=false): 1=white, 0=black.
        let val = if black_is_1 { px } else { 1 - px };
        byte = (byte << 1) | (val & 1);
        bit += 1;
        if bit == 8 {
            out.push(byte);
            byte = 0;
            bit = 0;
        }
    }
    if bit > 0 {
        byte <<= 8 - bit;
        out.push(byte);
    }
}
