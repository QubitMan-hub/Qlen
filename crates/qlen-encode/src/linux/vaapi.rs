use std::ffi::{c_char, c_int, c_void, CString};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;

use bytes::Bytes;
use libloading::os::unix::{Library as UnixLibrary, RTLD_LAZY};
use libloading::Library;
use qlen_capture::CapturedFrame;
use qlen_core::{
    split_annex_b_nals, BitstreamFormat, EncodedPacket, MediaKind, VideoCodec, VideoTrackConfig,
};
use tracing::debug;

use super::nv12::{frame_to_nv12, Nv12Target};

use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

// Standard VA-API ABI constants (libva 2.x stable ABI)
const VA_STATUS_SUCCESS: c_int = 0;
const VA_PROFILE_H264_MAIN: c_int = 6;
const VA_PROFILE_H264_HIGH: c_int = 7;
const VA_PROFILE_HEVC_MAIN: c_int = 17;
const VA_PROFILE_AV1_PROFILE0: c_int = 32;
const VA_ENTRYPOINT_ENC_SLICE: c_int = 6;
const VA_ENTRYPOINT_ENC_SLICE_LP: c_int = 8;

type VADisplay = *mut c_void;

type FnVaGetDisplayDrm = unsafe extern "C" fn(fd: c_int) -> VADisplay;
type FnVaInitialize = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> c_int;
type FnVaTerminate = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaMaxNumProfiles = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaMaxNumEntrypoints = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaQueryConfigProfiles = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> c_int;
type FnVaQueryConfigEntrypoints =
    unsafe extern "C" fn(VADisplay, c_int, *mut c_int, *mut c_int) -> c_int;
struct LibVaApi {
    va_get_display_drm: FnVaGetDisplayDrm,
    va_initialize: FnVaInitialize,
    va_terminate: FnVaTerminate,
    va_max_num_profiles: FnVaMaxNumProfiles,
    va_max_num_entrypoints: FnVaMaxNumEntrypoints,
    va_query_config_profiles: FnVaQueryConfigProfiles,
    va_query_config_entrypoints: FnVaQueryConfigEntrypoints,
}

impl LibVaApi {
    fn load() -> Option<Self> {
        let libva = unsafe {
            Library::new("libva.so.2")
                .or_else(|_| Library::new("libva.so"))
                .ok()?
        };
        let libva_drm = unsafe {
            Library::new("libva-drm.so.2")
                .or_else(|_| Library::new("libva-drm.so"))
                .ok()?
        };
        unsafe {
            let api = Self {
                va_get_display_drm: *libva_drm.get(b"vaGetDisplayDRM\0").ok()?,
                va_initialize: *libva.get(b"vaInitialize\0").ok()?,
                va_terminate: *libva.get(b"vaTerminate\0").ok()?,
                va_max_num_profiles: *libva.get(b"vaMaxNumProfiles\0").ok()?,
                va_max_num_entrypoints: *libva.get(b"vaMaxNumEntrypoints\0").ok()?,
                va_query_config_profiles: *libva.get(b"vaQueryConfigProfiles\0").ok()?,
                va_query_config_entrypoints: *libva.get(b"vaQueryConfigEntrypoints\0").ok()?,
            };
            // Drivers leave clean-up code that runs when a thread ends. Unloading them before that
            // crashes the app, so every library here stays loaded.
            std::mem::forget((libva, libva_drm));
            Some(api)
        }
    }
}

#[derive(Debug, Clone)]
pub struct VaapiProbeMatch {
    pub render_node: String,
    pub vendor: String,
    pub capability: EncoderCapability,
}

/// Honestly probes every `/dev/dri/renderD*` node via `libva.so.2` + `libva-drm.so.2`, querying
/// real supported VA-API profiles and `VAEntrypointEncSlice` / `VAEntrypointEncSliceLP` encode
/// entrypoints (never guesses capabilities from device node existence).
pub fn probe_vaapi_matches() -> Vec<VaapiProbeMatch> {
    let Some(va) = LibVaApi::load() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("renderD").then_some(name)
        })
        .collect();
    nodes.sort();

    let mut out = Vec::new();
    for node in nodes {
        let dev_path = format!("/dev/dri/{node}");
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&dev_path) else {
            continue;
        };
        let dpy = unsafe { (va.va_get_display_drm)(file.as_raw_fd()) };
        if dpy.is_null() {
            continue;
        }
        let mut major: c_int = 0;
        let mut minor: c_int = 0;
        if unsafe { (va.va_initialize)(dpy, &mut major, &mut minor) } != VA_STATUS_SUCCESS {
            continue;
        }

        let vendor_hex = fs::read_to_string(format!("/sys/class/drm/{node}/device/vendor"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let vendor = match vendor_hex.as_str() {
            "0x8086" => "Intel",
            "0x1002" => "AMD",
            "0x10de" => "NVIDIA",
            _ => "Other",
        };

        let max_p = unsafe { (va.va_max_num_profiles)(dpy) }.max(0) as usize;
        let max_e = unsafe { (va.va_max_num_entrypoints)(dpy) }.max(0) as usize;
        if max_p > 0 && max_e > 0 {
            let mut profiles = vec![0 as c_int; max_p];
            let mut num_profiles: c_int = 0;
            if unsafe {
                (va.va_query_config_profiles)(dpy, profiles.as_mut_ptr(), &mut num_profiles)
            } == VA_STATUS_SUCCESS
            {
                profiles.truncate(num_profiles.max(0) as usize);
                let has_encode = |profile: c_int| -> bool {
                    if !profiles.contains(&profile) {
                        return false;
                    }
                    let mut eps = vec![0 as c_int; max_e];
                    let mut num_eps: c_int = 0;
                    if unsafe {
                        (va.va_query_config_entrypoints)(
                            dpy,
                            profile,
                            eps.as_mut_ptr(),
                            &mut num_eps,
                        )
                    } != VA_STATUS_SUCCESS
                    {
                        return false;
                    }
                    eps.truncate(num_eps.max(0) as usize);
                    eps.iter()
                        .any(|&e| e == VA_ENTRYPOINT_ENC_SLICE || e == VA_ENTRYPOINT_ENC_SLICE_LP)
                };

                if has_encode(VA_PROFILE_H264_HIGH) || has_encode(VA_PROFILE_H264_MAIN) {
                    out.push(VaapiProbeMatch {
                        render_node: dev_path.clone(),
                        vendor: vendor.to_string(),
                        capability: EncoderCapability {
                            codec: VideoCodec::H264,
                            display_name: format!("VA-API H.264 ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: false,
                            supports_hdr10: false,
                            max_width: 4096,
                            max_height: 2160,
                        },
                    });
                }

                if has_encode(VA_PROFILE_HEVC_MAIN) {
                    out.push(VaapiProbeMatch {
                        render_node: dev_path.clone(),
                        vendor: vendor.to_string(),
                        capability: EncoderCapability {
                            codec: VideoCodec::Hevc,
                            display_name: format!("VA-API HEVC ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: false,
                            supports_hdr10: false,
                            max_width: 4096,
                            max_height: 2160,
                        },
                    });
                }

                if has_encode(VA_PROFILE_AV1_PROFILE0) {
                    out.push(VaapiProbeMatch {
                        render_node: dev_path.clone(),
                        vendor: vendor.to_string(),
                        capability: EncoderCapability {
                            codec: VideoCodec::Av1,
                            display_name: format!("VA-API AV1 ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: false,
                            supports_hdr10: false,
                            max_width: 4096,
                            max_height: 2160,
                        },
                    });
                }
            }
        }

        unsafe {
            keep_libraries_loaded();
            let _ = (va.va_terminate)(dpy);
        }
    }

    out
}

pub fn probe_vaapi_encoders() -> Vec<EncoderCapability> {
    probe_vaapi_matches()
        .into_iter()
        .map(|m| m.capability)
        .collect()
}

// Runtime-loaded libavcodec/libavutil VA-API hardware encoder FFI (zero build-time FFmpeg headers).
const AV_HWDEVICE_TYPE_VAAPI: c_int = 3;
const AV_PIX_FMT_NV12: c_int = 23;
const AV_PIX_FMT_VAAPI: c_int = 44;
const AV_PICTURE_TYPE_I: c_int = 1;
const AV_PKT_FLAG_KEY: c_int = 0x0001;
const AVERROR_EAGAIN: c_int = -11;
const AVERROR_EOF: c_int = -541_478_725;

type FnAvcodecFindEncoderByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnAvcodecAllocContext3 = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FnAvcodecFreeContext = unsafe extern "C" fn(*mut *mut c_void);
type FnAvcodecOpen2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type FnAvcodecSendFrame = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type FnAvcodecReceivePacket = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnAvPacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvPacketFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvPacketUnref = unsafe extern "C" fn(*mut c_void);
type FnAvFrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvFrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvFrameUnref = unsafe extern "C" fn(*mut c_void);
type FnAvFrameGetBuffer = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnAvFrameMakeWritable = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnAvHwdeviceCtxCreate =
    unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int;
type FnAvHwframeCtxAlloc = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnAvHwframeCtxInit = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnAvHwframeGetBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
type FnAvHwframeTransferData = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int;
type FnAvBufferRef = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnAvBufferUnref = unsafe extern "C" fn(*mut *mut c_void);
type FnAvOptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type FnAvOptSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int;
type FnAvOptFind = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    c_int,
    c_int,
) -> *const AvOptionPrefix;

#[repr(C)]
struct AvOptionPrefix {
    name: *const c_char,
    help: *const c_char,
    offset: c_int,
}

struct AvVaapiApi {
    avcodec_major: u32,
    find_encoder_by_name: FnAvcodecFindEncoderByName,
    alloc_context3: FnAvcodecAllocContext3,
    free_context: FnAvcodecFreeContext,
    open2: FnAvcodecOpen2,
    send_frame: FnAvcodecSendFrame,
    receive_packet: FnAvcodecReceivePacket,
    packet_alloc: FnAvPacketAlloc,
    packet_free: FnAvPacketFree,
    packet_unref: FnAvPacketUnref,
    frame_alloc: FnAvFrameAlloc,
    frame_free: FnAvFrameFree,
    frame_unref: FnAvFrameUnref,
    frame_get_buffer: FnAvFrameGetBuffer,
    frame_make_writable: FnAvFrameMakeWritable,
    hwdevice_ctx_create: FnAvHwdeviceCtxCreate,
    hwframe_ctx_alloc: FnAvHwframeCtxAlloc,
    hwframe_ctx_init: FnAvHwframeCtxInit,
    hwframe_get_buffer: FnAvHwframeGetBuffer,
    hwframe_transfer_data: FnAvHwframeTransferData,
    buffer_ref: FnAvBufferRef,
    buffer_unref: FnAvBufferUnref,
    opt_set: FnAvOptSet,
    opt_set_int: FnAvOptSetInt,
    opt_find: FnAvOptFind,
}

impl AvVaapiApi {
    fn load() -> EncodeResult<Self> {
        // libavcodec and the libavutil that belongs to it, from FFmpeg 8 down to 5.
        let (avcodec, avutil, avcodec_major) = (59..=62)
            .rev()
            .find_map(|major| unsafe {
                let avcodec = Library::new(format!("libavcodec.so.{major}")).ok()?;
                let avutil = Library::new(format!("libavutil.so.{}", major - 2)).ok()?;
                Some((avcodec, avutil, major))
            })
            .ok_or_else(|| {
                EncodeError::InitFailed("FFmpeg (libavcodec) is not installed".into())
            })?;
        unsafe {
            let api = Self {
                avcodec_major,
                find_encoder_by_name: *avcodec
                    .get(b"avcodec_find_encoder_by_name\0")
                    .map_err(av_sym_err)?,
                alloc_context3: *avcodec
                    .get(b"avcodec_alloc_context3\0")
                    .map_err(av_sym_err)?,
                free_context: *avcodec.get(b"avcodec_free_context\0").map_err(av_sym_err)?,
                open2: *avcodec.get(b"avcodec_open2\0").map_err(av_sym_err)?,
                send_frame: *avcodec.get(b"avcodec_send_frame\0").map_err(av_sym_err)?,
                receive_packet: *avcodec
                    .get(b"avcodec_receive_packet\0")
                    .map_err(av_sym_err)?,
                packet_alloc: *avcodec.get(b"av_packet_alloc\0").map_err(av_sym_err)?,
                packet_free: *avcodec.get(b"av_packet_free\0").map_err(av_sym_err)?,
                packet_unref: *avcodec.get(b"av_packet_unref\0").map_err(av_sym_err)?,
                frame_alloc: *avutil.get(b"av_frame_alloc\0").map_err(av_sym_err)?,
                frame_free: *avutil.get(b"av_frame_free\0").map_err(av_sym_err)?,
                frame_unref: *avutil.get(b"av_frame_unref\0").map_err(av_sym_err)?,
                frame_get_buffer: *avutil.get(b"av_frame_get_buffer\0").map_err(av_sym_err)?,
                frame_make_writable: *avutil
                    .get(b"av_frame_make_writable\0")
                    .map_err(av_sym_err)?,
                hwdevice_ctx_create: *avutil
                    .get(b"av_hwdevice_ctx_create\0")
                    .map_err(av_sym_err)?,
                hwframe_ctx_alloc: *avutil.get(b"av_hwframe_ctx_alloc\0").map_err(av_sym_err)?,
                hwframe_ctx_init: *avutil.get(b"av_hwframe_ctx_init\0").map_err(av_sym_err)?,
                hwframe_get_buffer: *avutil.get(b"av_hwframe_get_buffer\0").map_err(av_sym_err)?,
                hwframe_transfer_data: *avutil
                    .get(b"av_hwframe_transfer_data\0")
                    .map_err(av_sym_err)?,
                buffer_ref: *avutil.get(b"av_buffer_ref\0").map_err(av_sym_err)?,
                buffer_unref: *avutil.get(b"av_buffer_unref\0").map_err(av_sym_err)?,
                opt_set: *avutil.get(b"av_opt_set\0").map_err(av_sym_err)?,
                opt_set_int: *avutil.get(b"av_opt_set_int\0").map_err(av_sym_err)?,
                opt_find: *avutil.get(b"av_opt_find\0").map_err(av_sym_err)?,
            };
            std::mem::forget((avcodec, avutil));
            Ok(api)
        }
    }
}

fn av_sym_err(e: libloading::Error) -> EncodeError {
    EncodeError::InitFailed(format!("libavcodec/libavutil symbol lookup failed: {e}"))
}

// Minimal prefix views into FFmpeg AVBufferRef / AVFrame / AVPacket
// Using `av_opt_set_int` on AVCodecContext avoids hardcoding AVCodecContext field offsets across FFmpeg 5/6/7!
#[repr(C)]
struct AvBufferRefPrefix {
    buffer: *mut c_void,
    data: *mut u8,
    size: usize,
}

#[repr(C)]
struct AvFramePrefix {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    // Verified identical across FFmpeg 5.1, 6.0, and 7.0 (`LIBAVUTIL_VERSION_MAJOR < 60`):
    key_frame: c_int,
    pict_type: c_int,
    sar_num: c_int,
    sar_den: c_int,
    pts: i64,
}

#[repr(C)]
struct AvFramePrefix60 {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    pict_type: c_int,
    sar_num: c_int,
    sar_den: c_int,
    _pad: c_int,
    pts: i64,
}

#[repr(C)]
struct AvPacketPrefix {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
    stream_index: c_int,
    flags: c_int,
}

/// Attaches `hw_frames_ctx` and `hw_device_ctx` to `AVCodecContext` before `avcodec_open2`
/// by querying `av_opt_find(codec_ctx, "hwaccel_flags", ...)` for the exact distro-compiled
/// field offset (verified against upstream `libavcodec/avcodec.h` for FFmpeg 5.1 / 6.0 / 7.0+).
unsafe fn attach_hw_contexts_to_codec_ctx(
    av: &AvVaapiApi,
    codec_ctx: *mut c_void,
    hw_device_ctx: *mut c_void,
    hw_frames_ctx: *mut c_void,
) -> EncodeResult<()> {
    let key = CString::new("hwaccel_flags").unwrap_or_default();
    let opt = unsafe { (av.opt_find)(codec_ctx, key.as_ptr(), ptr::null(), 0, 0) };
    if opt.is_null() {
        return Err(EncodeError::InitFailed(
            "av_opt_find(hwaccel_flags) returned null; cannot attach VA-API hw_frames_ctx".into(),
        ));
    }
    let hwaccel_off = unsafe { (*opt).offset } as isize;
    if hwaccel_off < 32 {
        return Err(EncodeError::InitFailed(format!(
            "unexpected AVCodecContext hwaccel_flags offset ({hwaccel_off})"
        )));
    }
    let dev_off = hwaccel_off - (std::mem::size_of::<*mut c_void>() as isize);
    // In FFmpeg 7.0+ (`avcodec >= 61`), `hw_frames_ctx` immediately precedes `hw_device_ctx`.
    // In FFmpeg 5.1 / 6.0 (`avcodec 59..=60`), `trailing_padding` + `max_pixels` sit between them (+16 bytes).
    let frames_gap = if av.avcodec_major >= 61 {
        8isize
    } else {
        24isize
    };
    let frames_off = dev_off - frames_gap;

    let base = codec_ctx.cast::<u8>();
    let dev_slot = unsafe { base.offset(dev_off).cast::<*mut c_void>() };
    let frames_slot = unsafe { base.offset(frames_off).cast::<*mut c_void>() };

    // Sanity guard: both pointer slots on a freshly allocated AVCodecContext must be NULL.
    if unsafe { !(*dev_slot).is_null() || !(*frames_slot).is_null() } {
        return Err(EncodeError::InitFailed(format!(
            "AVCodecContext hw_frames_ctx slot verification failed (avcodec major {})",
            av.avcodec_major
        )));
    }

    let dev_ref = unsafe { (av.buffer_ref)(hw_device_ctx) };
    let frames_ref = unsafe { (av.buffer_ref)(hw_frames_ctx) };
    if dev_ref.is_null() || frames_ref.is_null() {
        if !dev_ref.is_null() {
            let mut r = dev_ref;
            unsafe { (av.buffer_unref)(&mut r) };
        }
        if !frames_ref.is_null() {
            let mut r = frames_ref;
            unsafe { (av.buffer_unref)(&mut r) };
        }
        return Err(EncodeError::InitFailed(
            "av_buffer_ref failed while attaching VA-API hw contexts".into(),
        ));
    }

    unsafe {
        *dev_slot = dev_ref;
        *frames_slot = frames_ref;
    }
    Ok(())
}

/// Real Linux VA-API hardware video encoder (Intel/AMD) backed by verified `/dev/dri/renderD*`
/// VA-API entrypoints. Frames are converted to 8-bit NV12 on the CPU and uploaded.
pub struct VaapiVideoEncoder {
    av: AvVaapiApi,
    codec_ctx: *mut c_void,
    hw_device_ctx: *mut c_void,
    hw_frames_ctx: *mut c_void,
    sw_frame: *mut c_void,
    hw_frame: *mut c_void,
    packet: *mut c_void,
    capability: EncoderCapability,
    track_config: VideoTrackConfig,
    width: u32,
    height: u32,
    default_dur_us: u32,
}

// SAFETY: `VaapiVideoEncoder` is driven strictly via `&mut self` on a single encoder thread.
unsafe impl Send for VaapiVideoEncoder {}

impl VaapiVideoEncoder {
    pub fn new(config: VideoEncoderConfig, matched: VaapiProbeMatch) -> EncodeResult<Self> {
        let av = AvVaapiApi::load()?;
        let enc_name = match config.codec {
            VideoCodec::H264 => "h264_vaapi",
            VideoCodec::Hevc => "hevc_vaapi",
            VideoCodec::Av1 => "av1_vaapi",
        };
        let enc_c = CString::new(enc_name).unwrap_or_default();
        let codec = unsafe { (av.find_encoder_by_name)(enc_c.as_ptr()) };
        if codec.is_null() {
            return Err(EncodeError::NoEncoderAvailable(config.codec));
        }

        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = (config.fps_num.max(1) / config.fps_den.max(1)).max(1);
        let default_dur_us = (1_000_000 / fps).max(1);

        let dev_c = CString::new(matched.render_node.as_str()).unwrap_or_default();
        let mut hw_device_ctx: *mut c_void = ptr::null_mut();
        let dev_rc = unsafe {
            (av.hwdevice_ctx_create)(
                &mut hw_device_ctx,
                AV_HWDEVICE_TYPE_VAAPI,
                dev_c.as_ptr(),
                ptr::null_mut(),
                0,
            )
        };
        if dev_rc < 0 || hw_device_ctx.is_null() {
            return Err(EncodeError::InitFailed(format!(
                "VA-API hwdevice_ctx_create({}) failed ({dev_rc})",
                matched.render_node
            )));
        }

        let hw_frames_ctx = unsafe { (av.hwframe_ctx_alloc)(hw_device_ctx) };
        if hw_frames_ctx.is_null() {
            unsafe { (av.buffer_unref)(&mut hw_device_ctx) };
            return Err(EncodeError::InitFailed(
                "av_hwframe_ctx_alloc failed".into(),
            ));
        }
        unsafe {
            let buf_ref = &*(hw_frames_ctx.cast::<AvBufferRefPrefix>());
            // Pool size, format, software format, width and height of AVHWFramesContext. FFmpeg 7
            // removed a pointer in front of them.
            let at = if av.avcodec_major >= 61 { 56 } else { 64 };
            *buf_ref.data.add(at).cast::<[c_int; 5]>() = [
                8,
                AV_PIX_FMT_VAAPI,
                AV_PIX_FMT_NV12,
                width as c_int,
                height as c_int,
            ];
            if (av.hwframe_ctx_init)(hw_frames_ctx) < 0 {
                let mut f = hw_frames_ctx;
                (av.buffer_unref)(&mut f);
                (av.buffer_unref)(&mut hw_device_ctx);
                return Err(EncodeError::InitFailed(
                    "av_hwframe_ctx_init(VAAPI) failed".into(),
                ));
            }
        }

        let codec_ctx = unsafe { (av.alloc_context3)(codec) };
        if codec_ctx.is_null() {
            let mut f = hw_frames_ctx;
            unsafe {
                (av.buffer_unref)(&mut f);
                (av.buffer_unref)(&mut hw_device_ctx);
            }
            return Err(EncodeError::InitFailed(
                "avcodec_alloc_context3 failed".into(),
            ));
        }

        // Configure encoder via version-independent `av_opt_set` / `av_opt_set_int` (safe across FFmpeg 5/6/7!).
        set_opt_int(&av, codec_ctx, "b", i64::from(config.bitrate_bps));
        set_opt_int(
            &av,
            codec_ctx,
            "g",
            i64::from(fps * config.keyframe_interval_secs.clamp(1, 5)),
        );
        set_opt_int(&av, codec_ctx, "bf", 0);
        set_opt_str(&av, codec_ctx, "video_size", &format!("{width}x{height}"));
        set_opt_str(&av, codec_ctx, "time_base", "1/1000000");
        unsafe { set_framerate(&av, codec_ctx, fps) };
        set_opt_str(&av, codec_ctx, "pixel_format", "vaapi");
        // A peak above the mean makes FFmpeg pick variable bitrate, or the closest mode the driver
        // has. Constant bitrate would pad a still picture and fill the replay memory for nothing.
        let peak_bps = i64::from(config.bitrate_bps / 2 * 3);
        set_opt_int(&av, codec_ctx, "maxrate", peak_bps);
        set_opt_int(&av, codec_ctx, "bufsize", peak_bps);

        // Frames arrive in 8-bit SDR, so the clip must never say HDR.
        set_opt_str(&av, codec_ctx, "color_primaries", "bt709");
        set_opt_str(&av, codec_ctx, "color_trc", "bt709");
        set_opt_str(&av, codec_ctx, "colorspace", "bt709");
        set_opt_str(&av, codec_ctx, "color_range", "tv");

        // Attach hw_device_ctx and hw_frames_ctx to AVCodecContext BEFORE avcodec_open2!
        if let Err(err) =
            unsafe { attach_hw_contexts_to_codec_ctx(&av, codec_ctx, hw_device_ctx, hw_frames_ctx) }
        {
            let mut c = codec_ctx;
            let mut f = hw_frames_ctx;
            unsafe {
                (av.free_context)(&mut c);
                (av.buffer_unref)(&mut f);
                (av.buffer_unref)(&mut hw_device_ctx);
            }
            return Err(err);
        }

        let open_rc = unsafe { (av.open2)(codec_ctx, codec, ptr::null_mut()) };
        if open_rc < 0 {
            let mut c = codec_ctx;
            let mut f = hw_frames_ctx;
            unsafe {
                (av.free_context)(&mut c);
                (av.buffer_unref)(&mut f);
                (av.buffer_unref)(&mut hw_device_ctx);
            }
            return Err(EncodeError::InitFailed(format!(
                "VA-API avcodec_open2({enc_name}) failed ({open_rc})"
            )));
        }

        let sw_frame = unsafe { (av.frame_alloc)() };
        let hw_frame = unsafe { (av.frame_alloc)() };
        let packet = unsafe { (av.packet_alloc)() };
        if sw_frame.is_null() || hw_frame.is_null() || packet.is_null() {
            unsafe {
                if !packet.is_null() {
                    let mut p = packet;
                    (av.packet_free)(&mut p);
                }
                if !hw_frame.is_null() {
                    let mut hf = hw_frame;
                    (av.frame_free)(&mut hf);
                }
                if !sw_frame.is_null() {
                    let mut sf = sw_frame;
                    (av.frame_free)(&mut sf);
                }
                let mut c = codec_ctx;
                let mut f = hw_frames_ctx;
                (av.free_context)(&mut c);
                (av.buffer_unref)(&mut f);
                (av.buffer_unref)(&mut hw_device_ctx);
            }
            return Err(EncodeError::InitFailed(
                "VA-API frame/packet allocation failed".into(),
            ));
        }

        unsafe {
            let sw = &mut *(sw_frame.cast::<AvFramePrefix>());
            sw.width = width as c_int;
            sw.height = height as c_int;
            sw.format = AV_PIX_FMT_NV12;
            let _ = (av.frame_get_buffer)(sw_frame, 32);
            let _ = (av.hwframe_get_buffer)(hw_frames_ctx, hw_frame, 0);
        }

        let mut track_config = VideoTrackConfig::new_h264(width, height, fps, 1);
        track_config.codec = config.codec;

        debug!(
            encoder = %matched.capability.display_name,
            render_node = %matched.render_node,
            width,
            height,
            fps,
            avcodec_major = av.avcodec_major,
            "Initialized Linux VA-API hardware encoder"
        );

        Ok(Self {
            av,
            codec_ctx,
            hw_device_ctx,
            hw_frames_ctx,
            sw_frame,
            hw_frame,
            packet,
            capability: matched.capability,
            track_config,
            width,
            height,
            default_dur_us,
        })
    }

    fn set_frame_pts_and_keyframe(&self, av_frame: *mut c_void, pts_us: i64, force_keyframe: bool) {
        let pict = if force_keyframe { AV_PICTURE_TYPE_I } else { 0 };
        unsafe {
            if self.av.avcodec_major >= 62 {
                let f = &mut *(av_frame.cast::<AvFramePrefix60>());
                f.pict_type = pict;
                f.pts = pts_us.max(0);
            } else {
                let f = &mut *(av_frame.cast::<AvFramePrefix>());
                f.key_frame = if force_keyframe { 1 } else { 0 };
                f.pict_type = pict;
                f.pts = pts_us.max(0);
            }
        }
    }

    fn drain_packets(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        loop {
            let rc = unsafe { (self.av.receive_packet)(self.codec_ctx, self.packet) };
            if rc == AVERROR_EAGAIN || rc == AVERROR_EOF {
                return Ok(out);
            }
            if rc < 0 {
                return Err(EncodeError::EncodeFailed(format!(
                    "VA-API avcodec_receive_packet failed ({rc})"
                )));
            }
            let pkt = unsafe { &*(self.packet.cast::<AvPacketPrefix>()) };
            if pkt.data.is_null() || pkt.size <= 0 {
                unsafe { (self.av.packet_unref)(self.packet) };
                return Err(EncodeError::EncodeFailed(
                    "the graphics driver returned an empty picture".into(),
                ));
            }
            let bytes = unsafe { std::slice::from_raw_parts(pkt.data, pkt.size as usize) };
            let is_kf = (pkt.flags & AV_PKT_FLAG_KEY) != 0;
            if is_kf && self.track_config.sps.is_empty() {
                extract_annex_b_params(self.track_config.codec, bytes, &mut self.track_config);
            }
            let format = match self.track_config.codec {
                VideoCodec::H264 | VideoCodec::Hevc => BitstreamFormat::AnnexB,
                VideoCodec::Av1 => BitstreamFormat::Raw,
            };
            out.push(EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us: pkt.pts.max(0),
                dts_us: pkt.dts.max(0),
                duration_us: self.default_dur_us,
                is_keyframe: is_kf,
                format,
                data: Bytes::copy_from_slice(bytes),
            });
            unsafe { (self.av.packet_unref)(self.packet) };
        }
    }
}

impl VideoEncoder for VaapiVideoEncoder {
    fn capability(&self) -> &EncoderCapability {
        &self.capability
    }

    fn track_config(&self) -> VideoTrackConfig {
        self.track_config.clone()
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> EncodeResult<Vec<EncodedPacket>> {
        unsafe {
            let _ = (self.av.frame_make_writable)(self.sw_frame);
            let sw = &*(self.sw_frame.cast::<AvFramePrefix>());
            if sw.data[0].is_null() || sw.data[1].is_null() {
                return Err(EncodeError::EncodeFailed(
                    "no memory for a VA-API picture".into(),
                ));
            }
            let target = Nv12Target {
                y: sw.data[0],
                y_stride: sw.linesize[0] as usize,
                uv: sw.data[1],
                uv_stride: sw.linesize[1] as usize,
                width: self.width as usize,
                height: self.height as usize,
            };
            frame_to_nv12(frame, &target)?;
        }

        // Allocate fresh writable VA-API surface from pool, upload NV12, stamp PTS + keyframe flag.
        unsafe {
            (self.av.frame_unref)(self.hw_frame);
            if (self.av.hwframe_get_buffer)(self.hw_frames_ctx, self.hw_frame, 0) < 0 {
                return Err(EncodeError::EncodeFailed(
                    "VA-API av_hwframe_get_buffer failed".into(),
                ));
            }
        }
        let transfer_rc =
            unsafe { (self.av.hwframe_transfer_data)(self.hw_frame, self.sw_frame, 0) };
        if transfer_rc < 0 {
            return Err(EncodeError::EncodeFailed(format!(
                "VA-API hwframe_transfer_data failed ({transfer_rc})"
            )));
        }

        self.set_frame_pts_and_keyframe(self.hw_frame, frame.pts_us, force_keyframe);
        let send_rc = unsafe { (self.av.send_frame)(self.codec_ctx, self.hw_frame) };
        if send_rc < 0 {
            return Err(EncodeError::EncodeFailed(format!(
                "VA-API avcodec_send_frame failed ({send_rc})"
            )));
        }
        self.drain_packets()
    }

    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        unsafe {
            let _ = (self.av.send_frame)(self.codec_ctx, ptr::null());
        }
        self.drain_packets()
    }
}

/// Closing the device unloads its driver, but some drivers have clean-up code that runs later, at
/// the end of the thread. Qlen would crash there.
fn keep_libraries_loaded() {
    const RTLD_NOLOAD: c_int = 0x4;
    const RTLD_NODELETE: c_int = 0x1000;
    let maps = fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let code = maps.lines().filter(|line| line.contains(" r-xp "));
    for path in code.filter_map(|line| line.find('/').map(|at| &line[at..])) {
        let flags = RTLD_LAZY | RTLD_NOLOAD | RTLD_NODELETE;
        let _ = unsafe { UnixLibrary::open(Some(path), flags) };
    }
}

impl Drop for VaapiVideoEncoder {
    fn drop(&mut self) {
        keep_libraries_loaded();
        unsafe {
            if !self.packet.is_null() {
                (self.av.packet_free)(&mut self.packet);
            }
            if !self.hw_frame.is_null() {
                (self.av.frame_free)(&mut self.hw_frame);
            }
            if !self.sw_frame.is_null() {
                (self.av.frame_free)(&mut self.sw_frame);
            }
            if !self.codec_ctx.is_null() {
                (self.av.free_context)(&mut self.codec_ctx);
            }
            if !self.hw_frames_ctx.is_null() {
                (self.av.buffer_unref)(&mut self.hw_frames_ctx);
            }
            if !self.hw_device_ctx.is_null() {
                (self.av.buffer_unref)(&mut self.hw_device_ctx);
            }
        }
    }
}

/// FFmpeg has no option for the frame rate. Without it, the encoder takes one million frames per
/// second from the time base, and leaves next to no data for each.
unsafe fn set_framerate(av: &AvVaapiApi, codec_ctx: *mut c_void, fps: u32) {
    // Where the field is, counted from one that has an option (from the official headers).
    let (option, distance) = if av.avcodec_major >= 61 {
        (c"time_base", 16)
    } else {
        (c"hwaccel_flags", -168)
    };
    unsafe {
        let found = (av.opt_find)(codec_ctx, option.as_ptr(), ptr::null(), 0, 0);
        if found.is_null() {
            return;
        }
        let at = (*found).offset as isize + distance;
        let field = codec_ctx.byte_offset(at).cast::<[c_int; 2]>();
        // The default is 0/1. Anything else means that this is another field.
        if *field == [0, 1] {
            *field = [fps as c_int, 1];
        }
    }
}

fn set_opt_str(av: &AvVaapiApi, obj: *mut c_void, key: &str, val: &str) {
    let k = CString::new(key).unwrap_or_default();
    let v = CString::new(val).unwrap_or_default();
    unsafe {
        let _ = (av.opt_set)(obj, k.as_ptr(), v.as_ptr(), 1); // AV_OPT_SEARCH_CHILDREN
    }
}

fn set_opt_int(av: &AvVaapiApi, obj: *mut c_void, key: &str, val: i64) {
    let k = CString::new(key).unwrap_or_default();
    unsafe {
        let _ = (av.opt_set_int)(obj, k.as_ptr(), val, 1);
    }
}

pub(crate) fn extract_annex_b_params(
    codec: VideoCodec,
    annex_b: &[u8],
    track: &mut VideoTrackConfig,
) {
    for nal in split_annex_b_nals(annex_b) {
        if nal.is_empty() {
            continue;
        }
        match codec {
            VideoCodec::H264 => match nal[0] & 0x1F {
                7 if track.sps.is_empty() => track.sps.push(nal.to_vec()),
                8 if track.pps.is_empty() => track.pps.push(nal.to_vec()),
                _ => {}
            },
            VideoCodec::Hevc => match (nal[0] >> 1) & 0x3F {
                32 if track.vps.is_empty() => track.vps.push(nal.to_vec()),
                33 if track.sps.is_empty() => track.sps.push(nal.to_vec()),
                34 if track.pps.is_empty() => track.pps.push(nal.to_vec()),
                _ => {}
            },
            VideoCodec::Av1 => {}
        }
    }
}
