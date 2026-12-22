//! Zero-FFmpeg Windows Media Foundation native transcoder for Discord 10/50/500 MB auto-fit,
//! 9:16 vertical crop, and animated GIF89a export.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFStartup, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFSTARTUP_NOSOCKET, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::gif_enc::GifEncoder;
use crate::share::normalize_windows_shell_path;
use crate::{ExportError, ExportResult};

static MF_EXPORT_INIT: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mf_started() -> ExportResult<()> {
    // Initialize COM MTA on every calling thread (HTTP worker threads are spawned per request).
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let res = MF_EXPORT_INIT.get_or_init(|| unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup failed: {e}"))
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(ExportError::Failed(msg.clone())),
    }
}

fn wide_clean_path(p: &Path) -> Vec<u16> {
    let clean = normalize_windows_shell_path(&p.to_string_lossy());
    clean.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

fn open_nv12_source_reader(
    input: &Path,
) -> ExportResult<(
    windows::Win32::Media::MediaFoundation::IMFSourceReader,
    u32,
    u32,
    u32,
    u32,
    usize,
)> {
    ensure_mf_started()?;
    let in_w = wide_clean_path(input);

    let mut reader_attrs = None;
    unsafe {
        MFCreateAttributes(&mut reader_attrs, 1)
            .map_err(|e| ExportError::Failed(format!("MFCreateAttributes(reader): {e}")))?;
    }
    let reader_attrs =
        reader_attrs.ok_or_else(|| ExportError::Failed("null MF attributes".into()))?;
    unsafe {
        let _ = reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
    }

    let reader = unsafe {
        MFCreateSourceReaderFromURL(PCWSTR(in_w.as_ptr()), &reader_attrs)
            .map_err(|e| ExportError::Failed(format!("MFCreateSourceReaderFromURL: {e}")))?
    };

    let native_vmt = unsafe {
        reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            .map_err(|e| ExportError::Failed(format!("GetNativeMediaType(video): {e}")))?
    };
    let (src_w, src_h) = unpack_u32_pair(
        unsafe { native_vmt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .unwrap_or_else(|_| pack_u32_pair(1920, 1080)),
    );
    let (raw_fps_num, raw_fps_den) = unpack_u32_pair(
        unsafe { native_vmt.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or_else(|_| pack_u32_pair(60, 1)),
    );
    // Normalize rational FPS (e.g. 90000/1500 -> 60/1) so mfmp4srcsnk.dll never sees num < den.
    let fps_num = if raw_fps_num > 0 && raw_fps_den > 0 {
        ((f64::from(raw_fps_num) / f64::from(raw_fps_den)).round() as u32).clamp(15, 120)
    } else {
        60
    };
    let fps_den = 1u32;

    // Request NV12 directly (100% natively supported by every Windows H.264/HEVC/AV1 decoder MFT).
    let dec_vmt = unsafe {
        MFCreateMediaType()
            .map_err(|e| ExportError::Failed(format!("MFCreateMediaType(dec_v): {e}")))?
    };
    unsafe {
        dec_vmt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| ExportError::Failed(format!("dec_v major: {e}")))?;
        dec_vmt
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| ExportError::Failed(format!("dec_v subtype: {e}")))?;
        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &dec_vmt)
            .map_err(|e| ExportError::Failed(format!("SetCurrentMediaType(NV12): {e}")))?;
    }

    let cur_vmt = unsafe {
        reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(|e| ExportError::Failed(format!("GetCurrentMediaType(video): {e}")))?
    };
    let (dec_w, dec_h) = unpack_u32_pair(
        unsafe { cur_vmt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .unwrap_or_else(|_| pack_u32_pair(src_w, src_h)),
    );
    let stride = unsafe { cur_vmt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|s| (s as i32).unsigned_abs() as usize)
        .unwrap_or(dec_w as usize)
        .max(dec_w as usize);

    Ok((reader, dec_w, dec_h, fps_num, fps_den, stride))
}

/// Transcodes an MP4 natively via Windows Media Foundation (`IMFSourceReader` NV12 -> `IMFSinkWriter`)
/// to hit exact Discord file-size targets or 9:16 vertical crop with zero external FFmpeg.
pub fn transcode_mp4_native(
    input: &Path,
    output: &Path,
    video_kbps: u32,
    audio_kbps: u32,
    target_height: Option<u32>,
    vertical_9x16: bool,
) -> ExportResult<()> {
    let (reader, dec_w, dec_h, fps_num, fps_den, src_stride) = open_nv12_source_reader(input)?;

    // Determine output geometry (even dims).
    let (out_w, out_h) = if vertical_9x16 {
        (1080u32, 1920u32)
    } else if let Some(th) = target_height {
        let h = (th & !1).max(64);
        let w =
            ((((u64::from(dec_w) * u64::from(h)) / u64::from(dec_h.max(1))) as u32) & !1).max(64);
        (w, h)
    } else {
        ((dec_w & !1).max(64), (dec_h & !1).max(64))
    };

    // Configure optional audio stream (48 kHz 16-bit stereo PCM -> AAC).
    let has_audio = unsafe {
        reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
            .is_ok()
    };
    if has_audio {
        if let Ok(dec_amt) = unsafe { MFCreateMediaType() } {
            unsafe {
                let _ = dec_amt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                let _ = dec_amt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM);
                let _ = dec_amt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                let _ = dec_amt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                let _ = dec_amt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                let _ = dec_amt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4);
                let _ = dec_amt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4);
                let _ = reader.SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    None,
                    &dec_amt,
                );
            }
        }
    }

    // Create SinkWriter writing to a `.tmp.mp4` sibling for atomic commit.
    let tmp_path = {
        let mut s = output.as_os_str().to_os_string();
        s.push(".tmp.mp4");
        std::path::PathBuf::from(s)
    };
    let out_w_path = wide_clean_path(&tmp_path);

    let mut writer_attrs = None;
    unsafe {
        MFCreateAttributes(&mut writer_attrs, 2)
            .map_err(|e| ExportError::Failed(format!("MFCreateAttributes(writer): {e}")))?;
    }
    let writer_attrs =
        writer_attrs.ok_or_else(|| ExportError::Failed("null writer MF attributes".into()))?;
    unsafe {
        let _ = writer_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        let _ = writer_attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
    }

    let writer = unsafe {
        MFCreateSinkWriterFromURL(PCWSTR(out_w_path.as_ptr()), None, &writer_attrs)
            .map_err(|e| ExportError::Failed(format!("MFCreateSinkWriterFromURL: {e}")))?
    };

    // Output H.264 stream on SinkWriter.
    let out_vmt = unsafe {
        MFCreateMediaType()
            .map_err(|e| ExportError::Failed(format!("MFCreateMediaType(out_v): {e}")))?
    };
    let frame_size = pack_u32_pair(out_w, out_h);
    let frame_rate = pack_u32_pair(fps_num, fps_den);
    let par = pack_u32_pair(1, 1);
    unsafe {
        out_vmt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| ExportError::Failed(format!("out_v major: {e}")))?;
        out_vmt
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| ExportError::Failed(format!("out_v subtype: {e}")))?;
        out_vmt
            .SetUINT32(&MF_MT_AVG_BITRATE, video_kbps.max(150) * 1_000)
            .map_err(|e| ExportError::Failed(format!("out_v bitrate: {e}")))?;
        out_vmt
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| ExportError::Failed(format!("out_v interlace: {e}")))?;
        out_vmt
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| ExportError::Failed(format!("out_v size: {e}")))?;
        out_vmt
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| ExportError::Failed(format!("out_v fps: {e}")))?;
        out_vmt
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
            .map_err(|e| ExportError::Failed(format!("out_v par: {e}")))?;
    }
    let video_stream_idx = unsafe {
        writer
            .AddStream(&out_vmt)
            .map_err(|e| ExportError::Failed(format!("SinkWriter::AddStream(video): {e}")))?
    };

    let in_vmt = unsafe {
        MFCreateMediaType()
            .map_err(|e| ExportError::Failed(format!("MFCreateMediaType(in_v): {e}")))?
    };
    unsafe {
        in_vmt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| ExportError::Failed(format!("in_v major: {e}")))?;
        in_vmt
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| ExportError::Failed(format!("in_v subtype: {e}")))?;
        in_vmt
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| ExportError::Failed(format!("in_v interlace: {e}")))?;
        in_vmt
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| ExportError::Failed(format!("in_v size: {e}")))?;
        in_vmt
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| ExportError::Failed(format!("in_v fps: {e}")))?;
        in_vmt
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
            .map_err(|e| ExportError::Failed(format!("in_v par: {e}")))?;
        writer
            .SetInputMediaType(video_stream_idx, &in_vmt, None)
            .map_err(|e| ExportError::Failed(format!("SetInputMediaType(NV12): {e}")))?;
    }

    let mut audio_stream_idx: Option<u32> = None;
    if has_audio {
        let aac_bytes_per_sec = match audio_kbps {
            0..=112 => 12_000u32,
            113..=144 => 16_000u32,
            145..=176 => 20_000u32,
            _ => 24_000u32,
        };
        if let (Ok(out_amt), Ok(in_amt)) = unsafe { (MFCreateMediaType(), MFCreateMediaType()) } {
            unsafe {
                let _ = out_amt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                let _ = out_amt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC);
                let _ = out_amt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                let _ = out_amt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                let _ = out_amt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                let _ = out_amt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_sec);
                let _ = out_amt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0);

                let _ = in_amt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                let _ = in_amt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM);
                let _ = in_amt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                let _ = in_amt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                let _ = in_amt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                let _ = in_amt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4);
                let _ = in_amt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4);

                if let Ok(aidx) = writer.AddStream(&out_amt) {
                    if writer.SetInputMediaType(aidx, &in_amt, None).is_ok() {
                        audio_stream_idx = Some(aidx);
                    }
                }
            }
        }
    }

    unsafe {
        writer
            .BeginWriting()
            .map_err(|e| ExportError::Failed(format!("SinkWriter::BeginWriting: {e}")))?;
    }

    // Pump video frames (NV12 -> optional 9:16 crop / scale NV12 -> SinkWriter H.264).
    let nv12_len = (out_w as usize) * (out_h as usize) * 3 / 2;
    let mut nv12_scratch = vec![0u8; nv12_len];
    let frame_dur_hns = (10_000_000i64 * i64::from(fps_den)) / i64::from(fps_num);
    let mut last_v_ts: Option<i64> = None;
    let mut frames_written: u64 = 0;

    loop {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample_opt = None;
        let res = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )
        };
        if res.is_err() || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            continue;
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len = 0u32;
        if unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }.is_err() || ptr.is_null() {
            continue;
        }
        let src_slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        scale_crop_nv12(
            src_slice,
            dec_w as usize,
            dec_h as usize,
            src_stride,
            out_w as usize,
            out_h as usize,
            vertical_9x16,
            &mut nv12_scratch,
        );
        unsafe {
            let _ = buf.Unlock();
        }

        let clean_ts = match last_v_ts {
            Some(prev) if ts <= prev => prev + frame_dur_hns,
            _ => ts.max(0),
        };
        last_v_ts = Some(clean_ts);

        let out_buf = unsafe {
            MFCreateMemoryBuffer(nv12_len as u32)
                .map_err(|e| ExportError::Failed(format!("MFCreateMemoryBuffer: {e}")))?
        };
        unsafe {
            let mut out_ptr: *mut u8 = std::ptr::null_mut();
            out_buf
                .Lock(&mut out_ptr, None, None)
                .map_err(|e| ExportError::Failed(format!("Lock(out_v): {e}")))?;
            std::ptr::copy_nonoverlapping(nv12_scratch.as_ptr(), out_ptr, nv12_len);
            let _ = out_buf.Unlock();
            let _ = out_buf.SetCurrentLength(nv12_len as u32);
        }
        let out_sample = unsafe {
            MFCreateSample()
                .map_err(|e| ExportError::Failed(format!("MFCreateSample(out_v): {e}")))?
        };
        unsafe {
            let _ = out_sample.AddBuffer(&out_buf);
            let _ = out_sample.SetSampleTime(clean_ts);
            let _ = out_sample.SetSampleDuration(frame_dur_hns);
            writer
                .WriteSample(video_stream_idx, &out_sample)
                .map_err(|e| ExportError::Failed(format!("WriteSample(video): {e}")))?;
        }
        frames_written += 1;
    }

    if frames_written == 0 {
        drop(writer);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ExportError::Failed(
            "native transcoder decoded zero video frames".into(),
        ));
    }

    // Pump audio PCM samples directly into SinkWriter's AAC encoder.
    if let Some(aidx) = audio_stream_idx {
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample_opt = None;
            let res = unsafe {
                reader.ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample_opt),
                )
            };
            if res.is_err() || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            if let Some(sample) = sample_opt {
                let _ = unsafe { writer.WriteSample(aidx, &sample) };
            }
        }
    }

    unsafe {
        writer
            .Finalize()
            .map_err(|e| ExportError::Failed(format!("SinkWriter::Finalize: {e}")))?;
    }
    drop(writer);
    drop(reader);

    if let Err(err) = qlen_core::config::atomic_rename_with_retry(&tmp_path, output) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ExportError::Failed(format!(
            "finalize output failed: {err}"
        )));
    }
    Ok(())
}

/// Exports an animated GIF89a loop natively via Windows Media Foundation NV12 `IMFSourceReader`
/// + pure-Rust `GifEncoder` (zero FFmpeg required on Windows).
pub fn export_gif_native(input: &Path, output: &Path) -> ExportResult<()> {
    let (reader, dec_w, dec_h, _fps_num, _fps_den, src_stride) = open_nv12_source_reader(input)?;

    // Target 480px wide (crisp and Discord-friendly size) preserving aspect ratio.
    let out_w = dec_w.clamp(64, 480) & !1;
    let out_h =
        (((u64::from(dec_h) * u64::from(out_w)) / u64::from(dec_w.max(1))) as u32).max(48) & !1;

    let tmp_path = {
        let mut s = output.as_os_str().to_os_string();
        s.push(".tmp");
        std::path::PathBuf::from(s)
    };
    let file = File::create(&tmp_path)
        .map_err(|e| ExportError::Failed(format!("create gif file failed: {e}")))?;
    let mut enc = GifEncoder::new(BufWriter::new(file), out_w as u16, out_h as u16)
        .map_err(|e| ExportError::Failed(format!("gif header failed: {e}")))?;

    let mut rgb_scratch = vec![0u8; (out_w as usize) * (out_h as usize) * 3];
    // Sample at 12.5 fps (80 ms = 800,000 HNS = 8 centiseconds per frame), capped at 15s (188 frames).
    const STEP_HNS: i64 = 800_000;
    const MAX_FRAMES: u32 = 188;
    let mut next_ts_hns: i64 = 0;
    let mut written: u32 = 0;

    while written < MAX_FRAMES {
        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample_opt = None;
        let res = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )
        };
        if res.is_err() || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        if ts < next_ts_hns && written > 0 {
            continue;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            continue;
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len = 0u32;
        if unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }.is_err() || ptr.is_null() {
            continue;
        }
        let src_slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        nv12_to_rgb24_scaled(
            src_slice,
            dec_w as usize,
            dec_h as usize,
            src_stride,
            out_w as usize,
            out_h as usize,
            &mut rgb_scratch,
        );
        unsafe {
            let _ = buf.Unlock();
        }
        enc.write_rgb_frame(&rgb_scratch, 8)
            .map_err(|e| ExportError::Failed(format!("write gif frame failed: {e}")))?;
        written += 1;
        next_ts_hns = ts.max(next_ts_hns) + STEP_HNS;
    }

    let frames = enc
        .finish()
        .map_err(|e| ExportError::Failed(format!("finish gif failed: {e}")))?;
    if frames == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ExportError::Failed(
            "no video frames decoded for GIF".into(),
        ));
    }
    if let Err(err) = qlen_core::config::atomic_rename_with_retry(&tmp_path, output) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ExportError::Failed(format!("finalize gif failed: {err}")));
    }
    Ok(())
}

/// Scales and optionally center-crops 9:16 directly in NV12 plane space (zero RGB roundtrip).
#[allow(clippy::too_many_arguments)]
fn scale_crop_nv12(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    out_w: usize,
    out_h: usize,
    crop_9x16: bool,
    dst: &mut [u8],
) {
    let (crop_x, crop_w) = if crop_9x16 && src_w * 16 > src_h * 9 {
        let cw = (((src_h * 9) / 16) & !1).max(2).min(src_w);
        (((src_w - cw) / 2) & !1, cw)
    } else {
        (0, src_w)
    };
    let src_uv_base = src_stride * src_h;
    let dst_y_len = out_w * out_h;
    let (dst_y, dst_uv) = dst.split_at_mut(dst_y_len);

    for dy in 0..out_h {
        let sy = (dy * src_h) / out_h;
        let srow = sy * src_stride;
        let drow = &mut dst_y[dy * out_w..(dy + 1) * out_w];
        for (dx, out_px) in drow.iter_mut().enumerate() {
            let sx = crop_x + (dx * crop_w) / out_w;
            let idx = srow + sx;
            if idx < src.len() {
                *out_px = src[idx];
            }
        }
    }

    let out_uv_h = out_h / 2;
    let src_uv_h = (src_h / 2).max(1);
    for dy in 0..out_uv_h {
        let sy = (dy * src_uv_h) / out_uv_h;
        let srow = src_uv_base + sy * src_stride;
        let drow = &mut dst_uv[dy * out_w..(dy + 1) * out_w];
        for pair in 0..(out_w / 2) {
            let sx_even =
                ((crop_x + (pair * 2 * crop_w) / out_w) & !1).min(src_w.saturating_sub(2));
            let idx = srow + sx_even;
            if idx + 1 < src.len() {
                drow[pair * 2] = src[idx];
                drow[pair * 2 + 1] = src[idx + 1];
            }
        }
    }
}

/// Converts NV12 (BT.709 studio range) directly to scaled RGB24 for pure-Rust GIF encoding.
fn nv12_to_rgb24_scaled(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    out_w: usize,
    out_h: usize,
    rgb: &mut [u8],
) {
    let src_uv_base = src_stride * src_h;
    for dy in 0..out_h {
        let sy = (dy * src_h) / out_h;
        let y_row = sy * src_stride;
        let uv_row = src_uv_base + (sy / 2) * src_stride;
        for dx in 0..out_w {
            let sx = (dx * src_w) / out_w;
            let y_idx = y_row + sx;
            let uv_idx = uv_row + (sx & !1);
            if y_idx >= src.len() || uv_idx + 1 >= src.len() {
                continue;
            }
            let c = (i32::from(src[y_idx]) - 16).max(0);
            let d = i32::from(src[uv_idx]) - 128;
            let e = i32::from(src[uv_idx + 1]) - 128;

            // BT.709 studio YUV -> RGB
            let r = (298 * c + 459 * e + 128) >> 8;
            let g = (298 * c - 55 * d - 136 * e + 128) >> 8;
            let b = (298 * c + 541 * d + 128) >> 8;

            let out_idx = (dy * out_w + dx) * 3;
            rgb[out_idx] = r.clamp(0, 255) as u8;
            rgb[out_idx + 1] = g.clamp(0, 255) as u8;
            rgb[out_idx + 2] = b.clamp(0, 255) as u8;
        }
    }
}
