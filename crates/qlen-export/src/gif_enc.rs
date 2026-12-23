//! Zero-dependency pure-Rust GIF89a animated encoder with a 256-color palette per frame, Bayer 4x4
//! ordered dithering, and variable-width LZW compression (zero external FFmpeg required for GIF loops).

use std::io::Write;

const BAYER_4X4: [[i16; 4]; 4] = [
    [-8, 0, -6, 2],
    [4, -4, 6, -2],
    [-5, 3, -7, 1],
    [7, -1, 5, -3],
];

/// 256 colors picked from one frame, plus a lookup from 15-bit color to palette index.
struct FramePalette {
    colors: Vec<[u8; 3]>,
    /// `NOT_MAPPED` until a color is first needed.
    lookup: Vec<u16>,
}

const NOT_MAPPED: u16 = u16::MAX;

fn key_of(px: [i32; 3]) -> usize {
    let c = |v: i32| (v.clamp(0, 255) >> 3) as usize;
    (c(px[0]) << 10) | (c(px[1]) << 5) | c(px[2])
}

impl FramePalette {
    /// Median cut: keeps splitting the group of colors with the largest spread.
    fn from_frame(rgb: &[u8]) -> Self {
        // Per 15-bit color: pixel count, then the sum of each channel.
        let mut bins = vec![[0u32; 4]; 1 << 15];
        for px in rgb.as_chunks::<3>().0 {
            let bin = &mut bins[key_of(px.map(i32::from))];
            bin[0] += 1;
            for c in 0..3 {
                bin[c + 1] += u32::from(px[c]);
            }
        }
        let mut colors: Vec<([u8; 3], u32, usize)> = bins
            .iter()
            .enumerate()
            .filter(|(_, b)| b[0] > 0)
            .map(|(key, b)| ([1, 2, 3].map(|c| (b[c] / b[0]) as u8), b[0], key))
            .collect();

        // Score, widest channel, and range in `colors`. A group with one color scores 0.
        let measure = |colors: &[([u8; 3], u32, usize)], from: usize, to: usize| {
            let group = &colors[from..to];
            let spread = [0, 1, 2].map(|c| {
                let v = || group.iter().map(|(px, ..)| px[c]);
                u64::from(v().max().unwrap_or(0) - v().min().unwrap_or(0))
            });
            let widest = (0..3).max_by_key(|&c| spread[c]).unwrap_or(0);
            let count: u64 = group.iter().map(|&(_, n, _)| u64::from(n)).sum();
            (count * spread[widest] * spread[widest], widest, from, to)
        };
        let mut groups = vec![measure(&colors, 0, colors.len())];
        while groups.len() < 256 {
            let Some(at) = (0..groups.len()).max_by_key(|&i| groups[i].0) else {
                break;
            };
            let (score, channel, from, to) = groups[at];
            if score == 0 {
                break;
            }
            let group = &mut colors[from..to];
            group.sort_unstable_by_key(|(px, ..)| px[channel]);
            let half = group.iter().map(|&(_, n, _)| u64::from(n)).sum::<u64>() / 2;
            let mut seen = 0u64;
            let below = group
                .iter()
                .take_while(|&&(_, n, _)| {
                    seen += u64::from(n);
                    seen <= half
                })
                .count()
                .clamp(1, to - from - 1);
            groups[at] = measure(&colors, from, from + below);
            groups.push(measure(&colors, from + below, to));
        }

        let mut lookup = vec![NOT_MAPPED; 1 << 15];
        let colors = groups
            .iter()
            .enumerate()
            .map(|(i, &(_, _, from, to))| {
                let group = &colors[from..to];
                let total: u64 = group.iter().map(|&(_, n, _)| u64::from(n)).sum();
                for &(_, _, key) in group {
                    lookup[key] = i as u16;
                }
                [0, 1, 2].map(|c| {
                    let sum: u64 = group
                        .iter()
                        .map(|(px, n, _)| u64::from(px[c]) * u64::from(*n))
                        .sum();
                    ((sum + total / 2) / total.max(1)) as u8
                })
            })
            .collect();
        Self { colors, lookup }
    }

    /// Palette index of a pixel, with light ordered dithering to hide color steps.
    fn index_of(&mut self, px: [u8; 3], x: usize, y: usize) -> u8 {
        let d = i32::from(BAYER_4X4[y & 3][x & 3]) / 2;
        let key = key_of(px.map(|v| i32::from(v) + d));
        if self.lookup[key] == NOT_MAPPED {
            let want = [10, 5, 0].map(|shift| ((key >> shift) & 31) as i32 * 8 + 4);
            let distance =
                |c: &[u8; 3]| -> i32 { (0..3).map(|i| (i32::from(c[i]) - want[i]).pow(2)).sum() };
            let nearest = (0..self.colors.len()).min_by_key(|&i| distance(&self.colors[i]));
            self.lookup[key] = nearest.unwrap_or(0) as u16;
        }
        self.lookup[key] as u8
    }
}

pub struct GifEncoder<W: Write> {
    writer: W,
    width: u16,
    height: u16,
    frame_count: u32,
}

impl<W: Write> GifEncoder<W> {
    pub fn new(mut writer: W, width: u16, height: u16) -> std::io::Result<Self> {
        // GIF89a header
        writer.write_all(b"GIF89a")?;
        // Logical Screen Descriptor: width, height, 8-bit color. Every frame has its own palette.
        writer.write_all(&width.to_le_bytes())?;
        writer.write_all(&height.to_le_bytes())?;
        writer.write_all(&[0x70, 0x00, 0x00])?;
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

        let pixels = rgb[..w * h * 3].as_chunks::<3>().0;
        let mut palette = FramePalette::from_frame(pixels.as_flattened());
        let indices: Vec<u8> = pixels
            .iter()
            .enumerate()
            .map(|(i, &px)| palette.index_of(px, i % w, i / w))
            .collect();
        let mut color_table = [0u8; 256 * 3];
        for (dst, src) in color_table
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(&palette.colors)
        {
            *dst = *src;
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
        // Local color table with 256 entries
        self.writer.write_all(&[0x87])?;
        self.writer.write_all(&color_table)?;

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
        // Decoders add one more entry for the last code, which can make the end code longer.
        if next_code == (1u16 << code_size) && code_size < 12 {
            code_size += 1;
        }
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

    fn unpack_lzw(data: &[u8]) -> Vec<u8> {
        let (mut bit, mut size) = (0usize, 9usize);
        let mut dict: Vec<Vec<u8>> = Vec::new();
        let mut prev: Option<Vec<u8>> = None;
        let mut indices = Vec::new();
        loop {
            let code = (0..size).fold(0usize, |c, i| {
                c | usize::from(data[(bit + i) / 8] >> ((bit + i) % 8) & 1) << i
            });
            bit += size;
            if code == 256 {
                dict = (0..258).map(|i| vec![i as u8]).collect();
                (size, prev) = (9, None);
                continue;
            }
            if code == 257 {
                return indices;
            }
            let entry = match (&prev, dict.get(code)) {
                (_, Some(e)) => e.clone(),
                (Some(p), None) => [&p[..], &p[..1]].concat(),
                (None, None) => panic!("bad LZW code"),
            };
            if let Some(p) = prev {
                if dict.len() < 4096 {
                    dict.push([&p[..], &entry[..1]].concat());
                }
            }
            if dict.len() == 1 << size && size < 12 {
                size += 1;
            }
            indices.extend_from_slice(&entry);
            prev = Some(entry);
        }
    }

    #[test]
    fn a_picture_can_end_at_any_point_of_the_code_table() {
        // Every pair is new, so each byte is one code and the table fills as fast as it can.
        let mut noise = Vec::new();
        for step in (1..=65u8).step_by(2) {
            let mut at = 0u8;
            for _ in 0..256 {
                noise.push(at);
                at = at.wrapping_add(step);
            }
        }
        // Codes grow by a bit at 255, 767 and 1791. At 8445 the last byte has no spare bits.
        for len in [1, 254, 255, 256, 767, 1791, 8444, 8445] {
            let picture = &noise[..len];
            assert_eq!(unpack_lzw(&lzw_encode_8bit(picture)), picture, "{len}");
        }
    }

    /// Decodes a file written by `GifEncoder` into RGB frames.
    fn decode(gif: &[u8], w: usize, h: usize) -> Vec<Vec<u8>> {
        assert!(gif.starts_with(b"GIF89a"));
        let mut at = 13 + 19;
        let mut frames = Vec::new();
        while gif[at] == 0x21 {
            let table = &gif[at + 18..at + 18 + 768];
            at += 18 + 768 + 1;
            let mut data = Vec::new();
            while gif[at] != 0 {
                let len = usize::from(gif[at]);
                data.extend_from_slice(&gif[at + 1..at + 1 + len]);
                at += 1 + len;
            }
            at += 1;

            let indices = unpack_lzw(&data);
            assert_eq!(indices.len(), w * h);
            frames.push(
                indices
                    .iter()
                    .flat_map(|&i| table[usize::from(i) * 3..][..3].to_vec())
                    .collect(),
            );
        }
        assert_eq!(gif[at], 0x3B);
        frames
    }

    #[test]
    fn frames_decode_back_to_the_same_colors() {
        let (w, h) = (160usize, 90usize);
        // A color gradient with far more than 256 colors, then one flat color.
        let gradient: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [
                    (x * 255 / w) as u8,
                    (y * 255 / h) as u8,
                    ((x + y) % 200) as u8,
                ]
            })
            .collect();
        let flat = [203u8, 87, 41].repeat(w * h);

        let mut buf = Vec::new();
        let mut enc = GifEncoder::new(&mut buf, w as u16, h as u16).expect("gif init");
        enc.write_rgb_frame(&gradient, 8).expect("f1");
        enc.write_rgb_frame(&flat, 8).expect("f2");
        assert_eq!(enc.finish().expect("finish"), 2);

        let frames = decode(&buf, w, h);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1], flat, "a flat color must stay exact");
        let error: f64 = gradient
            .iter()
            .zip(&frames[0])
            .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs())
            .sum::<f64>()
            / gradient.len() as f64;
        assert!(error < 14.0, "average color error {error}");
    }
}
