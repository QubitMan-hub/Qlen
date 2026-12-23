//! Turns captured frames into the NV12 pictures that both Linux encoders read.

use std::ptr;

use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::PixelFormat;

use crate::{fit_picture, EncodeError, EncodeResult};

/// Memory of an NV12 picture with an even width and height.
pub(super) struct Nv12Target {
    pub y: *mut u8,
    pub y_stride: usize,
    pub uv: *mut u8,
    pub uv_stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Pixels that are converted at once.
const BLOCK: usize = 16;

/// The frame in the size of the output, with black bars if its proportions are different.
/// shortcut: not vectorized, about 10 ms at 1080p. It only runs after a window changed its size.
fn scaled(frame: &CapturedFrame, data: &[u8], stride: usize, dst: &Nv12Target) -> Vec<u8> {
    let mut out = vec![0; dst.width * dst.height * 4];
    let to = (dst.width as u32, dst.height as u32);
    let (x, y, w, h) = fit_picture((frame.width, frame.height), to);
    let [x, y, w, h] = [x, y, w, h].map(|v| v as usize);
    // The two pixels around a place in the output, and the weight of the second in 1/256.
    let around = |at: usize, from: u32, to: usize| {
        let last = (from as usize).saturating_sub(1);
        let place = ((2 * at + 1) * from as usize * 128 / to).saturating_sub(128);
        let first = (place >> 8).min(last);
        (first, (first + 1).min(last), (place & 255) as u32)
    };
    let columns: Vec<_> = (0..w).map(|at| around(at, frame.width, w)).collect();
    let line = |row: usize| data.get(row * stride..row * stride + frame.width as usize * 4);
    for (row, out) in out
        .chunks_exact_mut(dst.width * 4)
        .skip(y)
        .take(h)
        .enumerate()
    {
        let (top, bottom, down) = around(row, frame.height, h);
        let (Some(top), Some(bottom)) = (line(top), line(bottom)) else {
            continue;
        };
        for (pixel, &(left, right, across)) in
            out[x * 4..].as_chunks_mut::<4>().0.iter_mut().zip(&columns)
        {
            for (c, out) in pixel.iter_mut().enumerate() {
                let mix = |line: &[u8]| {
                    let [a, b] = [left, right].map(|at| u32::from(line[at * 4 + c]));
                    a * (256 - across) + b * across
                };
                *out = ((mix(top) * (256 - down) + mix(bottom) * down) >> 16) as u8;
            }
        }
    }
    out
}

/// Writes the frame to `dst` as BT.709.
///
/// # Safety
/// `dst` must point to writable memory of the size that it states.
pub(super) unsafe fn frame_to_nv12(frame: &CapturedFrame, dst: &Nv12Target) -> EncodeResult<()> {
    let FrameSurface::CpuBgra8 { data, stride } = &frame.surface else {
        return Err(EncodeError::EncodeFailed(
            "unknown kind of screen picture".into(),
        ));
    };
    let red_first = frame.pixel_format == PixelFormat::Rgba8Unorm;
    let (mut data, mut stride) = (&data[..], *stride as usize);
    let resized;
    // The output has an even size, so one pixel less is still the same picture.
    let same = |from: u32, to: usize| (to..=to + 1).contains(&(from as usize));
    if !same(frame.width, dst.width) || !same(frame.height, dst.height) {
        resized = scaled(frame, data, stride, dst);
        (data, stride) = (&resized, dst.width * 4);
    }
    let line = |row: usize| {
        let from = row * stride;
        data.get(from..from + dst.width * 4).unwrap_or(&[])
    };
    for row in (0..dst.height).step_by(2) {
        let (top, bottom) = (line(row), line(row + 1));
        for x in (0..dst.width).step_by(BLOCK) {
            let (y0, y1, uv) = convert(&pixels_at(top, x), &pixels_at(bottom, x), red_first);
            let len = BLOCK.min(dst.width - x);
            unsafe {
                let y = dst.y.add(row * dst.y_stride + x);
                ptr::copy_nonoverlapping(y0.as_ptr(), y, len);
                ptr::copy_nonoverlapping(y1.as_ptr(), y.add(dst.y_stride), len);
                let to = dst.uv.add(row / 2 * dst.uv_stride + x);
                ptr::copy_nonoverlapping(uv.as_ptr(), to, len);
            }
        }
    }
    Ok(())
}

/// One block of a line, black after its end.
#[inline]
fn pixels_at(line: &[u8], x: usize) -> [u8; BLOCK * 4] {
    let rest = line.get(x * 4..).unwrap_or(&[]);
    rest.first_chunk().copied().unwrap_or_else(|| {
        let mut block = [0; BLOCK * 4];
        block[..rest.len()].copy_from_slice(rest);
        block
    })
}

/// Two rows of brightness, and the colour of each 2x2 pixels.
type Nv12Block = ([u8; BLOCK], [u8; BLOCK], [u8; BLOCK]);

/// Every x86-64 processor has SSE2. The compiler does not find this by itself, and is half as fast.
#[cfg(target_arch = "x86_64")]
#[inline]
fn convert(top: &[u8; BLOCK * 4], bottom: &[u8; BLOCK * 4], red_first: bool) -> Nv12Block {
    use std::arch::x86_64::*;

    // Bytes 0 and 2 of a pixel are multiplied together, then byte 1.
    let pair = |first: i16, third: i16| {
        let (low, high) = if red_first {
            (third, first)
        } else {
            (first, third)
        };
        i32::from(low as u16) | i32::from(high) << 16
    };
    let green = |g: i16| i32::from(g as u16);
    unsafe {
        let load = |bytes: &[u8; BLOCK * 4]| {
            let from = bytes.as_ptr().cast::<__m128i>();
            [0, 1, 2, 3].map(|i| _mm_loadu_si128(from.add(i)))
        };
        let pack = |v: [__m128i; 4]| {
            let words = [_mm_packs_epi32(v[0], v[1]), _mm_packs_epi32(v[2], v[3])];
            let mut out = [0u8; BLOCK];
            _mm_storeu_si128(
                out.as_mut_ptr().cast(),
                _mm_packus_epi16(words[0], words[1]),
            );
            out
        };
        let even = _mm_set1_epi32(0x00FF_00FF);
        let weigh = |pixels, blue_red: i32, green: i32, plus: i32| {
            let outer = _mm_and_si128(pixels, even);
            let inner = _mm_and_si128(_mm_srli_epi32(pixels, 8), even);
            let sum = _mm_add_epi32(
                _mm_madd_epi16(outer, _mm_set1_epi32(blue_red)),
                _mm_madd_epi16(inner, _mm_set1_epi32(green)),
            );
            _mm_srai_epi32(_mm_add_epi32(sum, _mm_set1_epi32(128 + (plus << 8))), 8)
        };
        let luma = |v| weigh(v, pair(16, 47), green(157), 16);
        let (top, bottom) = (load(top), load(bottom));
        let chroma = [0, 1, 2, 3].map(|i| {
            let rows = _mm_avg_epu8(top[i], bottom[i]);
            let mean = _mm_avg_epu8(rows, _mm_srli_epi64(rows, 32));
            let u = weigh(mean, pair(112, -26), green(-87), 128);
            let v = weigh(mean, pair(-10, 112), green(-102), 128);
            _mm_or_si128(
                _mm_and_si128(u, _mm_set_epi32(0, -1, 0, -1)),
                _mm_slli_epi64(v, 32),
            )
        });
        (pack(top.map(luma)), pack(bottom.map(luma)), pack(chroma))
    }
}

#[cfg(not(target_arch = "x86_64"))]
use convert_plain as convert;

#[cfg(any(test, not(target_arch = "x86_64")))]
fn convert_plain(top: &[u8; BLOCK * 4], bottom: &[u8; BLOCK * 4], red_first: bool) -> Nv12Block {
    let (red, blue) = if red_first { (0, 2) } else { (2, 0) };
    let luma = |px: &[u8; BLOCK * 4]| {
        std::array::from_fn(|i| {
            let [r, g, b] = [red, 1, blue].map(|c| u16::from(px[i * 4 + c]));
            ((47 * r + 157 * g + 16 * b + 128) >> 8) as u8 + 16
        })
    };
    let mut uv = [0; BLOCK];
    for (i, uv) in uv.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let [r, g, b] = [red, 1, blue].map(|c| {
            let [left, right] = [i * 8 + c, i * 8 + 4 + c];
            let sum = [top[left], top[right], bottom[left], bottom[right]];
            (sum.map(i16::from).iter().sum::<i16>() + 2) >> 2
        });
        *uv = [
            (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128) as u8,
            (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8,
        ];
    }
    (luma(top), luma(bottom), uv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use qlen_core::ColorSpace;

    #[test]
    fn both_versions_give_bt709() {
        let mut seed = 1u32;
        let mut noise = || -> [u8; BLOCK * 4] {
            std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
        };
        let near = |a: &[u8], b: &[u8], most: u8| {
            assert!(
                a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= most),
                "{a:?} {b:?}"
            );
        };
        for round in 0..2_000 {
            let (top, bottom) = (noise(), noise());
            let fast = convert(&top, &bottom, round % 2 == 0);
            let plain = convert_plain(&top, &bottom, round % 2 == 0);
            assert_eq!((fast.0, fast.1), (plain.0, plain.1));
            near(&fast.2, &plain.2, 1);
        }
        for color in [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
        ] {
            let block = std::array::from_fn(|i| *color.get(i % 4).unwrap_or(&0));
            let [r, g, b] = color.map(f64::from);
            let y = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
            let luma = (y - 16.0) * 255.0 / 219.0;
            let u = 128.0 + (b - luma) / 1.8556 * 224.0 / 255.0;
            let v = 128.0 + (r - luma) / 1.5748 * 224.0 / 255.0;
            let (y0, _, uv) = convert(&block, &block, true);
            near(&y0, &[y.round() as u8; BLOCK], 1);
            near(&uv[..2], &[u.round() as u8, v.round() as u8], 1);
        }
    }

    #[test]
    fn a_resized_window_is_scaled_to_fit() {
        let frame = CapturedFrame {
            width: 4,
            height: 2,
            pixel_format: PixelFormat::Rgba8Unorm,
            color_space: ColorSpace::SdrRec709,
            pts_us: 0,
            surface: FrameSurface::CpuBgra8 {
                data: [255, 0, 0, 255].repeat(4 * 2).into(),
                stride: 16,
            },
        };
        let (mut y, mut uv) = (vec![1u8; 24 * 4], vec![1u8; 24 * 2]);
        let dst = Nv12Target {
            y: y.as_mut_ptr(),
            y_stride: 24,
            uv: uv.as_mut_ptr(),
            uv_stride: 24,
            width: 18,
            height: 4,
        };
        unsafe { frame_to_nv12(&frame, &dst) }.unwrap();
        // Twice as large in the middle, black next to it, and the unused bytes of a row untouched.
        for row in y.as_chunks::<24>().0 {
            assert_eq!((&row[..4], &row[4..12]), (&[16; 4][..], &[63; 8][..]));
            assert_eq!((&row[12..18], &row[18..]), (&[16; 6][..], &[1; 6][..]));
        }
        for row in uv.as_chunks::<24>().0 {
            assert_eq!(
                (row[2..6].to_vec(), row[10..14].to_vec()),
                (vec![128, 128, 102, 240], vec![102, 240, 128, 128])
            );
            assert_eq!(row[16..20], [128, 128, 1, 1]);
        }
    }

    #[test]
    fn a_larger_window_is_not_cut_off() {
        // Left half white, right half black, twice as wide and high as the output.
        let row: Vec<u8> = (0..64)
            .flat_map(|x| [if x < 32 { 255 } else { 0 }; 4])
            .collect();
        let frame = CapturedFrame {
            width: 64,
            height: 32,
            pixel_format: PixelFormat::Bgra8Unorm,
            color_space: ColorSpace::SdrRec709,
            pts_us: 0,
            surface: FrameSurface::CpuBgra8 {
                data: row.repeat(32).into(),
                stride: 64 * 4,
            },
        };
        let (mut y, mut uv) = (vec![1u8; 32 * 16], vec![1u8; 32 * 8]);
        let dst = Nv12Target {
            y: y.as_mut_ptr(),
            y_stride: 32,
            uv: uv.as_mut_ptr(),
            uv_stride: 32,
            width: 32,
            height: 16,
        };
        unsafe { frame_to_nv12(&frame, &dst) }.unwrap();
        for row in y.as_chunks::<32>().0 {
            assert_eq!((&row[..16], &row[16..]), (&[235; 16][..], &[16; 16][..]));
        }
    }
}
