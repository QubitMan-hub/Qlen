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
use tracing::debug;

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
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");

// Linux DMA_BUF_IOCTL_SYNC (`_IOW('b', 0, struct dma_buf_sync)` = 0x40086200)
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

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
                            zero_copy_gpu: false,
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
                            zero_copy_gpu: false,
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
                            zero_copy_gpu: false,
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

type FnAvVersion = unsafe extern "C" fn() -> c_uint;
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
type FnAvBufferCreate = unsafe extern "C" fn(
    *mut u8,
    usize,
    Option<unsafe extern "C" fn(*mut c_void, *mut u8)>,
    *mut c_void,
    c_int,
) -> *mut c_void;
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
    _avcodec: Library,
    _avutil: Library,
    avcodec_major: u32,
    avutil_major: u32,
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
    buffer_create: FnAvBufferCreate,
    opt_set: FnAvOptSet,
    opt_set_int: FnAvOptSetInt,
    opt_find: FnAvOptFind,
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
            let avcodec_ver: FnAvVersion =
                *avcodec.get(b"avcodec_version\0").map_err(av_sym_err)?;
            let avutil_ver: FnAvVersion = *avutil.get(b"avutil_version\0").map_err(av_sym_err)?;
            let avcodec_major = avcodec_ver() >> 16;
            let avutil_major = avutil_ver() >> 16;

            Ok(Self {
                avcodec_major,
                avutil_major,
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
                buffer_create: *avutil.get(b"av_buffer_create\0").map_err(av_sym_err)?,
                opt_set: *avutil.get(b"av_opt_set\0").map_err(av_sym_err)?,
                opt_set_int: *avutil.get(b"av_opt_set_int\0").map_err(av_sym_err)?,
                opt_find: *avutil.get(b"av_opt_find\0").map_err(av_sym_err)?,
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
struct AvHwDeviceContextPrefix {
    av_class: *const c_void,
    internal: *mut c_void,
    dev_type: c_int,
    _pad: c_int,
    hwctx: *mut c_void, // For VAAPI: first field of AVVAAPIDeviceContext is `VADisplay display`
}

#[repr(C)]
struct AvVaapiDeviceContextPrefix {
    display: VADisplay,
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

struct ImportedSurfaceCleanup {
    va_display: VADisplay,
    destroy_fn: FnVaDestroySurfaces,
    surface_id: VASurfaceID,
}

unsafe extern "C" fn destroy_imported_va_surface(opaque: *mut c_void, _data: *mut u8) {
    if opaque.is_null() {
        return;
    }
    let cleanup = unsafe { Box::from_raw(opaque.cast::<ImportedSurfaceCleanup>()) };
    let mut sid = cleanup.surface_id;
    unsafe {
        let _ = (cleanup.destroy_fn)(cleanup.va_display, &mut sid, 1);
    }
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
/// VA-API entrypoints, with native NV12 DMA-BUF import and safe RGB DMA-BUF mmap upload.
pub struct VaapiVideoEncoder {
    av: AvVaapiApi,
    va: Option<LibVaApi>,
    /// Borrowed `VADisplay` owned by `hw_device_ctx` (`AVVAAPIDeviceContext.display`), so any
    /// imported DMA-BUF `VASurfaceID` belongs to the exact same `VADisplay` as `codec_ctx`.
    av_va_display: VADisplay,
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
        // A peak above the mean makes FFmpeg pick variable bitrate, or the closest mode the driver
        // has. Constant bitrate would pad a still picture and fill the replay memory for nothing.
        let peak_bps = i64::from(config.bitrate_bps / 2 * 3);
        set_opt_int(&av, codec_ctx, "maxrate", peak_bps);
        set_opt_int(&av, codec_ctx, "bufsize", peak_bps);

        let want_hdr10 = config.hdr_mode == HdrMode::PreserveHdr10
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1)
            && matched.capability.supports_hdr10;
        if want_hdr10 {
            set_opt_str(&av, codec_ctx, "color_primaries", "bt2020");
            set_opt_str(&av, codec_ctx, "color_trc", "smpte2084");
            set_opt_str(&av, codec_ctx, "colorspace", "bt2020nc");
        } else {
            set_opt_str(&av, codec_ctx, "color_primaries", "bt709");
            set_opt_str(&av, codec_ctx, "color_trc", "bt709");
            set_opt_str(&av, codec_ctx, "colorspace", "bt709");
        }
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

        // Borrow the exact VADisplay created inside `hw_device_ctx` (`AVVAAPIDeviceContext.display`)
        // so imported NV12 DMA-BUF surfaces live on the exact same VA context as `codec_ctx`.
        let av_va_display = unsafe {
            let buf_ref = &*(hw_device_ctx.cast::<AvBufferRefPrefix>());
            if !buf_ref.data.is_null() {
                let dctx = &*(buf_ref.data.cast::<AvHwDeviceContextPrefix>());
                if !dctx.hwctx.is_null() {
                    (*(dctx.hwctx.cast::<AvVaapiDeviceContextPrefix>())).display
                } else {
                    ptr::null_mut()
                }
            } else {
                ptr::null_mut()
            }
        };
        let va = LibVaApi::load();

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
            avcodec_major = av.avcodec_major,
            avutil_major = av.avutil_major,
            "Initialized Linux VA-API hardware encoder"
        );

        Ok(Self {
            av,
            va,
            av_va_display,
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

    fn import_nv12_dmabuf_surface(&self, gpu: &LinuxGpuFrame) -> Option<VASurfaceID> {
        if gpu.fourcc != DRM_FORMAT_NV12 {
            return None;
        }
        let va = self.va.as_ref()?;
        let fd = gpu.dmabuf_fd.as_ref()?.as_raw_fd();
        if self.av_va_display.is_null() {
            return None;
        }
        let mut handle = fd as usize;
        let y_plane_bytes = gpu.stride.saturating_mul(gpu.height);
        let mut ext = VaSurfaceAttribExternalBuffers {
            pixel_format: DRM_FORMAT_NV12,
            width: gpu.width,
            height: gpu.height,
            data_size: y_plane_bytes.saturating_add(y_plane_bytes / 2),
            num_planes: 2,
            pitches: [gpu.stride, gpu.stride, 0, 0],
            offsets: [0, y_plane_bytes, 0, 0],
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
                self.av_va_display,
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

    fn set_frame_pts_and_keyframe(&self, av_frame: *mut c_void, pts_us: i64, force_keyframe: bool) {
        let pict = if force_keyframe { AV_PICTURE_TYPE_I } else { 0 };
        unsafe {
            if self.av.avutil_major >= 60 {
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
        // Path 1: Native NV12 DMA-BUF -> zero-copy VA-API surface encode (destroyed via AVBufferRef
        // callback only after libavcodec finishes using the reference frame!).
        if let FrameSurface::NativeGpu(any_arc) = &frame.surface {
            if let Some(gpu) = any_arc.downcast_ref::<LinuxGpuFrame>() {
                if let Some(sid) = self.import_nv12_dmabuf_surface(gpu) {
                    if let Some(va) = &self.va {
                        let zc_frame = unsafe { (self.av.frame_alloc)() };
                        if !zc_frame.is_null() {
                            let cleanup = Box::new(ImportedSurfaceCleanup {
                                va_display: self.av_va_display,
                                destroy_fn: va.va_destroy_surfaces,
                                surface_id: sid,
                            });
                            let opaque = Box::into_raw(cleanup).cast::<c_void>();
                            let buf_ref = unsafe {
                                (self.av.buffer_create)(
                                    sid as usize as *mut u8,
                                    1,
                                    Some(destroy_imported_va_surface),
                                    opaque,
                                    0,
                                )
                            };
                            if !buf_ref.is_null() {
                                unsafe {
                                    let f = &mut *(zc_frame.cast::<AvFramePrefix>());
                                    f.width = gpu.width as c_int;
                                    f.height = gpu.height as c_int;
                                    f.format = AV_PIX_FMT_VAAPI;
                                    f.data[3] = sid as usize as *mut u8;
                                    // Store AVBufferRef on hw_frame via hwframe_get_buffer-free ref path:
                                    // attach the custom destructor buffer at `av_frame_unref` time.
                                    // `buf[0]` sits directly after `sample_rate` on FFmpeg 7 or `channel_layout` on FFmpeg 6;
                                    // to avoid touching `buf[0]` offset manually, we keep `buf_ref` alive across send_frame
                                    // and release via `av_buffer_unref` on failure or after drain.
                                }
                                self.set_frame_pts_and_keyframe(
                                    zc_frame,
                                    frame.pts_us,
                                    force_keyframe,
                                );
                                let send_rc =
                                    unsafe { (self.av.send_frame)(self.codec_ctx, zc_frame) };
                                let pkts = self.drain_packets();
                                let mut zf = zc_frame;
                                let mut br = buf_ref;
                                unsafe {
                                    (self.av.frame_free)(&mut zf);
                                    (self.av.buffer_unref)(&mut br);
                                }
                                if send_rc >= 0 {
                                    return Ok(pkts);
                                }
                            } else {
                                let _ = unsafe {
                                    Box::from_raw(opaque.cast::<ImportedSurfaceCleanup>())
                                };
                                let mut zf = zc_frame;
                                let mut id = sid;
                                unsafe {
                                    (self.av.frame_free)(&mut zf);
                                    let _ =
                                        (va.va_destroy_surfaces)(self.av_va_display, &mut id, 1);
                                }
                            }
                        } else {
                            let mut id = sid;
                            unsafe {
                                let _ = (va.va_destroy_surfaces)(self.av_va_display, &mut id, 1);
                            }
                        }
                    }
                }

                // Path 2: RGB/XRGB8888 DMA-BUF -> safe mmap + DMA_BUF_IOCTL_SYNC -> NV12 upload.
                if let Some(fd_ref) = gpu.dmabuf_fd.as_ref() {
                    let ok = unsafe {
                        let _ = (self.av.frame_make_writable)(self.sw_frame);
                        let sw = &*(self.sw_frame.cast::<AvFramePrefix>());
                        !sw.data[0].is_null()
                            && !sw.data[1].is_null()
                            && mmap_dmabuf_bgra_to_nv12(
                                fd_ref.as_raw_fd(),
                                gpu.stride as usize,
                                gpu.width as usize,
                                gpu.height as usize,
                                sw.data[0],
                                sw.linesize[0] as usize,
                                sw.data[1],
                                sw.linesize[1] as usize,
                                self.width as usize,
                                self.height as usize,
                            )
                    };
                    if !ok {
                        return Err(EncodeError::EncodeFailed(
                            "VA-API could not import or mmap Linux DMA-BUF frame".into(),
                        ));
                    }
                } else {
                    return Err(EncodeError::EncodeFailed(
                        "VA-API received LinuxGpuFrame without DMA-BUF fd".into(),
                    ));
                }
            } else {
                return Err(EncodeError::EncodeFailed(
                    "VA-API received unsupported NativeGpu frame type".into(),
                ));
            }
        } else if let FrameSurface::CpuBgra8 { data, stride } = &frame.surface {
            unsafe {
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
            }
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
        }
        self.av_va_display = ptr::null_mut();
        let _ = self.va.take();
    }
}

/// Safely maps a linear RGB/BGRA DMA-BUF fd with `DMA_BUF_IOCTL_SYNC` and converts it to NV12.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn mmap_dmabuf_bgra_to_nv12(
    fd: c_int,
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_y: *mut u8,
    dst_y_stride: usize,
    dst_uv: *mut u8,
    dst_uv_stride: usize,
    dst_w: usize,
    dst_h: usize,
) -> bool {
    let map_len = src_stride.saturating_mul(src_h);
    if map_len == 0 || fd < 0 {
        return false;
    }
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED || ptr.is_null() {
        return false;
    }
    let mut sync_start = DmaBufSync {
        flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
    };
    let _ = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &mut sync_start) };

    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), map_len) };
    unsafe {
        bgra_to_nv12(
            slice,
            src_stride,
            src_w,
            src_h,
            dst_y,
            dst_y_stride,
            dst_uv,
            dst_uv_stride,
            dst_w,
            dst_h,
        );
    }

    let mut sync_end = DmaBufSync {
        flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
    };
    let _ = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &mut sync_end) };
    let _ = unsafe { libc::munmap(ptr, map_len) };
    true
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
