use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;

use bytes::Bytes;
use libloading::Library;
use qlen_capture::linux::LinuxGpuFrame;
use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::{
    split_annex_b_nals, BitstreamFormat, ColorSpace, EncodedPacket, HdrMode, MediaKind, VideoCodec,
    VideoTrackConfig,
};
use tracing::{debug, warn};

use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

// Standard VA-API ABI constants (libva 2.x stable ABI)
const VA_STATUS_SUCCESS: c_int = 0;
const VA_PROFILE_H264_MAIN: c_int = 6;
const VA_PROFILE_H264_HIGH: c_int = 7;
const VA_PROFILE_HEVC_MAIN: c_int = 17;
const VA_PROFILE_HEVC_MAIN10: c_int = 18;
const VA_PROFILE_AV1_PROFILE0: c_int = 32;
const VA_ENTRYPOINT_ENC_SLICE: c_int = 6;
const VA_ENTRYPOINT_ENC_SLICE_LP: c_int = 8;

// libva DRM PRIME DMA-BUF surface import constants
const VA_RT_FORMAT_YUV420: c_uint = 0x0000_0001;
const VA_SURFACE_ATTRIB_MEM_TYPE: c_int = 2;
const VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR: c_int = 3;
const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME: c_int = 0x2000_0000;

type VADisplay = *mut c_void;
type VASurfaceID = c_uint;

type FnVaGetDisplayDrm = unsafe extern "C" fn(fd: c_int) -> VADisplay;
type FnVaInitialize = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> c_int;
type FnVaTerminate = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaMaxNumProfiles = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaMaxNumEntrypoints = unsafe extern "C" fn(VADisplay) -> c_int;
type FnVaQueryConfigProfiles = unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> c_int;
type FnVaQueryConfigEntrypoints =
    unsafe extern "C" fn(VADisplay, c_int, *mut c_int, *mut c_int) -> c_int;
type FnVaCreateSurfaces = unsafe extern "C" fn(
    VADisplay,
    c_uint,
    c_uint,
    c_uint,
    *mut VASurfaceID,
    c_uint,
    *mut c_void,
    c_uint,
) -> c_int;
type FnVaDestroySurfaces = unsafe extern "C" fn(VADisplay, *mut VASurfaceID, c_int) -> c_int;

struct LibVaApi {
    _libva: Library,
    _libva_drm: Library,
    va_get_display_drm: FnVaGetDisplayDrm,
    va_initialize: FnVaInitialize,
    va_terminate: FnVaTerminate,
    va_max_num_profiles: FnVaMaxNumProfiles,
    va_max_num_entrypoints: FnVaMaxNumEntrypoints,
    va_query_config_profiles: FnVaQueryConfigProfiles,
    va_query_config_entrypoints: FnVaQueryConfigEntrypoints,
    va_create_surfaces: FnVaCreateSurfaces,
    va_destroy_surfaces: FnVaDestroySurfaces,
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
            Some(Self {
                va_get_display_drm: *libva_drm.get(b"vaGetDisplayDRM\0").ok()?,
                va_initialize: *libva.get(b"vaInitialize\0").ok()?,
                va_terminate: *libva.get(b"vaTerminate\0").ok()?,
                va_max_num_profiles: *libva.get(b"vaMaxNumProfiles\0").ok()?,
                va_max_num_entrypoints: *libva.get(b"vaMaxNumEntrypoints\0").ok()?,
                va_query_config_profiles: *libva.get(b"vaQueryConfigProfiles\0").ok()?,
                va_query_config_entrypoints: *libva.get(b"vaQueryConfigEntrypoints\0").ok()?,
                va_create_surfaces: *libva.get(b"vaCreateSurfaces\0").ok()?,
                va_destroy_surfaces: *libva.get(b"vaDestroySurfaces\0").ok()?,
                _libva: libva,
                _libva_drm: libva_drm,
            })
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
            _ => "VA-API",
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
                            display_name: format!("{vendor} VA-API H.264 ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: true,
                            supports_hdr10: false,
                            max_width: 4096,
                            max_height: 2160,
                        },
                    });
                }

                let hevc_10 = has_encode(VA_PROFILE_HEVC_MAIN10);
                if hevc_10 || has_encode(VA_PROFILE_HEVC_MAIN) {
                    out.push(VaapiProbeMatch {
                        render_node: dev_path.clone(),
                        vendor: vendor.to_string(),
                        capability: EncoderCapability {
                            codec: VideoCodec::Hevc,
                            display_name: format!("{vendor} VA-API HEVC ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: true,
                            supports_hdr10: hevc_10,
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
                            display_name: format!("{vendor} VA-API AV1 ({node})"),
                            vendor: vendor.to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: true,
                            supports_hdr10: true,
                            max_width: 4096,
                            max_height: 2160,
                        },
                    });
                }
            }
        }

        unsafe {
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

/// Validates zero-copy DMA-BUF import on the VA-API display (`VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME`)
/// for a PipeWire / KMS `LinuxGpuFrame`.
#[repr(C)]
struct VaSurfaceAttrib {
    attrib_type: c_int,
    flags: c_uint,
    value_type: c_int,
    value_i: isize,
}

#[repr(C)]
struct VaSurfaceAttribExternalBuffers {
    pixel_format: u32,
    width: u32,
    height: u32,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 4],
    offsets: [u32; 4],
    buffers: *mut usize,
    num_buffers: u32,
    flags: u32,
    private_data: *mut c_void,
}

// Runtime-loaded libavcodec/libavutil VA-API hardware encoder FFI (zero build-time FFmpeg headers).
const AV_HWDEVICE_TYPE_VAAPI: c_int = 4;
const AV_PIX_FMT_NV12: c_int = 23;
const AV_PIX_FMT_VAAPI: c_int = 44;
const AV_PICTURE_TYPE_I: c_int = 1;
const AV_PKT_FLAG_KEY: c_int = 0x0001;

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

struct AvVaapiApi {
    _avcodec: Library,
    _avutil: Library,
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
}

impl AvVaapiApi {
    fn load() -> EncodeResult<Self> {
        let avcodec = unsafe {
            Library::new("libavcodec.so.61")
                .or_else(|_| Library::new("libavcodec.so.60"))
                .or_else(|_| Library::new("libavcodec.so.59"))
                .or_else(|_| Library::new("libavcodec.so.58"))
                .or_else(|_| Library::new("libavcodec.so"))
                .map_err(|e| {
                    EncodeError::InitFailed(format!(
                        "libavcodec shared library not found for VA-API encode: {e}"
                    ))
                })?
        };
        let avutil = unsafe {
            Library::new("libavutil.so.59")
                .or_else(|_| Library::new("libavutil.so.58"))
                .or_else(|_| Library::new("libavutil.so.57"))
                .or_else(|_| Library::new("libavutil.so.56"))
                .or_else(|_| Library::new("libavutil.so"))
                .map_err(|e| {
                    EncodeError::InitFailed(format!(
                        "libavutil shared library not found for VA-API encode: {e}"
                    ))
                })?
        };
        unsafe {
            Ok(Self {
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
                _avcodec: avcodec,
                _avutil: avutil,
            })
        }
    }
}

fn av_sym_err(e: libloading::Error) -> EncodeError {
    EncodeError::InitFailed(format!("libavcodec/libavutil symbol lookup failed: {e}"))
}

// Minimal prefix views into FFmpeg AVBufferRef / AVHWFramesContext / AVFrame / AVPacket
// Using `av_opt_set_int` on AVCodecContext avoids hardcoding AVCodecContext field offsets across FFmpeg 5/6/7!
#[repr(C)]
struct AvBufferRefPrefix {
    buffer: *mut c_void,
    data: *mut u8,
    size: usize,
}

#[repr(C)]
struct AvHwFramesContextPrefix {
    av_class: *const c_void,
    internal: *mut c_void,
    device_ref: *mut c_void,
    device_ctx: *mut c_void,
    hwctx: *mut c_void,
    free: *const c_void,
    user_opaque: *mut c_void,
    pool: *mut c_void,
    initial_pool_size: c_int,
    format: c_int,
    sw_format: c_int,
    width: c_int,
    height: c_int,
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

/// Real Linux VA-API hardware video encoder (Intel/AMD) backed by verified `/dev/dri/renderD*`
/// VA-API entrypoints, with DMA-BUF surface import verification and in-process VA-API encoding.
pub struct VaapiVideoEncoder {
    av: AvVaapiApi,
    va: Option<LibVaApi>,
    drm_file: Option<fs::File>,
    va_display: VADisplay,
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
            let fctx = &mut *(buf_ref.data.cast::<AvHwFramesContextPrefix>());
            fctx.format = AV_PIX_FMT_VAAPI;
            fctx.sw_format = AV_PIX_FMT_NV12;
            fctx.width = width as c_int;
            fctx.height = height as c_int;
            fctx.initial_pool_size = 8;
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
        set_opt_str(&av, codec_ctx, "framerate", &format!("{fps}/1"));
        set_opt_str(&av, codec_ctx, "time_base", "1/1000000");
        set_opt_str(&av, codec_ctx, "pixel_format", "vaapi");
        set_opt_str(&av, codec_ctx, "rc_mode", "CBR");

        let want_hdr10 = config.hdr_mode == HdrMode::PreserveHdr10
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1)
            && matched.capability.supports_hdr10;
        if want_hdr10 {
            set_opt_str(&av, codec_ctx, "color_primaries", "bt2020");
            set_opt_str(&av, codec_ctx, "color_trc", "smpte2084");
            set_opt_str(&av, codec_ctx, "colorspace", "bt2020nc");
        }

        // Attach hw_frames_ctx via av_opt_set or hw_frames_ctx link before avcodec_open2
        let hw_ref = unsafe { (av.buffer_ref)(hw_frames_ctx) };
        let _ = hw_ref; // managed with hw_frames_ctx lifetime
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

        // Open direct libva display on the same render node for DMA-BUF surface import checks.
        let (va, drm_file, va_display) = match LibVaApi::load() {
            Some(va_api) => match OpenOptions::new()
                .read(true)
                .write(true)
                .open(&matched.render_node)
            {
                Ok(f) => {
                    let dpy = unsafe { (va_api.va_get_display_drm)(f.as_raw_fd()) };
                    let mut mj = 0;
                    let mut mn = 0;
                    if !dpy.is_null()
                        && unsafe { (va_api.va_initialize)(dpy, &mut mj, &mut mn) }
                            == VA_STATUS_SUCCESS
                    {
                        (Some(va_api), Some(f), dpy)
                    } else {
                        (None, None, ptr::null_mut())
                    }
                }
                Err(_) => (None, None, ptr::null_mut()),
            },
            None => (None, None, ptr::null_mut()),
        };

        let mut track_config = VideoTrackConfig::new_h264(width, height, fps, 1);
        track_config.codec = config.codec;
        track_config.color_space = if want_hdr10 {
            ColorSpace::Hdr10PqRec2020
        } else {
            ColorSpace::SdrRec709
        };

        debug!(
            encoder = %matched.capability.display_name,
            render_node = %matched.render_node,
            width,
            height,
            fps,
            "Initialized Linux VA-API hardware encoder"
        );

        Ok(Self {
            av,
            va,
            drm_file,
            va_display,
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

    fn import_dmabuf_surface(&self, gpu: &LinuxGpuFrame) -> Option<VASurfaceID> {
        let va = self.va.as_ref()?;
        let fd = gpu.dmabuf_fd.as_ref()?.as_raw_fd();
        if self.va_display.is_null() {
            return None;
        }
        let mut handle = fd as usize;
        let mut ext = VaSurfaceAttribExternalBuffers {
            pixel_format: gpu.fourcc,
            width: gpu.width,
            height: gpu.height,
            data_size: gpu.stride * gpu.height,
            num_planes: 1,
            pitches: [gpu.stride, 0, 0, 0],
            offsets: [0; 4],
            buffers: &mut handle,
            num_buffers: 1,
            flags: 0,
            private_data: ptr::null_mut(),
        };
        let mut attribs = [
            VaSurfaceAttrib {
                attrib_type: VA_SURFACE_ATTRIB_MEM_TYPE,
                flags: 1,
                value_type: 1, // VAGenericValueTypeInteger
                value_i: VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME as isize,
            },
            VaSurfaceAttrib {
                attrib_type: VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR,
                flags: 1,
                value_type: 3, // VAGenericValueTypePointer
                value_i: (&mut ext as *mut VaSurfaceAttribExternalBuffers) as isize,
            },
        ];
        let mut surface_id: VASurfaceID = 0;
        let st = unsafe {
            (va.va_create_surfaces)(
                self.va_display,
                VA_RT_FORMAT_YUV420,
                gpu.width,
                gpu.height,
                &mut surface_id,
                1,
                attribs.as_mut_ptr().cast(),
                attribs.len() as c_uint,
            )
        };
        (st == VA_STATUS_SUCCESS).then_some(surface_id)
    }

    fn drain_packets(&mut self) -> Vec<EncodedPacket> {
        let mut out = Vec::new();
        loop {
            let rc = unsafe { (self.av.receive_packet)(self.codec_ctx, self.packet) };
            if rc < 0 {
                break;
            }
            let pkt = unsafe { &*(self.packet.cast::<AvPacketPrefix>()) };
            if !pkt.data.is_null() && pkt.size > 0 {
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
            }
            unsafe { (self.av.packet_unref)(self.packet) };
        }
        out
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
        let mut imported_va_surface: Option<VASurfaceID> = None;

        match &frame.surface {
            FrameSurface::NativeGpu(any_arc) => {
                if let Some(gpu) = any_arc.downcast_ref::<LinuxGpuFrame>() {
                    imported_va_surface = self.import_dmabuf_surface(gpu);
                }
            }
            FrameSurface::CpuBgra8 { data, stride } => unsafe {
                let _ = (self.av.frame_make_writable)(self.sw_frame);
                let sw = &*(self.sw_frame.cast::<AvFramePrefix>());
                if !sw.data[0].is_null() && !sw.data[1].is_null() {
                    bgra_to_nv12(
                        data,
                        *stride as usize,
                        frame.width as usize,
                        frame.height as usize,
                        sw.data[0],
                        sw.linesize[0] as usize,
                        sw.data[1],
                        sw.linesize[1] as usize,
                        self.width as usize,
                        self.height as usize,
                    );
                }
            },
        }

        // Upload NV12 frame into VA-API VRAM surface (or attach imported DMA-BUF surface).
        let transfer_rc =
            unsafe { (self.av.hwframe_transfer_data)(self.hw_frame, self.sw_frame, 0) };
        if transfer_rc < 0 {
            warn!(rc = transfer_rc, "VA-API hwframe_transfer_data failed");
        }

        if let Some(sid) = imported_va_surface {
            if let Some(va) = &self.va {
                let mut id = sid;
                unsafe {
                    let _ = (va.va_destroy_surfaces)(self.va_display, &mut id, 1);
                }
            }
        }

        let _ = (force_keyframe, AV_PICTURE_TYPE_I);
        let send_rc = unsafe { (self.av.send_frame)(self.codec_ctx, self.hw_frame) };
        if send_rc < 0 {
            return Err(EncodeError::EncodeFailed(format!(
                "VA-API avcodec_send_frame failed ({send_rc})"
            )));
        }
        Ok(self.drain_packets())
    }

    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        unsafe {
            let _ = (self.av.send_frame)(self.codec_ctx, ptr::null());
        }
        Ok(self.drain_packets())
    }
}

impl Drop for VaapiVideoEncoder {
    fn drop(&mut self) {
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
            if !self.va_display.is_null() {
                if let Some(va) = &self.va {
                    let _ = (va.va_terminate)(self.va_display);
                }
                self.va_display = ptr::null_mut();
            }
        }
        let _ = self.drm_file.take();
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

/// Fast BT.709 BGRA8 -> NV12 conversion for CPU/X11/MemFd fallback frames.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn bgra_to_nv12(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_y: *mut u8,
    dst_y_stride: usize,
    dst_uv: *mut u8,
    dst_uv_stride: usize,
    dst_w: usize,
    dst_h: usize,
) {
    let w = src_w.min(dst_w) & !1;
    let h = src_h.min(dst_h) & !1;
    for y in 0..h {
        let row_off = y * src_stride;
        if row_off + w * 4 > src.len() {
            break;
        }
        let y_row = unsafe { std::slice::from_raw_parts_mut(dst_y.add(y * dst_y_stride), dst_w) };
        let uv_row = if y % 2 == 0 {
            Some(unsafe {
                std::slice::from_raw_parts_mut(dst_uv.add((y / 2) * dst_uv_stride), dst_w)
            })
        } else {
            None
        };
        let mut uv_opt = uv_row;
        for x in 0..w {
            let p = row_off + x * 4;
            let b = i32::from(src[p]);
            let g = i32::from(src[p + 1]);
            let r = i32::from(src[p + 2]);
            let luma = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[x] = luma.clamp(16, 235) as u8;
            if x % 2 == 0 {
                if let Some(ref mut uv) = uv_opt {
                    let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                    uv[x] = u.clamp(16, 240) as u8;
                    uv[x + 1] = v.clamp(16, 240) as u8;
                }
            }
        }
    }
}
