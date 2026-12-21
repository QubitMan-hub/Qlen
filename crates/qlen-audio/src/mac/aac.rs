use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use bytes::Bytes;
use qlen_core::{AudioTrackConfig, BitstreamFormat, EncodedPacket, MediaKind};

use crate::dsp::TARGET_SAMPLE_RATE;
use crate::{AudioEncoder, AudioError, AudioResult};

type OSStatus = i32;
type AudioConverterRef = *mut c_void;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_MPEG4_AAC: u32 = u32::from_be_bytes(*b"aac ");
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
const K_AUDIO_CONVERTER_ENCODE_BIT_RATE: u32 = u32::from_be_bytes(*b"brat");
const K_AUDIO_CONVERTER_COMPRESSION_MAGIC_COOKIE: u32 = u32::from_be_bytes(*b"cmgc");
const K_AUDIO_CONVERTER_MAX_OUTPUT_PACKET_SIZE: u32 = u32::from_be_bytes(*b"xops");
const AAC_FRAME_SAMPLES: usize = 1024;
const AAC_CHANNELS: usize = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList1 {
    number_buffers: u32,
    buffer: AudioBuffer,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioStreamPacketDescription {
    start_offset: i64,
    variable_frames_in_packet: u32,
    data_byte_size: u32,
}

type AudioConverterComplexInputDataProc = extern "C" fn(
    in_audio_converter: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList1,
    out_data_packet_description: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> OSStatus;

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioConverterNew(
        in_source_format: *const AudioStreamBasicDescription,
        in_destination_format: *const AudioStreamBasicDescription,
        out_audio_converter: *mut AudioConverterRef,
    ) -> OSStatus;
    fn AudioConverterDispose(in_audio_converter: AudioConverterRef) -> OSStatus;
    fn AudioConverterSetProperty(
        in_audio_converter: AudioConverterRef,
        in_property_id: u32,
        in_property_data_size: u32,
        in_property_data: *const c_void,
    ) -> OSStatus;
    fn AudioConverterGetPropertyInfo(
        in_audio_converter: AudioConverterRef,
        in_property_id: u32,
        out_size: *mut u32,
        out_writable: *mut u8,
    ) -> OSStatus;
    fn AudioConverterGetProperty(
        in_audio_converter: AudioConverterRef,
        in_property_id: u32,
        io_property_data_size: *mut u32,
        out_property_data: *mut c_void,
    ) -> OSStatus;
    fn AudioConverterFillComplexBuffer(
        in_audio_converter: AudioConverterRef,
        in_input_data_proc: AudioConverterComplexInputDataProc,
        in_input_data_proc_user_data: *mut c_void,
        io_output_data_packet_size: *mut u32,
        out_output_data: *mut AudioBufferList1,
        out_packet_description: *mut AudioStreamPacketDescription,
    ) -> OSStatus;
}

/// Custom non-zero status returned by `feed_pcm_frame` when temporarily out of buffered PCM
/// (Apple's documented pattern: returning `noErr` + 0 packets permanently marks EOF!).
const K_QLEN_NO_MORE_DATA: OSStatus = 0x716C_656E; // 'qlen'

struct InputFeedState<'a> {
    pcm: &'a [f32],
    consumed: bool,
    is_eof: bool,
}

extern "C" fn feed_pcm_frame(
    _conv: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList1,
    _out_desc: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> OSStatus {
    if io_number_data_packets.is_null() || io_data.is_null() || in_user_data.is_null() {
        return -50; // paramErr
    }
    let state = unsafe { &mut *(in_user_data as *mut InputFeedState<'_>) };
    if state.consumed || state.pcm.is_empty() {
        unsafe {
            *io_number_data_packets = 0;
            (*io_data).buffer.data_byte_size = 0;
            (*io_data).buffer.data = ptr::null_mut();
        }
        return if state.is_eof { 0 } else { K_QLEN_NO_MORE_DATA };
    }
    state.consumed = true;
    let frames = (state.pcm.len() / AAC_CHANNELS) as u32;
    let byte_len = std::mem::size_of_val(state.pcm) as u32;
    unsafe {
        *io_number_data_packets = frames;
        (*io_data).number_buffers = 1;
        (*io_data).buffer.number_channels = AAC_CHANNELS as u32;
        (*io_data).buffer.data_byte_size = byte_len;
        (*io_data).buffer.data = state.pcm.as_ptr() as *mut c_void;
    }
    0
}

/// Native macOS `AudioToolbox` AAC-LC encoder (`AudioConverterNew`) producing exact
/// 1024-sample raw AAC-LC frames at 48 kHz stereo with zero drift.
pub struct MacAudioToolboxAacEncoder {
    converter: AudioConverterRef,
    track_id: u8,
    track_config: AudioTrackConfig,
    max_packet_size: usize,
    pcm_pending: Vec<f32>,
    base_pts_us: Option<i64>,
    samples_encoded: u64,
}

// SAFETY: `MacAudioToolboxAacEncoder` is owned and driven strictly via `&mut self` on one thread.
unsafe impl Send for MacAudioToolboxAacEncoder {}

impl MacAudioToolboxAacEncoder {
    pub fn new(
        track_id: u8,
        track_name: &str,
        sample_rate: u32,
        bitrate_bps: u32,
    ) -> AudioResult<Self> {
        let rate = if sample_rate == 0 {
            TARGET_SAMPLE_RATE
        } else {
            sample_rate
        };
        let src_asbd = AudioStreamBasicDescription {
            sample_rate: f64::from(rate),
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            bytes_per_packet: (AAC_CHANNELS * size_of::<f32>()) as u32,
            frames_per_packet: 1,
            bytes_per_frame: (AAC_CHANNELS * size_of::<f32>()) as u32,
            channels_per_frame: AAC_CHANNELS as u32,
            bits_per_channel: 32,
            reserved: 0,
        };
        let dst_asbd = AudioStreamBasicDescription {
            sample_rate: f64::from(rate),
            format_id: K_AUDIO_FORMAT_MPEG4_AAC,
            format_flags: 0, // kMPEG4Object_AAC_LC
            bytes_per_packet: 0,
            frames_per_packet: AAC_FRAME_SAMPLES as u32,
            bytes_per_frame: 0,
            channels_per_frame: AAC_CHANNELS as u32,
            bits_per_channel: 0,
            reserved: 0,
        };

        let mut converter: AudioConverterRef = ptr::null_mut();
        let st = unsafe { AudioConverterNew(&src_asbd, &dst_asbd, &mut converter) };
        if st != 0 || converter.is_null() {
            return Err(AudioError::InitFailed(format!(
                "AudioConverterNew(AAC-LC {rate} Hz) failed ({st})"
            )));
        }

        let br = bitrate_bps.clamp(96_000, 320_000);
        unsafe {
            let _ = AudioConverterSetProperty(
                converter,
                K_AUDIO_CONVERTER_ENCODE_BIT_RATE,
                size_of::<u32>() as u32,
                (&br as *const u32).cast(),
            );
        }

        let mut max_pkt: u32 = 4096;
        let mut sz = size_of::<u32>() as u32;
        unsafe {
            let _ = AudioConverterGetProperty(
                converter,
                K_AUDIO_CONVERTER_MAX_OUTPUT_PACKET_SIZE,
                &mut sz,
                (&mut max_pkt as *mut u32).cast(),
            );
        }

        let mut track_config = AudioTrackConfig::new_aac(track_id, track_name, rate, 2);
        if let Some(asc) = extract_audio_specific_config(converter) {
            track_config.audio_specific_config = asc;
        }

        Ok(Self {
            converter,
            track_id,
            track_config,
            max_packet_size: (max_pkt as usize).max(2048),
            pcm_pending: Vec::with_capacity(AAC_FRAME_SAMPLES * AAC_CHANNELS * 4),
            base_pts_us: None,
            samples_encoded: 0,
        })
    }

    fn encode_one_frame(
        &mut self,
        frame_pcm: &[f32],
        is_eof: bool,
    ) -> AudioResult<Option<EncodedPacket>> {
        let mut out_buf = vec![0u8; self.max_packet_size];
        let mut out_list = AudioBufferList1 {
            number_buffers: 1,
            buffer: AudioBuffer {
                number_channels: AAC_CHANNELS as u32,
                data_byte_size: out_buf.len() as u32,
                data: out_buf.as_mut_ptr().cast(),
            },
        };
        let mut out_packets: u32 = 1;
        let mut pkt_desc = AudioStreamPacketDescription::default();
        let mut feed = InputFeedState {
            pcm: frame_pcm,
            consumed: false,
            is_eof,
        };

        let st = unsafe {
            AudioConverterFillComplexBuffer(
                self.converter,
                feed_pcm_frame,
                (&mut feed as *mut InputFeedState<'_>).cast(),
                &mut out_packets,
                &mut out_list,
                &mut pkt_desc,
            )
        };
        if st != 0 && st != K_QLEN_NO_MORE_DATA && out_packets == 0 {
            return Err(AudioError::InitFailed(format!(
                "AudioConverterFillComplexBuffer(AAC-LC) failed ({st})"
            )));
        }

        if out_packets == 0 || out_list.buffer.data_byte_size == 0 {
            return Ok(None);
        }

        let start = pkt_desc.start_offset.max(0) as usize;
        let size = if pkt_desc.data_byte_size > 0 {
            pkt_desc.data_byte_size as usize
        } else {
            out_list.buffer.data_byte_size as usize
        };
        let end = (start + size).min(out_buf.len());
        if end <= start {
            return Ok(None);
        }

        let sample_rate = u64::from(self.track_config.sample_rate.max(1));
        let base = self.base_pts_us.unwrap_or(0);
        let pts_us = base + ((self.samples_encoded * 1_000_000) / sample_rate) as i64;
        let next_pts_us = base
            + (((self.samples_encoded + AAC_FRAME_SAMPLES as u64) * 1_000_000) / sample_rate)
                as i64;
        let dur_us = (next_pts_us - pts_us).max(1) as u32;
        self.samples_encoded += AAC_FRAME_SAMPLES as u64;

        Ok(Some(EncodedPacket {
            track_id: self.track_id,
            media: MediaKind::Audio,
            pts_us,
            dts_us: pts_us,
            duration_us: dur_us,
            is_keyframe: true,
            format: BitstreamFormat::Raw,
            data: Bytes::copy_from_slice(&out_buf[start..end]),
        }))
    }
}

impl AudioEncoder for MacAudioToolboxAacEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        self.track_config.clone()
    }

    fn encode_stereo_f32(
        &mut self,
        interleaved_stereo: &[f32],
        pts_us: i64,
    ) -> AudioResult<Vec<EncodedPacket>> {
        if interleaved_stereo.is_empty() {
            return Ok(Vec::new());
        }
        let sample_rate = i64::from(self.track_config.sample_rate.max(1));
        match self.base_pts_us {
            None => {
                self.base_pts_us = Some(pts_us);
                self.samples_encoded = 0;
            }
            Some(base) => {
                let pending_frames = (self.pcm_pending.len() / AAC_CHANNELS) as i64;
                let expected_pts = base
                    + (((self.samples_encoded as i64 + pending_frames) * 1_000_000) / sample_rate);
                if (pts_us - expected_pts).abs() > 80_000 {
                    // Resync cleanly on large discontinuity (>80 ms) while preserving exact 1024-sample cadence.
                    self.base_pts_us = Some(pts_us - ((pending_frames * 1_000_000) / sample_rate));
                    self.samples_encoded = 0;
                }
            }
        }

        self.pcm_pending.extend_from_slice(interleaved_stereo);
        let chunk_samples = AAC_FRAME_SAMPLES * AAC_CHANNELS;
        let mut out = Vec::new();
        while self.pcm_pending.len() >= chunk_samples {
            let frame: Vec<f32> = self.pcm_pending.drain(..chunk_samples).collect();
            if let Some(pkt) = self.encode_one_frame(&frame, false)? {
                out.push(pkt);
            }
        }
        Ok(out)
    }

    fn flush(&mut self) -> AudioResult<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        let chunk_samples = AAC_FRAME_SAMPLES * AAC_CHANNELS;
        if !self.pcm_pending.is_empty() {
            let mut pad = std::mem::take(&mut self.pcm_pending);
            pad.resize(chunk_samples, 0.0);
            if let Some(pkt) = self.encode_one_frame(&pad, false)? {
                out.push(pkt);
            }
        }
        for _ in 0..4 {
            match self.encode_one_frame(&[], true)? {
                Some(pkt) => out.push(pkt),
                None => break,
            }
        }
        Ok(out)
    }
}

impl Drop for MacAudioToolboxAacEncoder {
    fn drop(&mut self) {
        if !self.converter.is_null() {
            unsafe {
                let _ = AudioConverterDispose(self.converter);
            }
            self.converter = ptr::null_mut();
        }
    }
}

/// Extracts the MPEG-4 `AudioSpecificConfig` bytes (tag `0x05`) from AudioToolbox's ESDS magic cookie.
fn extract_audio_specific_config(converter: AudioConverterRef) -> Option<Vec<u8>> {
    let mut cookie_size: u32 = 0;
    let mut writable: u8 = 0;
    let st = unsafe {
        AudioConverterGetPropertyInfo(
            converter,
            K_AUDIO_CONVERTER_COMPRESSION_MAGIC_COOKIE,
            &mut cookie_size,
            &mut writable,
        )
    };
    if st != 0 || cookie_size == 0 || cookie_size > 4096 {
        return None;
    }
    let mut cookie = vec![0u8; cookie_size as usize];
    let st2 = unsafe {
        AudioConverterGetProperty(
            converter,
            K_AUDIO_CONVERTER_COMPRESSION_MAGIC_COOKIE,
            &mut cookie_size,
            cookie.as_mut_ptr().cast(),
        )
    };
    if st2 != 0 {
        return None;
    }
    cookie.truncate(cookie_size as usize);
    parse_asc_from_esds_cookie(&cookie)
}

fn parse_asc_from_esds_cookie(data: &[u8]) -> Option<Vec<u8>> {
    // Walk MPEG-4 ES_Descriptor (0x03) -> DecoderConfigDescriptor (0x04) -> DecoderSpecificInfo (0x05).
    let mut i = 0usize;
    while i + 2 < data.len() {
        let tag = data[i];
        i += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            if i >= data.len() {
                return None;
            }
            let b = data[i];
            i += 1;
            len = (len << 7) | usize::from(b & 0x7F);
            if (b & 0x80) == 0 {
                break;
            }
        }
        match tag {
            0x03 => {
                // ES_Descriptor header: ES_ID (2) + flags (1)
                if i + 3 > data.len() {
                    return None;
                }
                let flags = data[i + 2];
                i += 3;
                if (flags & 0x80) != 0 {
                    i += 2;
                }
                if (flags & 0x40) != 0 && i < data.len() {
                    let url_len = usize::from(data[i]);
                    i += 1 + url_len;
                }
                if (flags & 0x20) != 0 {
                    i += 2;
                }
            }
            0x04 => {
                // DecoderConfigDescriptor fixed 13-byte header before DecoderSpecificInfo.
                i = i.saturating_add(13);
            }
            0x05 => {
                if len >= 2 && i + len <= data.len() {
                    return Some(data[i..i + len].to_vec());
                }
                return None;
            }
            _ => {
                i = i.saturating_add(len);
            }
        }
    }
    None
}
