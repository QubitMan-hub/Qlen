use std::sync::OnceLock;

use bytes::Bytes;
use qlen_core::{AudioTrackConfig, BitstreamFormat, EncodedPacket, MediaKind};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFStartup, MFTEnumEx,
    MFSTARTUP_NOSOCKET, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_VERSION,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::devices::ensure_com_mta;
use crate::{AudioEncoder, AudioError, AudioResult};

static MF_AUDIO_INIT: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mf_started() -> AudioResult<()> {
    let res = MF_AUDIO_INIT.get_or_init(|| unsafe {
        ensure_com_mta();
        qlen_core::check_media_parts()?;
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup failed: {e}"))
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(AudioError::InitFailed(msg.clone())),
    }
}

/// In-process Windows Media Foundation AAC-LC encoder (zero external FFmpeg required).
///
/// Consumes interleaved 48 kHz stereo `f32` PCM frames, converts cleanly to 16-bit PCM for the
/// OS AAC MFT, and emits raw AAC-LC access units tagged with exact PTS/duration for MP4 muxing.
pub struct WinMfAacEncoder {
    track_id: u8,
    track_config: AudioTrackConfig,
    transform: IMFTransform,
    mft_provides_samples: bool,
    output_buf_size: u32,
    sample_rate: u32,
    pcm_accum: Vec<i16>,
    base_pts_us: Option<i64>,
    samples_encoded: u64,
}

// SAFETY: `WinMfAacEncoder` is driven exclusively via `&mut self` on a single audio/mux thread,
// with COM initialized MTA.
unsafe impl Send for WinMfAacEncoder {}

impl WinMfAacEncoder {
    pub fn new(
        track_id: u8,
        track_name: impl Into<String>,
        sample_rate: u32,
        bitrate_bps: u32,
    ) -> AudioResult<Self> {
        ensure_mf_started()?;
        let sample_rate = if sample_rate == 44_100 {
            44_100
        } else {
            48_000
        };
        // Windows AAC MFT accepts 96/128/160/192 kbps cleanly.
        let avg_bytes_per_sec = match bitrate_bps {
            0..=112_000 => 12_000u32,       // 96 kbps
            112_001..=144_000 => 16_000u32, // 128 kbps
            144_001..=176_000 => 20_000u32, // 160 kbps
            _ => 24_000u32,                 // 192 kbps
        };

        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        // Prefer built-in synchronous local AAC MFT first so third-party async codec packs never
        // break synchronous ProcessInput/ProcessOutput; fall back to ALL if none found.
        let mut activates = enum_aac_activates(
            &out_info,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        )?;
        if activates.is_empty() {
            activates =
                enum_aac_activates(&out_info, MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER)?;
        }
        if activates.is_empty() {
            return Err(AudioError::InitFailed(
                "Windows AAC Encoder MFT not found".into(),
            ));
        }

        // Configure input (16-bit PCM, stereo, 48 kHz) and output (raw AAC-LC), trying every
        // enumerated MFT candidate in order until one activates and accepts both media types.
        let in_mt = unsafe {
            MFCreateMediaType()
                .map_err(|e| AudioError::InitFailed(format!("MFCreateMediaType(in): {e}")))?
        };
        unsafe {
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(mf_err("in major"))?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(mf_err("in subtype"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(mf_err("in bits"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(mf_err("in rate"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)
                .map_err(mf_err("in ch"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)
                .map_err(mf_err("in align"))?;
            in_mt
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * 4)
                .map_err(mf_err("in avg"))?;
        }

        let out_mt = unsafe {
            MFCreateMediaType()
                .map_err(|e| AudioError::InitFailed(format!("MFCreateMediaType(out): {e}")))?
        };
        unsafe {
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(mf_err("out major"))?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(mf_err("out subtype"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(mf_err("out bits"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(mf_err("out rate"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)
                .map_err(mf_err("out ch"))?;
            out_mt
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)
                .map_err(mf_err("out bitrate"))?;
            out_mt
                .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .map_err(mf_err("out payload"))?;
        }

        let mut chosen_transform: Option<IMFTransform> = None;
        let mut last_err = String::new();
        for activate in activates {
            let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    last_err = format!("ActivateObject(AAC): {e}");
                    continue;
                }
            };
            if let Err(e) = unsafe { transform.SetInputType(0, &in_mt, 0) } {
                last_err = format!("AAC SetInputType: {e}");
                continue;
            }
            if let Err(e) = unsafe { transform.SetOutputType(0, &out_mt, 0) } {
                last_err = format!("AAC SetOutputType: {e}");
                continue;
            }
            chosen_transform = Some(transform);
            break;
        }
        let transform = chosen_transform.ok_or_else(|| {
            AudioError::InitFailed(format!("No usable Windows AAC Encoder MFT: {last_err}"))
        })?;

        let stream_info = unsafe {
            transform
                .GetOutputStreamInfo(0)
                .map_err(mf_err("AAC GetOutputStreamInfo"))?
        };
        let provides_mask =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_samples = (stream_info.dwFlags & provides_mask) != 0;
        let output_buf_size = stream_info.cbSize.max(8192);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let track_config = AudioTrackConfig::new_aac(track_id, track_name, sample_rate, 2);

        Ok(Self {
            track_id,
            track_config,
            transform,
            mft_provides_samples,
            output_buf_size,
            sample_rate,
            pcm_accum: Vec::with_capacity(4096),
            base_pts_us: None,
            samples_encoded: 0,
        })
    }

    fn feed_pcm_chunk(
        &mut self,
        i16_interleaved: &[i16],
        pts_us: i64,
    ) -> AudioResult<Vec<EncodedPacket>> {
        let frames = i16_interleaved.len() / 2;
        if frames == 0 {
            return Ok(Vec::new());
        }
        let byte_len = i16_interleaved.len() * 2;
        let buf = unsafe {
            MFCreateMemoryBuffer(byte_len as u32).map_err(mf_err("MFCreateMemoryBuffer"))?
        };
        unsafe {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(mf_err("Lock"))?;
            let dst = std::slice::from_raw_parts_mut(ptr, byte_len);
            for (i, &s) in i16_interleaved.iter().enumerate() {
                let le = s.to_le_bytes();
                dst[i * 2] = le[0];
                dst[i * 2 + 1] = le[1];
            }
            buf.Unlock().map_err(mf_err("Unlock"))?;
            buf.SetCurrentLength(byte_len as u32)
                .map_err(mf_err("SetCurrentLength"))?;
        }

        let dur_hns = ((frames as i64) * 10_000_000 + i64::from(self.sample_rate) / 2)
            / i64::from(self.sample_rate);
        let sample = unsafe { MFCreateSample().map_err(mf_err("MFCreateSample"))? };
        unsafe {
            sample.AddBuffer(&buf).map_err(mf_err("AddBuffer"))?;
            sample
                .SetSampleTime(pts_us.saturating_mul(10))
                .map_err(mf_err("SetSampleTime"))?;
            sample
                .SetSampleDuration(dur_hns)
                .map_err(mf_err("SetSampleDuration"))?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(mf_err("AAC ProcessInput"))?;
        }

        self.drain_available_output()
    }

    fn drain_available_output(&self) -> AudioResult<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        let default_dur_us = ((1024u64 * 1_000_000 + u64::from(self.sample_rate) / 2)
            / u64::from(self.sample_rate)) as u32;

        loop {
            let prealloc = if self.mft_provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample().map_err(mf_err("MFCreateSample(out)"))? };
                let b = unsafe {
                    MFCreateMemoryBuffer(self.output_buf_size)
                        .map_err(mf_err("MFCreateMemoryBuffer(out)"))?
                };
                unsafe {
                    s.AddBuffer(&b).map_err(mf_err("AddBuffer(out)"))?;
                }
                Some(s)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(prealloc),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;

            let res = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };
            let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
            let _events_opt = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

            if let Err(err) = res {
                if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    break;
                }
                return Err(AudioError::InitFailed(format!(
                    "AAC ProcessOutput failed: {err}"
                )));
            }

            let Some(sample) = sample_opt else {
                break;
            };
            let media_buf = unsafe {
                sample
                    .ConvertToContiguousBuffer()
                    .map_err(mf_err("ConvertToContiguousBuffer"))?
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len: u32 = 0;
            unsafe {
                media_buf
                    .Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(mf_err("Lock(out)"))?;
            }
            let payload = if !ptr.is_null() && cur_len > 0 {
                unsafe { std::slice::from_raw_parts(ptr, cur_len as usize).to_vec() }
            } else {
                Vec::new()
            };
            unsafe {
                let _ = media_buf.Unlock();
            }

            if !payload.is_empty() {
                let pts_us = unsafe { sample.GetSampleTime().unwrap_or(0) } / 10;
                let dur_hns = unsafe { sample.GetSampleDuration().unwrap_or(0) };
                let dur_us = if dur_hns > 0 {
                    (dur_hns / 10).max(1) as u32
                } else {
                    default_dur_us
                };
                out.push(EncodedPacket {
                    track_id: self.track_id,
                    media: MediaKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: dur_us,
                    is_keyframe: true,
                    format: BitstreamFormat::Raw,
                    data: Bytes::from(payload),
                });
            }
        }

        Ok(out)
    }
}

impl AudioEncoder for WinMfAacEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        self.track_config.clone()
    }

    fn encode_stereo_f32(
        &mut self,
        interleaved_stereo: &[f32],
        pts_us: i64,
    ) -> AudioResult<Vec<EncodedPacket>> {
        let sr = i64::from(self.sample_rate);
        // Track exact cumulative sample count so 1024/48000 never accumulates rounding drift,
        // while resynchronizing cleanly if WASAPI silence/reconnect introduces a >80 ms gap.
        let buffered_frames = (self.pcm_accum.len() / 2) as u64;
        match self.base_pts_us {
            None => {
                self.base_pts_us = Some(pts_us);
                self.samples_encoded = 0;
            }
            Some(base) => {
                let expected_us = base
                    + (((self.samples_encoded + buffered_frames) as i64 * 1_000_000 + sr / 2) / sr);
                if (pts_us - expected_us).abs() > 80_000 {
                    // Resync anchor accounting for any frames still queued in pcm_accum.
                    let buffered_us = ((buffered_frames as i64) * 1_000_000 + sr / 2) / sr;
                    self.base_pts_us = Some(pts_us - buffered_us);
                    self.samples_encoded = 0;
                }
            }
        }

        for &s in interleaved_stereo {
            let clamped = s.clamp(-1.0, 1.0);
            self.pcm_accum.push((clamped * 32767.0) as i16);
        }

        // Feed exact 1024-frame (2048 stereo i16 samples) AAC blocks cleanly.
        const BLOCK_SAMPLES: usize = 1024 * 2;
        let mut packets = Vec::new();

        while self.pcm_accum.len() >= BLOCK_SAMPLES {
            let chunk: Vec<i16> = self.pcm_accum.drain(..BLOCK_SAMPLES).collect();
            let base = self.base_pts_us.unwrap_or(pts_us);
            let block_pts = base + (((self.samples_encoded as i64) * 1_000_000 + sr / 2) / sr);
            self.samples_encoded = self.samples_encoded.saturating_add(1024);
            packets.extend(self.feed_pcm_chunk(&chunk, block_pts)?);
        }

        Ok(packets)
    }

    fn flush(&mut self) -> AudioResult<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        if !self.pcm_accum.is_empty() {
            let pad = (1024 * 2) - (self.pcm_accum.len() % (1024 * 2));
            if pad < 1024 * 2 {
                self.pcm_accum.resize(self.pcm_accum.len() + pad, 0);
            }
            let chunk = std::mem::take(&mut self.pcm_accum);
            let sr = i64::from(self.sample_rate);
            let pts = self
                .base_pts_us
                .map(|b| b + (((self.samples_encoded as i64) * 1_000_000 + sr / 2) / sr))
                .unwrap_or(0);
            self.samples_encoded = self
                .samples_encoded
                .saturating_add((chunk.len() / 2) as u64);
            packets.extend(self.feed_pcm_chunk(&chunk, pts)?);
        }
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        packets.extend(self.drain_available_output()?);
        Ok(packets)
    }
}

fn enum_aac_activates(
    out_info: &MFT_REGISTER_TYPE_INFO,
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
) -> AudioResult<Vec<IMFActivate>> {
    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            None,
            Some(out_info),
            &mut raw_ptr,
            &mut count,
        )
        .map_err(|e| AudioError::InitFailed(format!("MFTEnumEx(AAC) failed: {e}")))?;
    }
    let mut out = Vec::with_capacity(count as usize);
    if !raw_ptr.is_null() && count > 0 {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            for slot in slice {
                if let Some(a) = slot.take() {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(raw_ptr.cast()));
        }
    }
    Ok(out)
}

fn mf_err(ctx: &'static str) -> impl FnOnce(windows::core::Error) -> AudioError {
    move |e| AudioError::InitFailed(format!("{ctx}: {e}"))
}
