//! Zero-dependency pure-Rust GIF89a animated encoder with 256-color palette, Bayer 4x4 ordered
//! dithering, and variable-width LZW compression (zero external FFmpeg required for GIF loops).

use std::io::Write;

const BAYER_4X4: [[i16; 4]; 4] = [
    [-8, 0, -6, 2],
    [4, -4, 6, -2],
    [-5, 3, -7, 1],
    [7, -1, 5, -3],
];

/// Builds a 256-entry RGB palette: 6x6x6 uniform color cube (216 colors) + 40 smooth grays.
fn build_global_palette() -> [u8; 256 * 3] {
    let mut pal = [0u8; 256 * 3];
    let mut idx = 0usize;
    for r in 0..6u8 {
        for g in 0..6u8 {
            for b in 0..6u8 {
                pal[idx * 3] = r * 51;
                pal[idx * 3 + 1] = g * 51;
                pal[idx * 3 + 2] = b * 51;
                idx += 1;
            }
        }
    }
    for i in 0..40u8 {
        let v = ((u16::from(i) * 255) / 39) as u8;
        pal[idx * 3] = v;
        pal[idx * 3 + 1] = v;
        pal[idx * 3 + 2] = v;
        idx += 1;
    }
    pal
}

/// Quantizes an RGB pixel with subtle 4x4 Bayer dithering into the 256-color global palette.
#[inline]
fn quantize_rgb(r: u8, g: u8, b: u8, x: usize, y: usize) -> u8 {
    // Check if near-neutral gray for higher precision in the 40-step gray ramp (indices 216..256).
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let d = BAYER_4X4[y & 3][x & 3];
    if max_c - min_c <= 10 {
        let lum = ((u16::from(r) * 77 + u16::from(g) * 150 + u16::from(b) * 29) >> 8) as i16;
        let dithered = (lum + (d / 2)).clamp(0, 255) as u16;
        let gray_idx = ((dithered * 39 + 127) / 255).min(39) as u8;
        return 216 + gray_idx;
    }
    let rq = (((i16::from(r) + d * 2).clamp(0, 255) as u16 * 5 + 127) / 255).min(5) as u8;
    let gq = (((i16::from(g) + d * 2).clamp(0, 255) as u16 * 5 + 127) / 255).min(5) as u8;
    let bq = (((i16::from(b) + d * 2).clamp(0, 255) as u16 * 5 + 127) / 255).min(5) as u8;
    rq * 36 + gq * 6 + bq
}

pub struct GifEncoder<W: Write> {
    writer: W,
    width: u16,
    height: u16,
    frame_count: u32,
}

impl<W: Write> GifEncoder<W> {
    pub fn new(mut writer: W, width: u16, height: u16) -> std::io::Result<Self> {
        let palette = build_global_palette();
        // GIF89a header
        writer.write_all(b"GIF89a")?;
        // Logical Screen Descriptor: width, height, GCT flag (0x80) | 7-bit color res | 8-bit GCT size (7 -> 256)
        writer.write_all(&width.to_le_bytes())?;
        writer.write_all(&height.to_le_bytes())?;
        writer.write_all(&[0xF7, 0x00, 0x00])?;
        // Global Color Table (768 bytes)
        writer.write_all(&palette)?;
        // NETSCAPE2.0 Application Extension for infinite looping
        writer.write_all(&[
            0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
            0x03, 0x01, 0x00, 0x00, 0x00,
        ])?;
        Ok(Self {
            writer,
            width,
            height,
            frame_count: 0,
        })
    }

    /// Appends one RGB24 frame (`width * height * 3` bytes) with delay in centiseconds (`1/100 s`).
    pub fn write_rgb_frame(&mut self, rgb: &[u8], delay_cs: u16) -> std::io::Result<()> {
        let w = usize::from(self.width);
        let h = usize::from(self.height);
        if rgb.len() < w * h * 3 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "RGB frame buffer too small",
            ));
        }

        let mut indices = Vec::with_capacity(w * h);
        for y in 0..h {
            let row = &rgb[y * w * 3..(y + 1) * w * 3];
            for x in 0..w {
                let px = x * 3;
                indices.push(quantize_rgb(row[px], row[px + 1], row[px + 2], x, y));
            }
        }

        // Graphic Control Extension
        self.writer.write_all(&[
            0x21,
            0xF9,
            0x04,
            0x04, // disposal = do not dispose
            (delay_cs & 0xFF) as u8,
            (delay_cs >> 8) as u8,
            0x00,
            0x00,
        ])?;

        // Image Descriptor
        self.writer.write_all(&[0x2C])?;
        self.writer.write_all(&0u16.to_le_bytes())?;
        self.writer.write_all(&0u16.to_le_bytes())?;
        self.writer.write_all(&self.width.to_le_bytes())?;
        self.writer.write_all(&self.height.to_le_bytes())?;
        self.writer.write_all(&[0x00])?;

        // LZW Minimum Code Size = 8 (256 colors)
        self.writer.write_all(&[8u8])?;
        let compressed = lzw_encode_8bit(&indices);
        for chunk in compressed.chunks(255) {
            self.writer.write_all(&[chunk.len() as u8])?;
            self.writer.write_all(chunk)?;
        }
        self.writer.write_all(&[0x00])?; // Block terminator
        self.frame_count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<u32> {
        self.writer.write_all(&[0x3B])?; // GIF Trailer
        self.writer.flush()?;
        Ok(self.frame_count)
    }
}

/// Variable-width GIF LZW encoder for 8-bit indices (clear=256, EOI=257, max code=4095).
fn lzw_encode_8bit(indices: &[u8]) -> Vec<u8> {
    const CLEAR_CODE: u16 = 256;
    const EOI_CODE: u16 = 257;
    const FIRST_CODE: u16 = 258;
    const MAX_CODE: u16 = 4095;

    // Fast flat hash table `(prefix << 8) | suffix -> code` to keep encoding allocation-light.
    const TABLE_SIZE: usize = 8192;
    const EMPTY_KEY: u32 = u32::MAX;
    let mut keys = vec![EMPTY_KEY; TABLE_SIZE];
    let mut vals = vec![0u16; TABLE_SIZE];

    let mut out = Vec::with_capacity(indices.len() / 2 + 16);
    let mut bit_buf: u32 = 0;
    let mut bit_count: u8 = 0;

    let mut emit = |code: u16, code_size: u8, out: &mut Vec<u8>| {
        bit_buf |= u32::from(code) << bit_count;
        bit_count += code_size;
        while bit_count >= 8 {
            out.push((bit_buf & 0xFF) as u8);
            bit_buf >>= 8;
            bit_count -= 8;
        }
    };

    let mut code_size: u8 = 9;
    let mut next_code: u16 = FIRST_CODE;
    emit(CLEAR_CODE, code_size, &mut out);

    if let Some(&first) = indices.first() {
        let mut prefix = u16::from(first);
        for &sym in &indices[1..] {
            let key = (u32::from(prefix) << 8) | u32::from(sym);
            let mut slot = (((key.wrapping_mul(2654435761)) >> 19) as usize) & (TABLE_SIZE - 1);
            let mut found = None;
            loop {
                let k = keys[slot];
                if k == key {
                    found = Some(vals[slot]);
                    break;
                }
                if k == EMPTY_KEY {
                    break;
                }
                slot = (slot + 1) & (TABLE_SIZE - 1);
            }

            if let Some(code) = found {
                prefix = code;
            } else {
                emit(prefix, code_size, &mut out);
                if next_code <= MAX_CODE {
                    keys[slot] = key;
                    vals[slot] = next_code;
                    if next_code == (1u16 << code_size) && code_size < 12 {
                        code_size += 1;
                    }
                    next_code += 1;
                } else {
                    emit(CLEAR_CODE, code_size, &mut out);
                    keys.fill(EMPTY_KEY);
                    code_size = 9;
                    next_code = FIRST_CODE;
                }
                prefix = u16::from(sym);
            }
        }
        emit(prefix, code_size, &mut out);
    }

    emit(EOI_CODE, code_size, &mut out);
    if bit_count > 0 {
        out.push((bit_buf & 0xFF) as u8);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_gif89a_loop_with_multiple_frames() {
        let mut buf = Vec::new();
        let mut enc = GifEncoder::new(&mut buf, 16, 12).expect("gif init");
        let mut frame1 = vec![0u8; 16 * 12 * 3];
        for (i, b) in frame1.iter_mut().enumerate() {
            *b = ((i * 13) % 256) as u8;
        }
        let frame2 = vec![200u8; 16 * 12 * 3];
        enc.write_rgb_frame(&frame1, 8).expect("f1");
        enc.write_rgb_frame(&frame2, 8).expect("f2");
        let n = enc.finish().expect("finish");

        assert_eq!(n, 2);
        assert!(buf.starts_with(b"GIF89a"));
        assert!(buf.windows(11).any(|w| w == b"NETSCAPE2.0"));
        assert_eq!(buf.last().copied(), Some(0x3B));
    }
}
