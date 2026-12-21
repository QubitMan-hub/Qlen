use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::ptr;

use bytes::Bytes;
use libloading::Library;
use qlen_core::{AudioTrackConfig, BitstreamFormat, EncodedPacket, MediaKind};

use crate::dsp::TARGET_SAMPLE_RATE;
use crate::{AudioEncoder, AudioError, AudioResult};

const AAC_FRAME_SAMPLES: usize = 1024;
const AAC_CHANNELS: usize = 2;

// FDK-AAC ABI constants (libfdk-aac.so.2)
const AACENC_AOT: c_uint = 0x0100;
const AACENC_BITRATE: c_uint = 0x0101;
const AACENC_SAMPLERATE: c_uint = 0x0103;
const AACENC_CHANNELMODE: c_uint = 0x0106;
const AACENC_TRANSMUX: c_uint = 0x010B;
const AOT_AAC_LC: c_uint = 2;
const MODE_2_STEREO: c_uint = 2;
const TT_MP4_RAW: c_uint = 0;
const IN_AUDIO_DATA: c_int = 0;
const OUT_BITSTREAM_DATA: c_int = 3;

#[repr(C)]
struct FdkBufDesc {
    num_bufs: c_int,
    bufs: *mut *mut c_void,
    buffer_identifiers: *mut c_int,
    buf_sizes: *mut c_int,
    buf_el_sizes: *mut c_int,
}

#[repr(C)]
#[derive(Default)]
struct FdkInArgs {
    num_in_samples: c_int,
    num_anc_bytes: c_int,
}

#[repr(C)]
#[derive(Default)]
struct FdkOutArgs {
    num_out_bytes: c_int,
    num_in_samples: c_int,
    num_anc_bytes: c_int,
    bit_res_state: c_int,
}

#[repr(C)]
struct FdkInfoStruct {
    max_out_buf_bytes: c_uint,
    max_anc_bytes: c_uint,
    in_buf_fill_level: c_uint,
    input_channels: c_uint,
    frame_length: c_uint,
    n_delay: c_uint,
    n_delay_core: c_uint,
    conf_buf: [u8; 64],
    conf_size: c_uint,
}

type FnAacEncOpen = unsafe extern "C" fn(*mut *mut c_void, c_uint, c_uint) -> c_int;
type FnAacEncClose = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnAacEncoderSetParam = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type FnAacEncEncode = unsafe extern "C" fn(
    *mut c_void,
    *const FdkBufDesc,
    *const FdkBufDesc,
    *const FdkInArgs,
    *mut FdkOutArgs,
) -> c_int;
type FnAacEncInfo = unsafe extern "C" fn(*mut c_void, *mut FdkInfoStruct) -> c_int;

struct FdkBackend {
    _lib: Library,
    handle: *mut c_void,
    close_fn: FnAacEncClose,
    encode_fn: FnAacEncEncode,
    max_out_bytes: usize,
}

impl FdkBackend {
    fn try_open(sample_rate: u32, bitrate_bps: u32) -> Option<(Self, Vec<u8>)> {
        let lib = unsafe {
            Library::new("libfdk-aac.so.2")
                .or_else(|_| Library::new("libfdk-aac.so"))
                .ok()?
        };
        unsafe {
            let open_fn: FnAacEncOpen = *lib.get(b"aacEncOpen\0").ok()?;
            let close_fn: FnAacEncClose = *lib.get(b"aacEncClose\0").ok()?;
            let set_param: FnAacEncoderSetParam = *lib.get(b"aacEncoder_SetParam\0").ok()?;
            let encode_fn: FnAacEncEncode = *lib.get(b"aacEncEncode\0").ok()?;
            let info_fn: FnAacEncInfo = *lib.get(b"aacEncInfo\0").ok()?;

            let mut handle: *mut c_void = ptr::null_mut();
            if open_fn(&mut handle, 0, 2) != 0 || handle.is_null() {
                return None;
            }
            let ok = set_param(handle, AACENC_AOT, AOT_AAC_LC) == 0
                && set_param(handle, AACENC_SAMPLERATE, sample_rate) == 0
                && set_param(handle, AACENC_CHANNELMODE, MODE_2_STEREO) == 0
                && set_param(handle, AACENC_BITRATE, bitrate_bps.clamp(96_000, 320_000)) == 0
                && set_param(handle, AACENC_TRANSMUX, TT_MP4_RAW) == 0
                && encode_fn(
                    handle,
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null_mut(),
                ) == 0;
            if !ok {
                let _ = close_fn(&mut handle);
                return None;
            }
            let mut info: FdkInfoStruct = std::mem::zeroed();
            let asc = if info_fn(handle, &mut info) == 0 && info.conf_size >= 2 {
                info.conf_buf[..(info.conf_size as usize).min(64)].to_vec()
            } else {
                Vec::new()
            };
            let max_out = (info.max_out_buf_bytes as usize).max(4096);
            Some((
                Self {
                    _lib: lib,
                    handle,
                    close_fn,
                    encode_fn,
                    max_out_bytes: max_out,
                },
                asc,
            ))
        }
    }

    fn encode_1024(&mut self, stereo_f32: &[f32]) -> Option<Vec<u8>> {
        let mut pcm_i16: Vec<i16> = stereo_f32
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
            .collect();
        let mut out_buf = vec![0u8; self.max_out_bytes];

        let mut in_ptr = pcm_i16.as_mut_ptr().cast::<c_void>();
        let mut in_id = IN_AUDIO_DATA;
        let mut in_sz = (pcm_i16.len() * 2) as c_int;
        let mut in_el = 2 as c_int;
        let in_desc = FdkBufDesc {
            num_bufs: 1,
            bufs: &mut in_ptr,
            buffer_identifiers: &mut in_id,
            buf_sizes: &mut in_sz,
            buf_el_sizes: &mut in_el,
        };

        let mut out_ptr = out_buf.as_mut_ptr().cast::<c_void>();
        let mut out_id = OUT_BITSTREAM_DATA;
        let mut out_sz = out_buf.len() as c_int;
        let mut out_el = 1 as c_int;
        let out_desc = FdkBufDesc {
            num_bufs: 1,
            bufs: &mut out_ptr,
            buffer_identifiers: &mut out_id,
            buf_sizes: &mut out_sz,
            buf_el_sizes: &mut out_el,
        };

        let in_args = FdkInArgs {
            num_in_samples: pcm_i16.len() as c_int,
            num_anc_bytes: 0,
        };
        let mut out_args = FdkOutArgs::default();
        let rc =
            unsafe { (self.encode_fn)(self.handle, &in_desc, &out_desc, &in_args, &mut out_args) };
        if rc == 0 && out_args.num_out_bytes > 0 {
            out_buf.truncate((out_args.num_out_bytes as usize).min(out_buf.len()));
            Some(out_buf)
        } else {
            None
        }
    }
}

impl Drop for FdkBackend {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = (self.close_fn)(&mut self.handle);
            }
        }
    }
}

// Fallback runtime-loaded libavcodec native AAC-LC encoder (`aac` built into every Linux FFmpeg)
const AV_SAMPLE_FMT_FLTP: c_int = 8;
const AV_CH_LAYOUT_STEREO: u64 = 0x0000_0003;

type FnAvUtilVersion = unsafe extern "C" fn() -> c_uint;
type FnAvChannelLayoutDefault = unsafe extern "C" fn(*mut AvChannelLayout, c_int);
type FnAvFindEncoderByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnAvAllocCtx = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FnAvFreeCtx = unsafe extern "C" fn(*mut *mut c_void);
type FnAvOpen2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type FnAvSendFrame = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type FnAvReceivePacket = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnAvPktAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvPktFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvPktUnref = unsafe extern "C" fn(*mut c_void);
type FnAvFrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvFrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvFrameGetBuf = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnAvFrameMakeWritable = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnAvOptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type FnAvOptSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int;

#[repr(C)]
struct AvChannelLayout {
    order: c_int,
    nb_channels: c_int,
    u_mask: u64,
    opaque: *mut c_void,
}

#[repr(C)]
struct AvAudioFramePrefix {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

/// Verified FFmpeg 5.1 / 6.0 (`libavutil` 57..=58) `AVFrame` layout up to `ch_layout`.
#[repr(C)]
struct AvFrameLayout58 {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    key_frame: c_int,
    pict_type: c_int,
    sample_aspect_ratio: [c_int; 2],
    pts: i64,
    pkt_dts: i64,
    time_base: [c_int; 2],
    coded_picture_number: c_int,
    display_picture_number: c_int,
    quality: c_int,
    opaque: *mut c_void,
    repeat_pict: c_int,
    interlaced_frame: c_int,
    top_field_first: c_int,
    palette_has_changed: c_int,
    reordered_opaque: i64,
    sample_rate: c_int,
    channel_layout: u64,
    buf: [*mut c_void; 8],
    extended_buf: *mut *mut c_void,
    nb_extended_buf: c_int,
    side_data: *mut *mut c_void,
    nb_side_data: c_int,
    flags: c_int,
    color_range: c_int,
    color_primaries: c_int,
    color_trc: c_int,
    colorspace: c_int,
    chroma_location: c_int,
    best_effort_timestamp: i64,
    pkt_pos: i64,
    pkt_duration: i64,
    metadata: *mut c_void,
    decode_error_flags: c_int,
    channels: c_int,
    pkt_size: c_int,
    hw_frames_ctx: *mut c_void,
    opaque_ref: *mut c_void,
    crop_top: usize,
    crop_bottom: usize,
    crop_left: usize,
    crop_right: usize,
    private_ref: *mut c_void,
    ch_layout: AvChannelLayout,
}

/// Verified FFmpeg 7.0 (`libavutil` 59) `AVFrame` layout up to `ch_layout`.
#[repr(C)]
struct AvFrameLayout59 {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    key_frame: c_int,
    pict_type: c_int,
    sample_aspect_ratio: [c_int; 2],
    pts: i64,
    pkt_dts: i64,
    time_base: [c_int; 2],
    quality: c_int,
    opaque: *mut c_void,
    repeat_pict: c_int,
    interlaced_frame: c_int,
    top_field_first: c_int,
    palette_has_changed: c_int,
    sample_rate: c_int,
    buf: [*mut c_void; 8],
    extended_buf: *mut *mut c_void,
    nb_extended_buf: c_int,
    side_data: *mut *mut c_void,
    nb_side_data: c_int,
    flags: c_int,
    color_range: c_int,
    color_primaries: c_int,
    color_trc: c_int,
    colorspace: c_int,
    chroma_location: c_int,
    best_effort_timestamp: i64,
    pkt_pos: i64,
    metadata: *mut c_void,
    decode_error_flags: c_int,
    pkt_size: c_int,
    hw_frames_ctx: *mut c_void,
    opaque_ref: *mut c_void,
    crop_top: usize,
    crop_bottom: usize,
    crop_left: usize,
    crop_right: usize,
    private_ref: *mut c_void,
    ch_layout: AvChannelLayout,
}

#[repr(C)]
struct AvAudioPacketPrefix {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
}

struct AvAacBackend {
    _avcodec: Library,
    _avutil: Library,
    ctx: *mut c_void,
    frame: *mut c_void,
    pkt: *mut c_void,
    free_ctx: FnAvFreeCtx,
    send_frame: FnAvSendFrame,
    receive_packet: FnAvReceivePacket,
    pkt_free: FnAvPktFree,
    pkt_unref: FnAvPktUnref,
    frame_free: FnAvFrameFree,
    frame_make_writable: FnAvFrameMakeWritable,
}

impl AvAacBackend {
    fn try_open(sample_rate: u32, bitrate_bps: u32) -> Option<Self> {
        let avcodec = unsafe {
            Library::new("libavcodec.so.61")
                .or_else(|_| Library::new("libavcodec.so.60"))
                .or_else(|_| Library::new("libavcodec.so.59"))
                .or_else(|_| Library::new("libavcodec.so.58"))
                .or_else(|_| Library::new("libavcodec.so"))
                .ok()?
        };
        let avutil = unsafe {
            Library::new("libavutil.so.59")
                .or_else(|_| Library::new("libavutil.so.58"))
                .or_else(|_| Library::new("libavutil.so.57"))
                .or_else(|_| Library::new("libavutil.so.56"))
                .or_else(|_| Library::new("libavutil.so"))
                .ok()?
        };
        unsafe {
            let find: FnAvFindEncoderByName =
                *avcodec.get(b"avcodec_find_encoder_by_name\0").ok()?;
            let alloc_ctx: FnAvAllocCtx = *avcodec.get(b"avcodec_alloc_context3\0").ok()?;
            let free_ctx: FnAvFreeCtx = *avcodec.get(b"avcodec_free_context\0").ok()?;
            let open2: FnAvOpen2 = *avcodec.get(b"avcodec_open2\0").ok()?;
            let send_frame: FnAvSendFrame = *avcodec.get(b"avcodec_send_frame\0").ok()?;
            let receive_packet: FnAvReceivePacket =
                *avcodec.get(b"avcodec_receive_packet\0").ok()?;
            let pkt_alloc: FnAvPktAlloc = *avcodec.get(b"av_packet_alloc\0").ok()?;
            let pkt_free: FnAvPktFree = *avcodec.get(b"av_packet_free\0").ok()?;
            let pkt_unref: FnAvPktUnref = *avcodec.get(b"av_packet_unref\0").ok()?;
            let frame_alloc: FnAvFrameAlloc = *avutil.get(b"av_frame_alloc\0").ok()?;
            let frame_free: FnAvFrameFree = *avutil.get(b"av_frame_free\0").ok()?;
            let frame_get_buf: FnAvFrameGetBuf = *avutil.get(b"av_frame_get_buffer\0").ok()?;
            let frame_make_writable: FnAvFrameMakeWritable =
                *avutil.get(b"av_frame_make_writable\0").ok()?;
            let opt_set: FnAvOptSet = *avutil.get(b"av_opt_set\0").ok()?;
            let opt_set_int: FnAvOptSetInt = *avutil.get(b"av_opt_set_int\0").ok()?;
            let avutil_ver: FnAvUtilVersion = *avutil.get(b"avutil_version\0").ok()?;
            let ch_layout_default: Option<FnAvChannelLayoutDefault> = avutil
                .get::<FnAvChannelLayoutDefault>(b"av_channel_layout_default\0")
                .ok()
                .map(|s| *s);
            let avutil_major = avutil_ver() >> 16;

            let cname = CString::new("aac").ok()?;
            let codec = find(cname.as_ptr());
            if codec.is_null() {
                return None;
            }
            let ctx = alloc_ctx(codec);
            if ctx.is_null() {
                return None;
            }
            let set_i = |k: &str, v: i64| {
                if let Ok(ck) = CString::new(k) {
                    let _ = opt_set_int(ctx, ck.as_ptr(), v, 1);
                }
            };
            let set_s = |k: &str, v: &str| {
                if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
                    let _ = opt_set(ctx, ck.as_ptr(), cv.as_ptr(), 1);
                }
            };
            set_i("b", i64::from(bitrate_bps.clamp(96_000, 320_000)));
            set_i("ar", i64::from(sample_rate));
            set_s("ch_layout", "stereo");
            set_s("sample_fmt", "fltp");
            set_s("time_base", &format!("1/{sample_rate}"));

            if open2(ctx, codec, ptr::null_mut()) < 0 {
                let mut c = ctx;
                free_ctx(&mut c);
                return None;
            }

            let frame = frame_alloc();
            let pkt = pkt_alloc();
            if frame.is_null() || pkt.is_null() {
                let mut c = ctx;
                free_ctx(&mut c);
                return None;
            }
            // NEVER call av_opt_set on AVFrame* (AVFrame has no AVClass* and would SIGSEGV!).
            // Populate sample_rate and stereo ch_layout directly per verified libavutil major ABI.
            if avutil_major >= 59 {
                let fp = &mut *(frame.cast::<AvFrameLayout59>());
                fp.nb_samples = AAC_FRAME_SAMPLES as c_int;
                fp.format = AV_SAMPLE_FMT_FLTP;
                fp.sample_rate = sample_rate as c_int;
                if let Some(set_def) = ch_layout_default {
                    set_def(&mut fp.ch_layout, 2);
                } else {
                    fp.ch_layout.order = 1; // AV_CHANNEL_ORDER_NATIVE
                    fp.ch_layout.nb_channels = 2;
                    fp.ch_layout.u_mask = AV_CH_LAYOUT_STEREO;
                }
            } else {
                let fp = &mut *(frame.cast::<AvFrameLayout58>());
                fp.nb_samples = AAC_FRAME_SAMPLES as c_int;
                fp.format = AV_SAMPLE_FMT_FLTP;
                fp.sample_rate = sample_rate as c_int;
                fp.channel_layout = AV_CH_LAYOUT_STEREO;
                fp.channels = 2;
                if let Some(set_def) = ch_layout_default {
                    set_def(&mut fp.ch_layout, 2);
                }
            }
            if frame_get_buf(frame, 0) < 0 {
                let mut f = frame;
                let mut p = pkt;
                let mut c = ctx;
                frame_free(&mut f);
                pkt_free(&mut p);
                free_ctx(&mut c);
                return None;
            }

            Some(Self {
                _avcodec: avcodec,
                _avutil: avutil,
                ctx,
                frame,
                pkt,
                free_ctx,
                send_frame,
                receive_packet,
                pkt_free,
                pkt_unref,
                frame_free,
                frame_make_writable,
            })
        }
    }

    fn encode_1024(&mut self, stereo_f32: &[f32]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        unsafe {
            let _ = (self.frame_make_writable)(self.frame);
            let fp = &*(self.frame.cast::<AvAudioFramePrefix>());
            if !fp.data[0].is_null() && !fp.data[1].is_null() {
                let left =
                    std::slice::from_raw_parts_mut(fp.data[0].cast::<f32>(), AAC_FRAME_SAMPLES);
                let right =
                    std::slice::from_raw_parts_mut(fp.data[1].cast::<f32>(), AAC_FRAME_SAMPLES);
                for i in 0..AAC_FRAME_SAMPLES {
                    left[i] = stereo_f32[i * 2];
                    right[i] = stereo_f32[i * 2 + 1];
                }
            }
            if (self.send_frame)(self.ctx, self.frame) >= 0 {
                while (self.receive_packet)(self.ctx, self.pkt) >= 0 {
                    let pp = &*(self.pkt.cast::<AvAudioPacketPrefix>());
                    if !pp.data.is_null() && pp.size > 0 {
                        out.push(std::slice::from_raw_parts(pp.data, pp.size as usize).to_vec());
                    }
                    (self.pkt_unref)(self.pkt);
                }
            }
        }
        out
    }
}

impl Drop for AvAacBackend {
    fn drop(&mut self) {
        unsafe {
            if !self.pkt.is_null() {
                (self.pkt_free)(&mut self.pkt);
            }
            if !self.frame.is_null() {
                (self.frame_free)(&mut self.frame);
            }
            if !self.ctx.is_null() {
                (self.free_ctx)(&mut self.ctx);
            }
        }
    }
}

enum LinuxAacImpl {
    Fdk(FdkBackend),
    AvCodec(AvAacBackend),
}

/// Real Linux in-process 48 kHz stereo AAC-LC encoder (`libfdk-aac.so.2` with automatic
/// `libavcodec.so` fallback), emitting exact 1024-sample raw AAC-LC frames with zero drift.
pub struct LinuxAacEncoder {
    backend: LinuxAacImpl,
    track_id: u8,
    track_config: AudioTrackConfig,
    pcm_pending: Vec<f32>,
    base_pts_us: Option<i64>,
    samples_encoded: u64,
}

unsafe impl Send for LinuxAacEncoder {}

impl LinuxAacEncoder {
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
        let mut track_config = AudioTrackConfig::new_aac(track_id, track_name, rate, 2);

        let backend = if let Some((fdk, asc)) = FdkBackend::try_open(rate, bitrate_bps) {
            if !asc.is_empty() {
                track_config.audio_specific_config = asc;
            }
            LinuxAacImpl::Fdk(fdk)
        } else if let Some(av) = AvAacBackend::try_open(rate, bitrate_bps) {
            LinuxAacImpl::AvCodec(av)
        } else {
            return Err(AudioError::InitFailed(
                "Neither libfdk-aac.so.2 nor libavcodec.so is installed for Linux in-process AAC-LC encoding".into(),
            ));
        };

        Ok(Self {
            backend,
            track_id,
            track_config,
            pcm_pending: Vec::with_capacity(AAC_FRAME_SAMPLES * AAC_CHANNELS * 4),
            base_pts_us: None,
            samples_encoded: 0,
        })
    }

    fn emit_raw_packets(&mut self, payloads: Vec<Vec<u8>>) -> Vec<EncodedPacket> {
        let sample_rate = u64::from(self.track_config.sample_rate.max(1));
        let base = self.base_pts_us.unwrap_or(0);
        let mut out = Vec::with_capacity(payloads.len());
        for data in payloads {
            let pts_us = base + ((self.samples_encoded * 1_000_000) / sample_rate) as i64;
            let next_pts_us = base
                + (((self.samples_encoded + AAC_FRAME_SAMPLES as u64) * 1_000_000) / sample_rate)
                    as i64;
            let dur_us = (next_pts_us - pts_us).max(1) as u32;
            self.samples_encoded += AAC_FRAME_SAMPLES as u64;
            out.push(EncodedPacket {
                track_id: self.track_id,
                media: MediaKind::Audio,
                pts_us,
                dts_us: pts_us,
                duration_us: dur_us,
                is_keyframe: true,
                format: BitstreamFormat::Raw,
                data: Bytes::from(data),
            });
        }
        out
    }
}

impl AudioEncoder for LinuxAacEncoder {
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
                let expected = base
                    + (((self.samples_encoded as i64 + pending_frames) * 1_000_000) / sample_rate);
                if (pts_us - expected).abs() > 80_000 {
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
            let payloads = match &mut self.backend {
                LinuxAacImpl::Fdk(fdk) => fdk.encode_1024(&frame).into_iter().collect(),
                LinuxAacImpl::AvCodec(av) => av.encode_1024(&frame),
            };
            out.extend(self.emit_raw_packets(payloads));
        }
        Ok(out)
    }

    fn flush(&mut self) -> AudioResult<Vec<EncodedPacket>> {
        let chunk_samples = AAC_FRAME_SAMPLES * AAC_CHANNELS;
        if self.pcm_pending.is_empty() {
            return Ok(Vec::new());
        }
        let mut pad = std::mem::take(&mut self.pcm_pending);
        pad.resize(chunk_samples, 0.0);
        let payloads = match &mut self.backend {
            LinuxAacImpl::Fdk(fdk) => fdk.encode_1024(&pad).into_iter().collect(),
            LinuxAacImpl::AvCodec(av) => av.encode_1024(&pad),
        };
        Ok(self.emit_raw_packets(payloads))
    }
}
