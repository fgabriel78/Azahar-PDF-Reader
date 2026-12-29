use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::limits::Result;

/// Write an RGB8 buffer as a binary Netpbm PPM (`P6`) file.
pub fn write_ppm(path: impl AsRef<Path>, width: u32, height: u32, rgb: &[u8]) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .unwrap_or(usize::MAX);
    debug_assert_eq!(rgb.len(), expected);
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let header = format!("P6\n{width} {height}\n255\n");
    writer.write_all(header.as_bytes())?;
    writer.write_all(rgb)?;
    writer.flush()?;
    Ok(())
}
