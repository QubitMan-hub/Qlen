use std::ffi::{c_int, c_uint, c_void};
use std::os::fd::AsRawFd;
use std::ptr;

use bytes::Bytes;
use libloading::Library;
use qlen_capture::linux::LinuxGpuFrame;
use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::{
    BitstreamFormat, ColorSpace, EncodedPacket, HdrMode, MediaKind, VideoCodec, VideoTrackConfig,
};
use tracing::debug;

use super::vaapi::{bgra_to_nv12, extract_annex_b_params, mmap_dmabuf_bgra_to_nv12};
use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

// NVIDIA NVENC SDK 11/12 stable ABI GUIDs & constants
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const NV_ENC_CODEC_H264_GUID: Guid = Guid {
    data1: 0x6BC8_2762,
    data2: 0x4E63,
    data3: 0x4CA4,
    data4: [0xAA, 0x85, 0x1E, 0x50, 0xF3, 0x21, 0xF6, 0xBF],
};
const NV_ENC_CODEC_HEVC_GUID: Guid = Guid {
    data1: 0x790C_DC88,
    data2: 0x4522,
    data3: 0x4D7B,
    data4: [0x94, 0x25, 0xBD, 0xA9, 0x97, 0x5F, 0x76, 0x03],
};
const NV_ENC_CODEC_AV1_GUID: Guid = Guid {
    data1: 0x0A35_2289,
    data2: 0x0AA7,
    data3: 0x4759,
    data4: [0x86, 0x2D, 0x5D, 0x15, 0xCD, 0x16, 0xD2, 0x54],
};
const NV_ENC_PRESET_P4_GUID: Guid = Guid {
    data1: 0x90A7_B826,
    data2: 0xDF06,
    data3: 0x4862,
    data4: [0xB9, 0xD2, 0xCD, 0x6D, 0x73, 0xA0, 0x86, 0x81],
};

const NVENCAPI_MAJOR_VERSION: u32 = 12;
const NVENCAPI_MINOR_VERSION: u32 = 0;
const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
const fn nvenc_struct_ver(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}
/// NVENC SDK 12 extended struct version macro (`NVENCAPI_STRUCT_VERSION(ver) | (1u << 31)`).
const fn nvenc_struct_ver_ext(ver: u32) -> u32 {
    nvenc_struct_ver(ver) | (1u32 << 31)
}

const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x02;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x04;
const NV_ENC_PIC_FLAG_EOS: u32 = 0x08;
const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
const NV_ENC_PARAMS_RC_VBR: u32 = 0x01;
const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 0x01;

#[repr(C)]
struct NvEncOpenEncodeSessionExParams {
    version: u32,
    device_type: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    api_version: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncInitializeParams {
    version: u32,
    encode_guid: Guid,
    preset_guid: Guid,
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    enable_encode_async: u32,
    enable_ptd: u32,
    flags: u32,
    priv_data_size: u32,
    priv_data: *mut c_void,
    encode_config: *mut c_void,
    max_encode_width: u32,
    max_encode_height: u32,
    max_me_hint_counts_per_block: [u64; 2],
    tuning_info: u32,
    buffer_format: u32,
    reserved: [u32; 287],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncCreateInputBuffer {
    version: u32,
    width: u32,
    height: u32,
    memory_heap: u32,
    buffer_fmt: u32,
    reserved: u32,
    input_buffer: *mut c_void,
    p_reserved: *mut c_void,
    reserved1: [u32; 57],
    reserved2: [*mut c_void; 63],
}

#[repr(C)]
struct NvEncCreateBitstreamBuffer {
    version: u32,
    size: u32,
    memory_heap: u32,
    reserved: u32,
    bitstream_buffer: *mut c_void,
    bitstream_buffer_ptr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncLockInputBuffer {
    version: u32,
    flags: u32,
    input_buffer: *mut c_void,
    buffer_data_ptr: *mut c_void,
    pitch: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncQp {
    qp_inter_p: u32,
    qp_inter_b: u32,
    qp_intra: u32,
}

#[repr(C)]
struct NvEncRcParams {
    version: u32,
    rate_control_mode: u32,
    const_qp: NvEncQp,
    average_bit_rate: u32,
    max_bit_rate: u32,
    vbv_buffer_size: u32,
    vbv_initial_delay: u32,
    flags_bitfield: u32,
    min_qp: NvEncQp,
    max_qp: NvEncQp,
    initial_rc_qp: NvEncQp,
    temporal_layer_idx_mask: u32,
    temporal_layer_qp: [u8; 8],
    target_quality: u8,
    target_quality_lsb: u8,
    lookahead_depth: u16,
    low_delay_key_frame_scale: u8,
    y_dc_qp_index_offset: i8,
    u_dc_qp_index_offset: i8,
    v_dc_qp_index_offset: i8,
    qp_map_mode: u32,
    multi_pass: u32,
    alpha_layer_bitrate_ratio: u32,
    cb_qp_index_offset: i8,
    cr_qp_index_offset: i8,
    reserved2: u16,
    reserved: [u32; 4],
}

#[repr(C)]
struct NvEncConfig {
    version: u32,
    profile_guid: Guid,
    gop_length: u32,
    frame_interval_p: i32,
    mono_chrome_encoding: u32,
    frame_field_mode: u32,
    mv_precision: u32,
    rc_params: NvEncRcParams,
    encode_codec_config: [u32; 320],
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncPresetConfig {
    version: u32,
    preset_cfg: NvEncConfig,
    reserved1: [u32; 255],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncPicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    input_pitch: u32,
    encode_pic_flags: u32,
    frame_idx: u32,
    input_time_stamp: u64,
    input_duration: u64,
    input_buffer: *mut c_void,
    output_bitstream: *mut c_void,
    completion_event: *mut c_void,
    buffer_fmt: u32,
    picture_struct: u32,
    picture_type: u32,
    // Exact 64-bit size of `NV_ENC_CODEC_PIC_PARAMS` in SDK 12.0 (1568 bytes, 8-byte aligned).
    codec_pic_params: [u64; 196],
    me_hint_counts_per_block: [u64; 2],
    me_external_hints: *mut c_void,
    reserved1: [u32; 6],
    reserved2: [*mut c_void; 2],
    qp_delta_map: *mut i8,
    qp_delta_map_size: u32,
    reserved_bit_fields: u32,
    me_hint_ref_pic_dist: [u16; 2],
    alpha_buffer: *mut c_void,
    me_external_sb_hints: *mut c_void,
    me_sb_hints_count: u32,
    reserved3: [u32; 285],
    reserved4: [*mut c_void; 58],
}

#[repr(C)]
struct NvEncLockBitstream {
    version: u32,
    flags: u32,
    output_bitstream: *mut c_void,
    slice_offsets: *mut u32,
    frame_idx: u32,
    hw_encode_status: u32,
    num_slices: u32,
    bitstream_size_in_bytes: u32,
    output_time_stamp: u64,
    output_duration: u64,
    bitstream_buffer_ptr: *mut c_void,
    picture_type: u32,
    picture_struct: u32,
    frame_avg_qp: u32,
    frame_satd: u32,
    ltr_frame_idx: u32,
    ltr_frame_bitmap: u32,
    temporal_id: u32,
    reserved: [u32; 12],
    intra_mb_count: u32,
    inter_mb_count: u32,
    average_mv_x: i32,
    average_mv_y: i32,
    alpha_layer_size_in_bytes: u32,
    reserved1: [u32; 218],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
struct NvEncSequenceParamPayload {
    version: u32,
    in_buffer_size: u32,
    sps_id: u32,
    pps_id: u32,
    spspps_buffer: *mut c_void,
    out_spspps_payload_size: *mut u32,
    reserved: [u32; 250],
    reserved2: [*mut c_void; 64],
}

type FnNvEncOpenSessionEx =
    unsafe extern "C" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> c_int;
type FnNvEncGetEncodeGuidCount = unsafe extern "C" fn(*mut c_void, *mut u32) -> c_int;
type FnNvEncGetEncodeGuids = unsafe extern "C" fn(*mut c_void, *mut Guid, u32, *mut u32) -> c_int;
type FnNvEncInitializeEncoder =
    unsafe extern "C" fn(*mut c_void, *mut NvEncInitializeParams) -> c_int;
type FnNvEncCreateInputBuffer =
    unsafe extern "C" fn(*mut c_void, *mut NvEncCreateInputBuffer) -> c_int;
type FnNvEncDestroyInputBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnNvEncCreateBitstreamBuffer =
    unsafe extern "C" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> c_int;
type FnNvEncDestroyBitstreamBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnNvEncEncodePicture = unsafe extern "C" fn(*mut c_void, *mut NvEncPicParams) -> c_int;
type FnNvEncLockBitstream = unsafe extern "C" fn(*mut c_void, *mut NvEncLockBitstream) -> c_int;
type FnNvEncUnlockBitstream = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnNvEncLockInputBuffer = unsafe extern "C" fn(*mut c_void, *mut NvEncLockInputBuffer) -> c_int;
type FnNvEncUnlockInputBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnNvEncGetSequenceParams =
    unsafe extern "C" fn(*mut c_void, *mut NvEncSequenceParamPayload) -> c_int;
type FnNvEncGetEncodePresetConfigEx =
    unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut NvEncPresetConfig) -> c_int;
type FnNvEncDestroyEncoder = unsafe extern "C" fn(*mut c_void) -> c_int;

#[repr(C)]
struct NvEncodeApiFunctionList {
    version: u32,
    reserved: u32,
    nv_enc_open_encode_session: *const c_void,
    nv_enc_get_encode_guid_count: Option<FnNvEncGetEncodeGuidCount>,
    nv_enc_get_encode_profile_guid_count: *const c_void,
    nv_enc_get_encode_profile_guids: *const c_void,
    nv_enc_get_encode_guids: Option<FnNvEncGetEncodeGuids>,
    nv_enc_get_input_format_count: *const c_void,
    nv_enc_get_input_formats: *const c_void,
    nv_enc_get_encode_caps: *const c_void,
    nv_enc_get_encode_preset_count: *const c_void,
    nv_enc_get_encode_preset_guids: *const c_void,
    nv_enc_get_encode_preset_config: *const c_void,
    nv_enc_initialize_encoder: Option<FnNvEncInitializeEncoder>,
    nv_enc_create_input_buffer: Option<FnNvEncCreateInputBuffer>,
    nv_enc_destroy_input_buffer: Option<FnNvEncDestroyInputBuffer>,
    nv_enc_create_bitstream_buffer: Option<FnNvEncCreateBitstreamBuffer>,
    nv_enc_destroy_bitstream_buffer: Option<FnNvEncDestroyBitstreamBuffer>,
    nv_enc_encode_picture: Option<FnNvEncEncodePicture>,
    nv_enc_lock_bitstream: Option<FnNvEncLockBitstream>,
    nv_enc_unlock_bitstream: Option<FnNvEncUnlockBitstream>,
    nv_enc_lock_input_buffer: Option<FnNvEncLockInputBuffer>,
    nv_enc_unlock_input_buffer: Option<FnNvEncUnlockInputBuffer>,
    nv_enc_get_encode_stats: *const c_void,
    nv_enc_get_sequence_params: Option<FnNvEncGetSequenceParams>,
    nv_enc_register_async_event: *const c_void,
    nv_enc_unregister_async_event: *const c_void,
    nv_enc_map_input_resource: *const c_void,
    nv_enc_unmap_input_resource: *const c_void,
    nv_enc_destroy_encoder: Option<FnNvEncDestroyEncoder>,
    nv_enc_invalidate_ref_frames: *const c_void,
    nv_enc_open_encode_session_ex: Option<FnNvEncOpenSessionEx>,
    nv_enc_register_resource: *const c_void,
    nv_enc_unregister_resource: *const c_void,
    nv_enc_reconfigure_encoder: *const c_void,
    reserved1: *const c_void,
    nv_enc_create_mv_buffer: *const c_void,
    nv_enc_destroy_mv_buffer: *const c_void,
    nv_enc_run_motion_estimation_only: *const c_void,
    nv_enc_get_last_error_string: *const c_void,
    nv_enc_set_io_cuda_streams: *const c_void,
    nv_enc_get_encode_preset_config_ex: Option<FnNvEncGetEncodePresetConfigEx>,
    nv_enc_get_sequence_param_ex: *const c_void,
    reserved_tail: [*const c_void; 277],
}

type FnNvEncodeApiCreateInstance = unsafe extern "C" fn(*mut NvEncodeApiFunctionList) -> c_int;
type FnCuInit = unsafe extern "C" fn(c_uint) -> c_int;
type FnCuDeviceGet = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type FnCuCtxCreate = unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> c_int;
type FnCuCtxDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;

struct NvencRuntime {
    _nvenc_lib: Library,
    _cuda_lib: Library,
    cu_ctx: *mut c_void,
    cu_ctx_destroy: FnCuCtxDestroy,
    fns: NvEncodeApiFunctionList,
}

impl NvencRuntime {
    fn load() -> Option<Self> {
        let cuda_lib = unsafe {
            Library::new("libcuda.so.1")
                .or_else(|_| Library::new("libcuda.so"))
                .ok()?
        };
        let nvenc_lib = unsafe {
            Library::new("libnvidia-encode.so.1")
                .or_else(|_| Library::new("libnvidia-encode.so"))
                .ok()?
        };

        unsafe {
            let cu_init: FnCuInit = *cuda_lib.get(b"cuInit\0").ok()?;
            let cu_device_get: FnCuDeviceGet = *cuda_lib.get(b"cuDeviceGet\0").ok()?;
            let cu_ctx_create: FnCuCtxCreate = *cuda_lib
                .get(b"cuCtxCreate_v2\0")
                .or_else(|_| cuda_lib.get(b"cuCtxCreate\0"))
                .ok()?;
            let cu_ctx_destroy: FnCuCtxDestroy = *cuda_lib
                .get(b"cuCtxDestroy_v2\0")
                .or_else(|_| cuda_lib.get(b"cuCtxDestroy\0"))
                .ok()?;
            let create_inst: FnNvEncodeApiCreateInstance =
                *nvenc_lib.get(b"NvEncodeAPICreateInstance\0").ok()?;

            if cu_init(0) != 0 {
                return None;
            }
            let mut dev: c_int = 0;
            if cu_device_get(&mut dev, 0) != 0 {
                return None;
            }
            let mut cu_ctx: *mut c_void = ptr::null_mut();
            if cu_ctx_create(&mut cu_ctx, 0, dev) != 0 || cu_ctx.is_null() {
                return None;
            }

            let mut fns: NvEncodeApiFunctionList = std::mem::zeroed();
            fns.version = nvenc_struct_ver(2);
            if create_inst(&mut fns) != 0 {
                let _ = cu_ctx_destroy(cu_ctx);
                return None;
            }

            Some(Self {
                _nvenc_lib: nvenc_lib,
                _cuda_lib: cuda_lib,
                cu_ctx,
                cu_ctx_destroy,
                fns,
            })
        }
    }

    fn open_session(&self) -> Option<*mut c_void> {
        let open_ex = self.fns.nv_enc_open_encode_session_ex?;
        let mut params: NvEncOpenEncodeSessionExParams = unsafe { std::mem::zeroed() };
        params.version = nvenc_struct_ver(1);
        params.device_type = NV_ENC_DEVICE_TYPE_CUDA;
        params.device = self.cu_ctx;
        params.api_version = NVENCAPI_VERSION;

        let mut encoder: *mut c_void = ptr::null_mut();
        let rc = unsafe { open_ex(&mut params, &mut encoder) };
        (rc == 0 && !encoder.is_null()).then_some(encoder)
    }
}

impl Drop for NvencRuntime {
    fn drop(&mut self) {
        if !self.cu_ctx.is_null() {
            unsafe {
                let _ = (self.cu_ctx_destroy)(self.cu_ctx);
            }
            self.cu_ctx = ptr::null_mut();
        }
    }
}

/// Honestly probes supported NVIDIA NVENC codec GUIDs directly from `libnvidia-encode.so.1`
/// (`nvEncGetEncodeGUIDs`) on an initialized CUDA context (never guesses from `/dev/nvidia0`).
pub fn probe_nvenc_encoders() -> Vec<EncoderCapability> {
    let Some(rt) = NvencRuntime::load() else {
        return Vec::new();
    };
    let Some(session) = rt.open_session() else {
        return Vec::new();
    };

    let mut caps = Vec::new();
    if let (Some(get_count), Some(get_guids)) = (
        rt.fns.nv_enc_get_encode_guid_count,
        rt.fns.nv_enc_get_encode_guids,
    ) {
        let mut count: u32 = 0;
        if unsafe { get_count(session, &mut count) } == 0 && count > 0 && count <= 64 {
            let mut guids = vec![Guid::default(); count as usize];
            let mut actual: u32 = 0;
            if unsafe { get_guids(session, guids.as_mut_ptr(), count, &mut actual) } == 0 {
                guids.truncate(actual as usize);
                for (guid, codec, name, hdr10) in [
                    (
                        NV_ENC_CODEC_H264_GUID,
                        VideoCodec::H264,
                        "NVIDIA NVENC H.264 (Linux)",
                        false,
                    ),
                    (
                        NV_ENC_CODEC_HEVC_GUID,
                        VideoCodec::Hevc,
                        "NVIDIA NVENC HEVC (Linux)",
                        true,
                    ),
                    (
                        NV_ENC_CODEC_AV1_GUID,
                        VideoCodec::Av1,
                        "NVIDIA NVENC AV1 (Linux)",
                        true,
                    ),
                ] {
                    if guids.contains(&guid) {
                        caps.push(EncoderCapability {
                            codec,
                            display_name: name.to_string(),
                            vendor: "NVIDIA".to_string(),
                            hardware_accelerated: true,
                            zero_copy_gpu: false,
                            supports_hdr10: hdr10,
                            max_width: 4096,
                            max_height: 2160,
                        });
                    }
                }
            }
        }
    }

    if let Some(destroy) = rt.fns.nv_enc_destroy_encoder {
        unsafe {
            let _ = destroy(session);
        }
    }
    caps
}

/// Real Linux NVIDIA NVENC hardware encoder driven directly through `libnvidia-encode.so.1`.
pub struct NvencVideoEncoder {
    rt: NvencRuntime,
    session: *mut c_void,
    input_buf: *mut c_void,
    bitstream_buf: *mut c_void,
    capability: EncoderCapability,
    track_config: VideoTrackConfig,
    width: u32,
    height: u32,
    default_dur_us: u32,
    frame_idx: u32,
}

unsafe impl Send for NvencVideoEncoder {}

impl NvencVideoEncoder {
    pub fn new(config: VideoEncoderConfig) -> EncodeResult<Self> {
        let rt = NvencRuntime::load().ok_or_else(|| {
            EncodeError::InitFailed("libcuda.so.1 / libnvidia-encode.so.1 not available".into())
        })?;
        let session = rt
            .open_session()
            .ok_or_else(|| EncodeError::InitFailed("nvEncOpenEncodeSessionEx failed".into()))?;

        let encode_guid = match config.codec {
            VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
            VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
        };
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = (config.fps_num.max(1) / config.fps_den.max(1)).max(1);
        let default_dur_us = (1_000_000 / fps).max(1);

        // Query preset base config and override bitrate, GOP, and zero-reorder-latency IPP mode.
        let mut preset_cfg: NvEncPresetConfig = unsafe { std::mem::zeroed() };
        preset_cfg.version = nvenc_struct_ver_ext(4);
        preset_cfg.preset_cfg.version = nvenc_struct_ver_ext(8);
        if let Some(get_preset_ex) = rt.fns.nv_enc_get_encode_preset_config_ex {
            let _ = unsafe {
                get_preset_ex(
                    session,
                    encode_guid,
                    NV_ENC_PRESET_P4_GUID,
                    NV_ENC_TUNING_INFO_LOW_LATENCY,
                    &mut preset_cfg,
                )
            };
        }
        preset_cfg.preset_cfg.version = nvenc_struct_ver_ext(8);
        preset_cfg.preset_cfg.gop_length = fps * config.keyframe_interval_secs.clamp(1, 5);
        preset_cfg.preset_cfg.frame_interval_p = 1; // IPP (zero B-frame reorder latency)
        preset_cfg.preset_cfg.frame_field_mode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
        preset_cfg.preset_cfg.rc_params.version = nvenc_struct_ver(1);
        // Constant bitrate would pad a still picture and fill the replay memory for nothing.
        preset_cfg.preset_cfg.rc_params.rate_control_mode = NV_ENC_PARAMS_RC_VBR;
        preset_cfg.preset_cfg.rc_params.average_bit_rate = config.bitrate_bps;
        preset_cfg.preset_cfg.rc_params.max_bit_rate = config.bitrate_bps / 2 * 3;
        preset_cfg.preset_cfg.rc_params.vbv_buffer_size = config.bitrate_bps;
        preset_cfg.preset_cfg.rc_params.vbv_initial_delay = config.bitrate_bps;

        let init_fn = rt
            .fns
            .nv_enc_initialize_encoder
            .ok_or_else(|| EncodeError::InitFailed("nvEncInitializeEncoder missing".into()))?;
        let mut init_params: NvEncInitializeParams = unsafe { std::mem::zeroed() };
        init_params.version = nvenc_struct_ver_ext(5);
        init_params.encode_guid = encode_guid;
        init_params.preset_guid = NV_ENC_PRESET_P4_GUID;
        init_params.encode_width = width;
        init_params.encode_height = height;
        init_params.dar_width = width;
        init_params.dar_height = height;
        init_params.frame_rate_num = fps;
        init_params.frame_rate_den = 1;
        init_params.enable_ptd = 1;
        init_params.encode_config = (&mut preset_cfg.preset_cfg as *mut NvEncConfig).cast();
        init_params.max_encode_width = width;
        init_params.max_encode_height = height;
        init_params.tuning_info = NV_ENC_TUNING_INFO_LOW_LATENCY;
        init_params.buffer_format = NV_ENC_BUFFER_FORMAT_NV12;

        let init_rc = unsafe { init_fn(session, &mut init_params) };
        if init_rc != 0 {
            if let Some(destroy) = rt.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(session);
                }
            }
            return Err(EncodeError::InitFailed(format!(
                "nvEncInitializeEncoder({:?}) failed ({init_rc})",
                config.codec
            )));
        }

        let create_in = rt
            .fns
            .nv_enc_create_input_buffer
            .ok_or_else(|| EncodeError::InitFailed("nvEncCreateInputBuffer missing".into()))?;
        let mut in_params: NvEncCreateInputBuffer = unsafe { std::mem::zeroed() };
        in_params.version = nvenc_struct_ver(1);
        in_params.width = width;
        in_params.height = height;
        in_params.buffer_fmt = NV_ENC_BUFFER_FORMAT_NV12;
        if unsafe { create_in(session, &mut in_params) } != 0 || in_params.input_buffer.is_null() {
            if let Some(destroy) = rt.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(session);
                }
            }
            return Err(EncodeError::InitFailed(
                "nvEncCreateInputBuffer failed".into(),
            ));
        }

        let create_bs = rt
            .fns
            .nv_enc_create_bitstream_buffer
            .ok_or_else(|| EncodeError::InitFailed("nvEncCreateBitstreamBuffer missing".into()))?;
        let mut bs_params: NvEncCreateBitstreamBuffer = unsafe { std::mem::zeroed() };
        bs_params.version = nvenc_struct_ver(1);
        if unsafe { create_bs(session, &mut bs_params) } != 0
            || bs_params.bitstream_buffer.is_null()
        {
            if let Some(d_in) = rt.fns.nv_enc_destroy_input_buffer {
                unsafe {
                    let _ = d_in(session, in_params.input_buffer);
                }
            }
            if let Some(destroy) = rt.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = destroy(session);
                }
            }
            return Err(EncodeError::InitFailed(
                "nvEncCreateBitstreamBuffer failed".into(),
            ));
        }

        let mut track_config = VideoTrackConfig::new_h264(width, height, fps, 1);
        track_config.codec = config.codec;
        track_config.color_space =
            if config.hdr_mode == HdrMode::PreserveHdr10 && config.codec != VideoCodec::H264 {
                ColorSpace::Hdr10PqRec2020
            } else {
                ColorSpace::SdrRec709
            };

        // Extract codec sequence headers immediately via nvEncGetSequenceParams.
        if let Some(get_seq) = rt.fns.nv_enc_get_sequence_params {
            let mut seq_buf = vec![0u8; 1024];
            let mut out_sz: u32 = 0;
            let mut payload: NvEncSequenceParamPayload = unsafe { std::mem::zeroed() };
            payload.version = nvenc_struct_ver(1);
            payload.in_buffer_size = seq_buf.len() as u32;
            payload.spspps_buffer = seq_buf.as_mut_ptr().cast();
            payload.out_spspps_payload_size = &mut out_sz;
            if unsafe { get_seq(session, &mut payload) } == 0 && out_sz > 0 {
                let slice = &seq_buf[..(out_sz as usize).min(seq_buf.len())];
                extract_annex_b_params(config.codec, slice, &mut track_config);
            }
        }

        let capability = EncoderCapability {
            codec: config.codec,
            display_name: format!("NVIDIA NVENC {:?} (Linux)", config.codec),
            vendor: "NVIDIA".to_string(),
            hardware_accelerated: true,
            zero_copy_gpu: false,
            supports_hdr10: matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1),
            max_width: 4096,
            max_height: 2160,
        };

        debug!(
            codec = ?config.codec,
            width,
            height,
            fps,
            "Initialized Linux NVIDIA NVENC hardware encoder"
        );

        Ok(Self {
            rt,
            session,
            input_buf: in_params.input_buffer,
            bitstream_buf: bs_params.bitstream_buffer,
            capability,
            track_config,
            width,
            height,
            default_dur_us,
            frame_idx: 0,
        })
    }
}

impl VideoEncoder for NvencVideoEncoder {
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
        let lock_in = self
            .rt
            .fns
            .nv_enc_lock_input_buffer
            .ok_or_else(|| EncodeError::EncodeFailed("nvEncLockInputBuffer missing".into()))?;
        let unlock_in =
            self.rt.fns.nv_enc_unlock_input_buffer.ok_or_else(|| {
                EncodeError::EncodeFailed("nvEncUnlockInputBuffer missing".into())
            })?;
        let encode_pic = self
            .rt
            .fns
            .nv_enc_encode_picture
            .ok_or_else(|| EncodeError::EncodeFailed("nvEncEncodePicture missing".into()))?;
        let lock_bs = self
            .rt
            .fns
            .nv_enc_lock_bitstream
            .ok_or_else(|| EncodeError::EncodeFailed("nvEncLockBitstream missing".into()))?;
        let unlock_bs = self
            .rt
            .fns
            .nv_enc_unlock_bitstream
            .ok_or_else(|| EncodeError::EncodeFailed("nvEncUnlockBitstream missing".into()))?;

        let mut lock_params: NvEncLockInputBuffer = unsafe { std::mem::zeroed() };
        lock_params.version = nvenc_struct_ver(1);
        lock_params.input_buffer = self.input_buf;
        if unsafe { lock_in(self.session, &mut lock_params) } != 0
            || lock_params.buffer_data_ptr.is_null()
        {
            return Err(EncodeError::EncodeFailed(
                "nvEncLockInputBuffer failed".into(),
            ));
        }

        let pitch = lock_params.pitch.max(self.width) as usize;
        let dst_y = lock_params.buffer_data_ptr.cast::<u8>();
        let dst_uv = unsafe { dst_y.add(pitch * (self.height as usize)) };
        let populated = match &frame.surface {
            FrameSurface::CpuBgra8 { data, stride } => {
                unsafe {
                    bgra_to_nv12(
                        data,
                        *stride as usize,
                        frame.width as usize,
                        frame.height as usize,
                        dst_y,
                        pitch,
                        dst_uv,
                        pitch,
                        self.width as usize,
                        self.height as usize,
                    );
                }
                true
            }
            FrameSurface::NativeGpu(any_arc) => {
                if let Some(gpu) = any_arc.downcast_ref::<LinuxGpuFrame>() {
                    if let Some(fd_ref) = gpu.dmabuf_fd.as_ref() {
                        unsafe {
                            mmap_dmabuf_bgra_to_nv12(
                                fd_ref.as_raw_fd(),
                                gpu.stride as usize,
                                gpu.width as usize,
                                gpu.height as usize,
                                dst_y,
                                pitch,
                                dst_uv,
                                pitch,
                                self.width as usize,
                                self.height as usize,
                            )
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        unsafe {
            let _ = unlock_in(self.session, self.input_buf);
        }
        if !populated {
            return Err(EncodeError::EncodeFailed(
                "NVENC could not map input frame into NV12 input buffer".into(),
            ));
        }

        let mut pic: NvEncPicParams = unsafe { std::mem::zeroed() };
        pic.version = nvenc_struct_ver_ext(6);
        pic.input_width = self.width;
        pic.input_height = self.height;
        pic.input_pitch = pitch as u32;
        pic.input_buffer = self.input_buf;
        pic.output_bitstream = self.bitstream_buf;
        pic.buffer_fmt = NV_ENC_BUFFER_FORMAT_NV12;
        pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
        pic.frame_idx = self.frame_idx;
        pic.input_time_stamp = frame.pts_us.max(0) as u64;
        pic.input_duration = u64::from(self.default_dur_us);
        if force_keyframe {
            pic.encode_pic_flags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let enc_rc = unsafe { encode_pic(self.session, &mut pic) };
        if enc_rc != 0 {
            return Err(EncodeError::EncodeFailed(format!(
                "nvEncEncodePicture failed ({enc_rc})"
            )));
        }

        let mut bs_lock: NvEncLockBitstream = unsafe { std::mem::zeroed() };
        bs_lock.version = nvenc_struct_ver(2);
        bs_lock.output_bitstream = self.bitstream_buf;
        if unsafe { lock_bs(self.session, &mut bs_lock) } != 0 {
            return Err(EncodeError::EncodeFailed(
                "nvEncLockBitstream failed".into(),
            ));
        }

        let mut out = Vec::new();
        if !bs_lock.bitstream_buffer_ptr.is_null() && bs_lock.bitstream_size_in_bytes > 0 {
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    bs_lock.bitstream_buffer_ptr.cast::<u8>(),
                    bs_lock.bitstream_size_in_bytes as usize,
                )
            };
            let is_kf = bs_lock.picture_type == NV_ENC_PIC_TYPE_IDR || force_keyframe;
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
                pts_us: bs_lock.output_time_stamp as i64,
                dts_us: bs_lock.output_time_stamp as i64,
                duration_us: self.default_dur_us,
                is_keyframe: is_kf,
                format,
                data: Bytes::copy_from_slice(bytes),
            });
        }
        unsafe {
            let _ = unlock_bs(self.session, self.bitstream_buf);
        }
        Ok(out)
    }

    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        if let Some(encode_pic) = self.rt.fns.nv_enc_encode_picture {
            let mut eos: NvEncPicParams = unsafe { std::mem::zeroed() };
            eos.version = nvenc_struct_ver_ext(6);
            eos.encode_pic_flags = NV_ENC_PIC_FLAG_EOS;
            let rc = unsafe { encode_pic(self.session, &mut eos) };
            if rc == 0 {
                if let (Some(lock_bs), Some(unlock_bs)) = (
                    self.rt.fns.nv_enc_lock_bitstream,
                    self.rt.fns.nv_enc_unlock_bitstream,
                ) {
                    let mut bs_lock: NvEncLockBitstream = unsafe { std::mem::zeroed() };
                    bs_lock.version = nvenc_struct_ver(2);
                    bs_lock.flags = 1; // doNotWait
                    bs_lock.output_bitstream = self.bitstream_buf;
                    if unsafe { lock_bs(self.session, &mut bs_lock) } == 0 {
                        if !bs_lock.bitstream_buffer_ptr.is_null()
                            && bs_lock.bitstream_size_in_bytes > 0
                        {
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    bs_lock.bitstream_buffer_ptr.cast::<u8>(),
                                    bs_lock.bitstream_size_in_bytes as usize,
                                )
                            };
                            let format = match self.track_config.codec {
                                VideoCodec::H264 | VideoCodec::Hevc => BitstreamFormat::AnnexB,
                                VideoCodec::Av1 => BitstreamFormat::Raw,
                            };
                            out.push(EncodedPacket {
                                track_id: 0,
                                media: MediaKind::Video,
                                pts_us: bs_lock.output_time_stamp as i64,
                                dts_us: bs_lock.output_time_stamp as i64,
                                duration_us: self.default_dur_us,
                                is_keyframe: bs_lock.picture_type == NV_ENC_PIC_TYPE_IDR,
                                format,
                                data: Bytes::copy_from_slice(bytes),
                            });
                        }
                        unsafe {
                            let _ = unlock_bs(self.session, self.bitstream_buf);
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

impl Drop for NvencVideoEncoder {
    fn drop(&mut self) {
        if !self.bitstream_buf.is_null() {
            if let Some(f) = self.rt.fns.nv_enc_destroy_bitstream_buffer {
                unsafe {
                    let _ = f(self.session, self.bitstream_buf);
                }
            }
            self.bitstream_buf = ptr::null_mut();
        }
        if !self.input_buf.is_null() {
            if let Some(f) = self.rt.fns.nv_enc_destroy_input_buffer {
                unsafe {
                    let _ = f(self.session, self.input_buf);
                }
            }
            self.input_buf = ptr::null_mut();
        }
        if !self.session.is_null() {
            if let Some(f) = self.rt.fns.nv_enc_destroy_encoder {
                unsafe {
                    let _ = f(self.session);
                }
            }
            self.session = ptr::null_mut();
        }
    }
}
