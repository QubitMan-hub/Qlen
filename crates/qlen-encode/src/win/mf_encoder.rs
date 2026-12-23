use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use qlen_capture::win::WinGpuFrame;
use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::{
    split_annex_b_nals, BitstreamFormat, ColorSpace, EncodedPacket, HdrMode, MediaKind, VideoCodec,
    VideoTrackConfig,
};
use tracing::{debug, warn};
use windows::core::{IUnknown, Interface};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_10, CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown,
    IMFTransform, MEError, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFSampleExtension_CleanPoint,
    MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoInterlace_Progressive, MFVideoPrimaries_BT2020,
    MFVideoPrimaries_BT709, MFVideoTransFunc_2084, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT2020_10, MFVideoTransferMatrix_BT709, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::GUID;

use super::gpu_convert::{CpuNv12Converter, GpuNv12Converter, NV12_POOL_SIZE};
use super::probe::{
    clamp_encoder_dimensions, codec_to_mf_subtype, detect_vendor, ensure_mf_started,
    enumerate_hw_activates, enumerate_sw_activates, friendly_name,
};
use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

enum Nv12InputPath {
    ZeroCopyGpu {
        _dxgi_manager: IMFDXGIDeviceManager,
        converter: Box<GpuNv12Converter>,
        /// The last captured picture and its converted copy. A screen that did not change needs no
        /// second conversion. Holding the picture keeps its address from being given to a new one.
        last: Option<(Arc<dyn Any + Send + Sync>, ID3D11Texture2D)>,
    },
    SoftwareStaging {
        converter: CpuNv12Converter,
        /// The picture `converter` holds now.
        last: Option<Arc<dyn Any + Send + Sync>>,
    },
}

/// Hardware encoders keep their threads and driver memory until they are told to shut down, also
/// when setting one up fails halfway.
struct MftShutdown {
    activate: IMFActivate,
    transform: IMFTransform,
}

impl Drop for MftShutdown {
    fn drop(&mut self) {
        unsafe {
            if let Ok(encoder) = self.transform.cast::<IMFShutdown>() {
                let _ = encoder.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// More pictures than any encoder looks ahead. A driver that still returns nothing is stuck.
const MAX_IN_FLIGHT: usize = 35;

/// Finds an output type the encoder takes and says if it is a 10-bit one. `set` gets 10 bits yes
/// or no, and colour tags yes or no: some drivers refuse types with colour tags.
fn negotiate_output<E>(
    want_10bit: bool,
    mut set: impl FnMut(bool, bool) -> Result<(), E>,
) -> Result<bool, E> {
    if want_10bit && (set(true, true).is_ok() || set(true, false).is_ok()) {
        return Ok(true);
    }
    set(false, true)
        .or_else(|_| set(false, false))
        .map(|()| false)
}

struct ActiveMftPipeline {
    _shutdown: MftShutdown,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    input_path: Nv12InputPath,
    mft_provides_samples: bool,
    output_buf_size: u32,
    pending_need_inputs: u32,
    is_async: bool,
    using_10bit_p010: bool,
    input_stream_id: u32,
    output_stream_id: u32,
    last_output_pts_us: Option<i64>,
    /// Times of the frames that went in and did not come out yet.
    in_flight: VecDeque<i64>,
    max_in_flight: usize,
}

/// Zero-copy Windows Media Foundation Hardware MFT encoder (Intel QSV / NVIDIA NVENC / AMD AMF)
/// with automatic adapter matching (Optimus) and built-in Windows Software H.264 MFT fallback
/// for PCs without hardware encoders (VMs, RDP, MX-series, RX 6400/6500 XT).
pub struct WinMfVideoEncoder {
    config: VideoEncoderConfig,
    hw_activates: Vec<IMFActivate>,
    sw_activates: Vec<IMFActivate>,
    capability: EncoderCapability,
    track_config: VideoTrackConfig,
    pipeline: Option<ActiveMftPipeline>,
    default_frame_duration_hns: i64,
    frames_submitted: u64,
}

// SAFETY: `WinMfVideoEncoder` is owned and driven exclusively via `&mut self` on the encoder thread,
// with COM initialized MTA and D3D11 multithread protection enabled.
unsafe impl Send for WinMfVideoEncoder {}

impl WinMfVideoEncoder {
    pub fn new(config: VideoEncoderConfig) -> EncodeResult<Self> {
        ensure_mf_started()?;
        let hw_activates = enumerate_hw_activates(config.codec)?;
        let sw_activates = if config.codec == VideoCodec::H264 {
            enumerate_sw_activates(VideoCodec::H264).unwrap_or_default()
        } else {
            Vec::new()
        };

        if hw_activates.is_empty() && sw_activates.is_empty() {
            return Err(EncodeError::NoEncoderAvailable(config.codec));
        }

        let (display_name, vendor, hw_accel) = if let Some(first_hw) = hw_activates.first() {
            let name = friendly_name(first_hw)
                .unwrap_or_else(|| format!("Hardware {:?} MFT", config.codec));
            let v = detect_vendor(&name);
            (name, v, true)
        } else {
            let name = sw_activates
                .first()
                .and_then(friendly_name)
                .unwrap_or_else(|| "Windows Software H.264 MFT".to_string());
            (name, "Software".to_string(), false)
        };

        let capability = EncoderCapability {
            codec: config.codec,
            display_name,
            vendor,
            hardware_accelerated: hw_accel,
            zero_copy_gpu: hw_accel,
            supports_hdr10: hw_accel && matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1),
            max_width: 4096,
            max_height: 2160,
        };

        let (out_w, out_h) = clamp_encoder_dimensions(config.codec, config.width, config.height);
        let mut track_config =
            VideoTrackConfig::new_h264(out_w, out_h, config.fps_num.max(1), config.fps_den.max(1));
        track_config.codec = config.codec;
        track_config.color_space = ColorSpace::SdrRec709;

        let fps_num = i64::from(config.fps_num.max(1));
        let fps_den = i64::from(config.fps_den.max(1));
        let default_frame_duration_hns = (10_000_000i64 * fps_den) / fps_num;

        Ok(Self {
            config,
            hw_activates,
            sw_activates,
            capability,
            track_config,
            pipeline: None,
            default_frame_duration_hns,
            frames_submitted: 0,
        })
    }

    fn init_pipeline_for_frame(
        &mut self,
        gpu: &WinGpuFrame,
        src_w: u32,
        src_h: u32,
        src_color_space: ColorSpace,
    ) -> EncodeResult<()> {
        let (out_w, out_h) =
            clamp_encoder_dimensions(self.config.codec, self.config.width, self.config.height);
        let want_10bit_hdr = src_color_space.is_hdr()
            && self.config.hdr_mode == HdrMode::PreserveHdr10
            && matches!(self.config.codec, VideoCodec::Hevc | VideoCodec::Av1);
        if src_color_space.is_hdr() && self.config.hdr_mode == HdrMode::PreserveHdr10 {
            if want_10bit_hdr {
                tracing::info!(
                    codec = ?self.config.codec,
                    "HDR10 display detected; initializing native 10-bit PQ/BT.2020 P010 pipeline"
                );
            } else {
                tracing::info!(
                    "HDR10 display detected with 8-bit H.264; using GPU Rec.709 SDR tone-map (switch to HEVC/AV1 for 10-bit HDR10)"
                );
            }
        }

        // Order hardware activates to prefer the vendor matching the capture D3D11 adapter
        // (crucial on dual-GPU Optimus laptops so zero-copy D3D11 sharing hits the right GPU first).
        let adapter_vendor = detect_d3d11_adapter_vendor(&gpu.device);
        let mut hw_indices: Vec<usize> = (0..self.hw_activates.len()).collect();
        if let Some(target_vendor) = adapter_vendor {
            hw_indices.sort_by_key(|&i| {
                let name = friendly_name(&self.hw_activates[i]).unwrap_or_default();
                if detect_vendor(&name) == target_vendor {
                    0u8
                } else {
                    1u8
                }
            });
        }

        let mut last_err: Option<EncodeError> = None;

        // Diagnostic/test override (`QLEN_FORCE_SW_ENCODER=1`) allows deterministic live testing
        // of the Windows Software H.264 MFT + CPU NV12 fallback path on any machine or CI VM.
        let force_sw = std::env::var("QLEN_FORCE_SW_ENCODER")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        // 1. Try every Hardware MFT activate in priority order (unless software override is set).
        if !force_sw {
            for idx in hw_indices {
                let act = self.hw_activates[idx].clone();
                let name = friendly_name(&act)
                    .unwrap_or_else(|| format!("Hardware {:?} MFT", self.config.codec));
                match self.try_init_single_mft(
                    &act,
                    true,
                    want_10bit_hdr,
                    gpu,
                    src_w,
                    src_h,
                    out_w,
                    out_h,
                ) {
                    Ok(pipe) => {
                        self.capability.display_name = name.clone();
                        self.capability.vendor = detect_vendor(&name);
                        self.capability.hardware_accelerated = true;
                        self.capability.zero_copy_gpu = true;
                        self.pipeline = Some(pipe);
                        return Ok(());
                    }
                    Err(e) => {
                        warn!(encoder = %name, error = %e, "Hardware MFT init failed; trying next candidate");
                        last_err = Some(e);
                    }
                }
            }
        }

        // 2. Fallback to Software H.264 MFT (works on VMs, RDP, RX 6400/6500 XT, MX GPUs, basic drivers).
        for idx in 0..self.sw_activates.len() {
            let act = self.sw_activates[idx].clone();
            let name =
                friendly_name(&act).unwrap_or_else(|| "Windows Software H.264 MFT".to_string());
            match self.try_init_single_mft(&act, false, false, gpu, src_w, src_h, out_w, out_h) {
                Ok(pipe) => {
                    warn!(
                        encoder = %name,
                        "Fell back to Windows Software H.264 MFT (no compatible hardware encoder available)"
                    );
                    self.capability.display_name = name;
                    self.capability.vendor = "Software".to_string();
                    self.capability.hardware_accelerated = false;
                    self.capability.zero_copy_gpu = false;
                    self.capability.supports_hdr10 = false;
                    self.pipeline = Some(pipe);
                    return Ok(());
                }
                Err(e) => {
                    warn!(encoder = %name, error = %e, "Software MFT init failed");
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or(EncodeError::NoEncoderAvailable(self.config.codec)))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_init_single_mft(
        &mut self,
        activate: &IMFActivate,
        use_hardware_d3d: bool,
        want_10bit_hdr: bool,
        gpu: &WinGpuFrame,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> EncodeResult<ActiveMftPipeline> {
        // A candidate that failed before may have chosen HDR.
        self.track_config.color_space = ColorSpace::SdrRec709;
        let transform: IMFTransform = unsafe {
            activate
                .ActivateObject()
                .map_err(|e| EncodeError::InitFailed(format!("ActivateObject(MFT) failed: {e}")))?
        };
        let shutdown = MftShutdown {
            activate: activate.clone(),
            transform: transform.clone(),
        };

        // Check if this MFT is asynchronous (Intel QSV, NVENC, AMF all are!) and unlock it.
        let is_async = unsafe {
            transform
                .GetAttributes()
                .ok()
                .and_then(|attrs| attrs.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                .unwrap_or(0)
                != 0
        };
        if is_async {
            let attrs = unsafe {
                transform.GetAttributes().map_err(|e| {
                    EncodeError::InitFailed(format!("MFT GetAttributes failed: {e}"))
                })?
            };
            unsafe {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| {
                        EncodeError::InitFailed(format!("MF_TRANSFORM_ASYNC_UNLOCK failed: {e}"))
                    })?;
            }
        }

        // Bind the capture stream's exact ID3D11Device BEFORE setting media types (HW path only).
        let dxgi_manager_opt = if use_hardware_d3d {
            let mut reset_token: u32 = 0;
            let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager).map_err(|e| {
                    EncodeError::InitFailed(format!("MFCreateDXGIDeviceManager failed: {e}"))
                })?;
            }
            let dxgi_manager = dxgi_manager
                .ok_or_else(|| EncodeError::InitFailed("null DXGIDeviceManager".into()))?;
            let dev_unk: IUnknown = gpu.device.cast().map_err(|e| {
                EncodeError::InitFailed(format!("ID3D11Device->IUnknown failed: {e}"))
            })?;
            unsafe {
                dxgi_manager
                    .ResetDevice(&dev_unk, reset_token)
                    .map_err(|e| EncodeError::InitFailed(format!("ResetDevice failed: {e}")))?;
                let mgr_unk: IUnknown = dxgi_manager.cast().map_err(|e| {
                    EncodeError::InitFailed(format!("DXGIDeviceManager->IUnknown failed: {e}"))
                })?;
                // If a HW MFT rejects our D3D11 device (e.g. Optimus mismatch where NVIDIA MFT
                // refuses Intel D3D11 device), fail this candidate so we try the matching GPU MFT
                // or clean software fallback instead of crashing later on ProcessInput.
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_unk.as_raw() as usize)
                    .map_err(|e| {
                        EncodeError::InitFailed(format!(
                            "MFT_MESSAGE_SET_D3D_MANAGER rejected D3D11 device: {e}"
                        ))
                    })?;
            }
            Some(dxgi_manager)
        } else {
            None
        };

        // Query stream IDs (usually 0/0, but querying handles vendor quirks safely).
        let (input_stream_id, output_stream_id) = unsafe {
            let mut in_id = 0u32;
            let mut out_id = 0u32;
            if transform
                .GetStreamIDs(
                    std::slice::from_mut(&mut in_id),
                    std::slice::from_mut(&mut out_id),
                )
                .is_ok()
            {
                (in_id, out_id)
            } else {
                (0, 0)
            }
        };

        // Configure output compressed media type first (MF encoder requirement).
        let out_mt = unsafe {
            MFCreateMediaType().map_err(|e| {
                EncodeError::InitFailed(format!("MFCreateMediaType(out) failed: {e}"))
            })?
        };
        let frame_size = pack_u32_pair(out_w, out_h);
        let frame_rate = pack_u32_pair(self.config.fps_num.max(1), self.config.fps_den.max(1));
        let par = pack_u32_pair(1, 1);

        // Written into the stream itself (VUI), for players that ignore the tags of the MP4.
        // `None` removes them again, for drivers that refuse types with colour tags.
        let tag_colors = |mt: &IMFMediaType, hdr: Option<bool>| {
            let (primaries, transfer, matrix) = if hdr == Some(true) {
                (
                    MFVideoPrimaries_BT2020.0,
                    MFVideoTransFunc_2084.0,
                    MFVideoTransferMatrix_BT2020_10.0,
                )
            } else {
                (
                    MFVideoPrimaries_BT709.0,
                    MFVideoTransFunc_709.0,
                    MFVideoTransferMatrix_BT709.0,
                )
            };
            for (key, value) in [
                (&MF_MT_VIDEO_PRIMARIES, primaries),
                (&MF_MT_TRANSFER_FUNCTION, transfer),
                (&MF_MT_YUV_MATRIX, matrix),
                (&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
            ] {
                let _ = unsafe {
                    match hdr {
                        Some(_) => mt.SetUINT32(key, value as u32),
                        None => mt.DeleteItem(key),
                    }
                };
            }
        };
        unsafe {
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(mf_err("out major"))?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &codec_to_mf_subtype(self.config.codec))
                .map_err(mf_err("out subtype"))?;
            out_mt
                .SetUINT32(&MF_MT_AVG_BITRATE, self.config.bitrate_bps)
                .map_err(mf_err("out bitrate"))?;
            out_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(mf_err("out interlace"))?;
            out_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(mf_err("out frame size"))?;
            out_mt
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(mf_err("out frame rate"))?;
            out_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
                .map_err(mf_err("out par"))?;
            if self.config.codec == VideoCodec::H264 {
                // Hardware MFTs prefer High profile (fallback Main -> default).
                // Software H.264 MFT uses Baseline profile so B-frame reordering is mathematically
                // impossible and CPU load stays minimal.
                let preferred = if use_hardware_d3d {
                    eAVEncH264VProfile_High.0 as u32
                } else {
                    eAVEncH264VProfile_Base.0 as u32
                };
                tag_colors(&out_mt, Some(false));
                let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, preferred);
                if transform
                    .SetOutputType(output_stream_id, &out_mt, 0)
                    .is_err()
                {
                    let _ =
                        out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
                    if transform
                        .SetOutputType(output_stream_id, &out_mt, 0)
                        .is_err()
                    {
                        let _ = out_mt.DeleteItem(&MF_MT_MPEG2_PROFILE);
                        tag_colors(&out_mt, None);
                        transform
                            .SetOutputType(output_stream_id, &out_mt, 0)
                            .map_err(mf_err("SetOutputType"))?;
                    }
                }
            }
        }
        // HEVC and AV1. Their encoders may have no 10 bits: the file then holds SDR.
        let set_output = |ten_bit: bool, tagged: bool| unsafe {
            if ten_bit && self.config.codec == VideoCodec::Hevc {
                let profile = eAVEncH265VProfile_Main_420_10.0 as u32;
                let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
            } else {
                let _ = out_mt.DeleteItem(&MF_MT_MPEG2_PROFILE);
            }
            tag_colors(&out_mt, tagged.then_some(ten_bit));
            transform.SetOutputType(output_stream_id, &out_mt, 0)
        };
        let ten_bit_output = self.config.codec != VideoCodec::H264
            && negotiate_output(want_10bit_hdr, set_output).map_err(mf_err("SetOutputType"))?;

        // Configure input uncompressed media type (NV12).
        let in_mt = unsafe {
            MFCreateMediaType().map_err(|e| {
                EncodeError::InitFailed(format!("MFCreateMediaType(in) failed: {e}"))
            })?
        };
        let mut using_10bit_p010 = false;
        unsafe {
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(mf_err("in major"))?;
            in_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(mf_err("in interlace"))?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(mf_err("in frame size"))?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(mf_err("in frame rate"))?;
            in_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
                .map_err(mf_err("in par"))?;

            if ten_bit_output {
                let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_P010);
                using_10bit_p010 = [Some(true), None].into_iter().any(|tags| {
                    tag_colors(&in_mt, tags);
                    transform.SetInputType(input_stream_id, &in_mt, 0).is_ok()
                });
                if using_10bit_p010 {
                    self.track_config.color_space = ColorSpace::Hdr10PqRec2020;
                } else {
                    negotiate_output(false, set_output).map_err(mf_err("SetOutputType(SDR)"))?;
                }
            }
            if !using_10bit_p010 {
                in_mt
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                    .map_err(mf_err("in subtype NV12"))?;
                tag_colors(&in_mt, Some(false));
                if transform.SetInputType(input_stream_id, &in_mt, 0).is_err() {
                    tag_colors(&in_mt, None);
                    transform
                        .SetInputType(input_stream_id, &in_mt, 0)
                        .map_err(mf_err("SetInputType(NV12)"))?;
                }
            }
        }

        // No B-frames, so packets come out in display order, and regular IDR keyframes.
        let codec_api = transform.cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            let gop_frames = (self.config.fps_num.max(1) / self.config.fps_den.max(1))
                .saturating_mul(self.config.keyframe_interval_secs.max(1))
                .max(15);
            // Constant bitrate pads a still picture with 10 times the data it needs, all of it in
            // the replay memory. In motion both score the same, and peaks give scene cuts room.
            if !set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
            ) {
                set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                );
            }
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonMeanBitRate,
                self.config.bitrate_bps,
            );
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonMaxBitRate,
                self.config.bitrate_bps / 2 * 3,
            );
            if self.config.codec == VideoCodec::H264 && use_hardware_d3d {
                set_codec_bool(api, &CODECAPI_AVEncH264CABACEnable, true);
            }
            set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, gop_frames);
            set_codec_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            // Low latency lets a hardware encoder hold only one frame. Whenever a game keeps the GPU
            // busy, the capture then waits for it and drops frames.
            if !use_hardware_d3d {
                set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
            }
        }

        // Extract optional sequence header (SPS/PPS) if encoder already exposes it on output type.
        extract_sequence_header_from_mft(
            &transform,
            output_stream_id,
            self.config.codec,
            &mut self.track_config,
        );

        let stream_info = unsafe {
            transform
                .GetOutputStreamInfo(output_stream_id)
                .map_err(mf_err("GetOutputStreamInfo"))?
        };
        let provides_mask =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_samples = (stream_info.dwFlags & provides_mask) != 0;
        let output_buf_size = stream_info.cbSize.max(512 * 1024);

        let event_gen = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(mf_err("QI IMFMediaEventGenerator"))?,
            )
        } else {
            None
        };

        let input_path = if let Some(dxgi_manager) = dxgi_manager_opt {
            let converter = GpuNv12Converter::new(
                gpu.device.clone(),
                gpu.context.clone(),
                (src_w, src_h),
                (out_w, out_h),
                using_10bit_p010,
                NV12_POOL_SIZE,
            )?;
            Nv12InputPath::ZeroCopyGpu {
                _dxgi_manager: dxgi_manager,
                converter: Box::new(converter),
                last: None,
            }
        } else {
            Nv12InputPath::SoftwareStaging {
                converter: CpuNv12Converter::new(
                    gpu.device.clone(),
                    gpu.context.clone(),
                    out_w,
                    out_h,
                ),
                last: None,
            }
        };

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(
            hardware = use_hardware_d3d,
            async_mft = is_async,
            provides_samples = mft_provides_samples,
            width = out_w,
            height = out_h,
            "Initialized Windows Media Foundation MFT pipeline"
        );

        Ok(ActiveMftPipeline {
            _shutdown: shutdown,
            transform,
            codec_api,
            event_gen,
            input_path,
            mft_provides_samples,
            output_buf_size,
            pending_need_inputs: 0,
            is_async,
            using_10bit_p010,
            input_stream_id,
            output_stream_id,
            last_output_pts_us: None,
            in_flight: VecDeque::new(),
            max_in_flight: NV12_POOL_SIZE - 1,
        })
    }
}

impl VideoEncoder for WinMfVideoEncoder {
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
        let (picture, gpu_frame) = match &frame.surface {
            FrameSurface::NativeGpu(any_arc) => {
                let gpu_frame = any_arc.downcast_ref::<WinGpuFrame>().ok_or_else(|| {
                    EncodeError::EncodeFailed("NativeGpu surface is not a WinGpuFrame".into())
                })?;
                (any_arc, gpu_frame)
            }
            FrameSurface::CpuBgra8 { .. } => {
                return Err(EncodeError::EncodeFailed(
                    "WinMfVideoEncoder requires zero-copy NativeGpu WinGpuFrame".into(),
                ));
            }
        };

        if self.pipeline.is_none() {
            self.init_pipeline_for_frame(gpu_frame, frame.width, frame.height, frame.color_space)?;
        }

        let pipe = self
            .pipeline
            .as_mut()
            .ok_or_else(|| EncodeError::EncodeFailed("pipeline uninitialized".into()))?;

        let mut emitted = Vec::new();
        let codec = self.config.codec;
        let default_dur_us = (self.default_frame_duration_hns / 10).max(1) as u32;

        if pipe.is_async {
            // Wait up to 150 ms for the MFT to request input (non-blocking poll prevents TDR deadlocks).
            let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
            // A picture must not be drawn over while the encoder still reads it.
            while pipe.pending_need_inputs == 0 || pipe.in_flight.len() >= pipe.max_in_flight {
                let ev_opt = {
                    let ev_gen = pipe.event_gen.as_ref().ok_or_else(|| {
                        EncodeError::EncodeFailed("missing event generator".into())
                    })?;
                    unsafe {
                        ev_gen
                            .GetEvent(windows::Win32::Media::MediaFoundation::MF_EVENT_FLAG_NO_WAIT)
                    }
                };
                match ev_opt {
                    Ok(ev) => {
                        let ev_type = unsafe { ev.GetType().map_err(mf_err("Event::GetType"))? };
                        if ev_type == METransformNeedInput.0 as u32 {
                            pipe.pending_need_inputs += 1;
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            if let Some(pkt) = pull_mft_output(
                                pipe,
                                codec,
                                default_dur_us,
                                &mut self.track_config,
                            )? {
                                emitted.push(pkt);
                            }
                        } else if ev_type == MEError.0 as u32 {
                            let status = unsafe { ev.GetStatus().err() };
                            return Err(EncodeError::EncodeFailed(format!(
                                "Async MFT signaled MEError (GPU TDR / encoder fault): {status:?}"
                            )));
                        }
                    }
                    Err(_) => {
                        if std::time::Instant::now() >= wait_deadline {
                            if pipe.pending_need_inputs > 0
                                && pipe.last_output_pts_us.is_none()
                                && pipe.max_in_flight < MAX_IN_FLIGHT
                            {
                                // This encoder returns nothing before it has more frames.
                                pipe.max_in_flight += 4;
                                if let Nv12InputPath::ZeroCopyGpu { converter, .. } =
                                    &mut pipe.input_path
                                {
                                    converter.replace_pool(
                                        pipe.max_in_flight + 1,
                                        pipe.using_10bit_p010,
                                    )?;
                                }
                                break;
                            }
                            // This frame is dropped. The caller restarts an encoder that stays
                            // stuck.
                            if emitted.is_empty() {
                                return Err(EncodeError::EncodeFailed(
                                    "the encoder made no progress for 150 ms".into(),
                                ));
                            }
                            return Ok(emitted);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
            }
        }

        // 1. Convert BGRA8 / HDR RGBA16F -> NV12/P010 and build IMFSample (GPU zero-copy or SW staging).
        let effective_hdr_mode =
            if self.config.hdr_mode == HdrMode::PreserveHdr10 && !pipe.using_10bit_p010 {
                HdrMode::ToneMapSdr
            } else {
                self.config.hdr_mode
            };
        let pts_hns = frame.pts_us.saturating_mul(10);
        let sample = match &mut pipe.input_path {
            Nv12InputPath::ZeroCopyGpu {
                converter, last, ..
            } => {
                let nv12_tex = match last {
                    Some((same, converted)) if Arc::ptr_eq(same, picture) => converted.clone(),
                    _ => {
                        let converted = converter.convert_to_nv12(
                            &gpu_frame.texture,
                            frame.color_space,
                            effective_hdr_mode,
                            gpu_frame.crop_rect,
                        )?;
                        *last = Some((Arc::clone(picture), converted.clone()));
                        converted
                    }
                };
                create_dxgi_mf_sample(&nv12_tex, pts_hns, self.default_frame_duration_hns)?
            }
            Nv12InputPath::SoftwareStaging { converter, last } => {
                if !last.as_ref().is_some_and(|same| Arc::ptr_eq(same, picture)) {
                    *last = None;
                    converter.convert_to_nv12_bytes(&gpu_frame.texture, gpu_frame.crop_rect)?;
                    *last = Some(Arc::clone(picture));
                }
                create_memory_mf_sample(
                    converter.converted(),
                    pts_hns,
                    self.default_frame_duration_hns,
                )?
            }
        };

        // 3. Pump Async or Sync MFT cleanly.
        if pipe.is_async {
            if force_keyframe || self.frames_submitted == 0 {
                if let Some(api) = &pipe.codec_api {
                    set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                }
            }

            if pipe.pending_need_inputs > 0 {
                let in_res = unsafe {
                    pipe.transform
                        .ProcessInput(pipe.input_stream_id, &sample, 0)
                };
                match in_res {
                    Ok(()) => {
                        pipe.in_flight.push_back(frame.pts_us);
                        pipe.pending_need_inputs -= 1;
                        self.frames_submitted += 1;
                    }
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        // NVENC / AMF can momentarily report MF_E_NOTACCEPTING until queued output is drained.
                        if let Some(pkt) =
                            pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config)?
                        {
                            emitted.push(pkt);
                        }
                        match unsafe {
                            pipe.transform
                                .ProcessInput(pipe.input_stream_id, &sample, 0)
                        } {
                            Ok(()) => {
                                pipe.in_flight.push_back(frame.pts_us);
                                pipe.pending_need_inputs -= 1;
                                self.frames_submitted += 1;
                            }
                            // This frame is dropped. The caller restarts an encoder that stays
                            // stuck.
                            Err(e) if emitted.is_empty() => {
                                return Err(format_device_or_mf_err(
                                    "ProcessInput(async-retry)",
                                    e,
                                    &gpu_frame.device,
                                ));
                            }
                            Err(_) => {}
                        }
                    }
                    Err(e) => {
                        return Err(format_device_or_mf_err(
                            "ProcessInput(async)",
                            e,
                            &gpu_frame.device,
                        ));
                    }
                }
            }

            // Non-blocking drain of any already-ready events (output or next input credit).
            loop {
                let ev_opt = {
                    let ev_gen = pipe.event_gen.as_ref().ok_or_else(|| {
                        EncodeError::EncodeFailed("missing event generator".into())
                    })?;
                    unsafe {
                        ev_gen
                            .GetEvent(windows::Win32::Media::MediaFoundation::MF_EVENT_FLAG_NO_WAIT)
                    }
                };
                let Ok(ev) = ev_opt else {
                    break;
                };
                let ev_type = unsafe { ev.GetType().map_err(mf_err("Event::GetType"))? };
                if ev_type == METransformNeedInput.0 as u32 {
                    pipe.pending_need_inputs += 1;
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some(pkt) =
                        pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config)?
                    {
                        emitted.push(pkt);
                    }
                } else if ev_type == MEError.0 as u32 {
                    let status = unsafe { ev.GetStatus().err() };
                    return Err(EncodeError::EncodeFailed(format!(
                        "Async MFT signaled MEError (GPU TDR / encoder fault): {status:?}"
                    )));
                }
            }
        } else {
            if force_keyframe || self.frames_submitted == 0 {
                if let Some(api) = &pipe.codec_api {
                    set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                }
            }
            let in_res = unsafe {
                pipe.transform
                    .ProcessInput(pipe.input_stream_id, &sample, 0)
            };
            match in_res {
                Ok(()) => {
                    self.frames_submitted += 1;
                }
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Synchronous / Software MFTs require draining pending output before accepting more input.
                    while let Some(pkt) =
                        pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config)?
                    {
                        emitted.push(pkt);
                    }
                    unsafe {
                        pipe.transform
                            .ProcessInput(pipe.input_stream_id, &sample, 0)
                            .map_err(|err| {
                                format_device_or_mf_err(
                                    "ProcessInput(sync-retry)",
                                    err,
                                    &gpu_frame.device,
                                )
                            })?;
                    }
                    self.frames_submitted += 1;
                }
                Err(e) => {
                    return Err(format_device_or_mf_err(
                        "ProcessInput(sync)",
                        e,
                        &gpu_frame.device,
                    ));
                }
            }

            loop {
                match pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config) {
                    Ok(Some(pkt)) => emitted.push(pkt),
                    Ok(None) => break,
                    Err(e) => return Err(e),
                }
            }
        }

        // Capture SPS/PPS from first keyframe if MF didn't expose MF_MT_MPEG_SEQUENCE_HEADER up front.
        for pkt in &emitted {
            if pkt.is_keyframe && self.track_config.sps.is_empty() {
                extract_param_sets_into_config(codec, &pkt.data, &mut self.track_config);
            }
        }

        Ok(emitted)
    }

    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        let Some(pipe) = self.pipeline.as_mut() else {
            return Ok(Vec::new());
        };
        let codec = self.config.codec;
        let default_dur_us = (self.default_frame_duration_hns / 10).max(1) as u32;
        let mut emitted = Vec::new();

        unsafe {
            let _ = pipe
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = pipe.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if pipe.is_async {
            if pipe.event_gen.is_some() {
                let flush_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(500);
                for _ in 0..512 {
                    let ev_res = {
                        let Some(ev_gen) = pipe.event_gen.as_ref() else {
                            break;
                        };
                        unsafe {
                            ev_gen.GetEvent(
                                windows::Win32::Media::MediaFoundation::MF_EVENT_FLAG_NO_WAIT,
                            )
                        }
                    };
                    let ev = match ev_res {
                        Ok(e) => e,
                        Err(_) => {
                            if std::time::Instant::now() >= flush_deadline {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            continue;
                        }
                    };
                    let Ok(ev_type) = (unsafe { ev.GetType() }) else {
                        break;
                    };
                    if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) =
                            pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config)?
                        {
                            emitted.push(pkt);
                        }
                    } else if ev_type == METransformDrainComplete.0 as u32
                        || ev_type == MEError.0 as u32
                    {
                        break;
                    }
                }
            }
        } else {
            for _ in 0..128 {
                match pull_mft_output(pipe, codec, default_dur_us, &mut self.track_config)? {
                    Some(pkt) => emitted.push(pkt),
                    None => break,
                }
            }
        }

        for pkt in &emitted {
            if pkt.is_keyframe && self.track_config.sps.is_empty() {
                extract_param_sets_into_config(codec, &pkt.data, &mut self.track_config);
            }
        }

        Ok(emitted)
    }
}

fn create_dxgi_mf_sample(
    tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pts_hns: i64,
    dur_hns: i64,
) -> EncodeResult<IMFSample> {
    let tex_unk: IUnknown = tex
        .cast()
        .map_err(|e| EncodeError::EncodeFailed(format!("NV12->IUnknown failed: {e}")))?;
    let buffer = unsafe {
        MFCreateDXGISurfaceBuffer(&D3D11_TEXTURE2D_GUID, &tex_unk, 0, false)
            .map_err(mf_err("MFCreateDXGISurfaceBuffer"))?
    };
    let sample = unsafe { MFCreateSample().map_err(mf_err("MFCreateSample"))? };
    unsafe {
        sample.AddBuffer(&buffer).map_err(mf_err("AddBuffer"))?;
        sample
            .SetSampleTime(pts_hns)
            .map_err(mf_err("SetSampleTime"))?;
        sample
            .SetSampleDuration(dur_hns)
            .map_err(mf_err("SetSampleDuration"))?;
    }
    Ok(sample)
}

fn create_memory_mf_sample(
    nv12_bytes: &[u8],
    pts_hns: i64,
    dur_hns: i64,
) -> EncodeResult<IMFSample> {
    let buffer = unsafe {
        MFCreateMemoryBuffer(nv12_bytes.len() as u32).map_err(mf_err("MFCreateMemoryBuffer(in)"))?
    };
    unsafe {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(mf_err("Lock(in)"))?;
        std::ptr::copy_nonoverlapping(nv12_bytes.as_ptr(), ptr, nv12_bytes.len());
        buffer.Unlock().map_err(mf_err("Unlock(in)"))?;
        buffer
            .SetCurrentLength(nv12_bytes.len() as u32)
            .map_err(mf_err("SetCurrentLength(in)"))?;
    }
    let sample = unsafe { MFCreateSample().map_err(mf_err("MFCreateSample(in)"))? };
    unsafe {
        sample.AddBuffer(&buffer).map_err(mf_err("AddBuffer(in)"))?;
        sample
            .SetSampleTime(pts_hns)
            .map_err(mf_err("SetSampleTime(in)"))?;
        sample
            .SetSampleDuration(dur_hns)
            .map_err(mf_err("SetSampleDuration(in)"))?;
    }
    Ok(sample)
}

fn detect_d3d11_adapter_vendor(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
) -> Option<&'static str> {
    let dxgi_dev: IDXGIDevice = device.cast().ok()?;
    let adapter = unsafe { dxgi_dev.GetAdapter().ok()? };
    let desc = unsafe { adapter.GetDesc().ok()? };
    match desc.VendorId {
        0x10DE => Some("NVIDIA"),
        0x8086 => Some("Intel"),
        0x1002 | 0x1022 => Some("AMD"),
        0x5143 | 0x4D4F => Some("Qualcomm"),
        _ => None,
    }
}

fn extract_sequence_header_from_mft(
    transform: &IMFTransform,
    output_stream_id: u32,
    codec: VideoCodec,
    track_config: &mut VideoTrackConfig,
) {
    if let Ok(cur_out) = unsafe { transform.GetOutputCurrentType(output_stream_id) } {
        if let Ok(len) = unsafe { cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
            if len > 0 {
                let mut blob = vec![0u8; len as usize];
                if unsafe {
                    cur_out
                        .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                        .is_ok()
                } {
                    extract_param_sets_into_config(codec, &blob, track_config);
                }
            }
        }
    }
}

const D3D11_TEXTURE2D_GUID: GUID =
    <windows::Win32::Graphics::Direct3D11::ID3D11Texture2D as Interface>::IID;

fn pull_mft_output(
    pipe: &mut ActiveMftPipeline,
    codec: VideoCodec,
    default_dur_us: u32,
    track_config: &mut VideoTrackConfig,
) -> EncodeResult<Option<EncodedPacket>> {
    // Allow 1 immediate retry after MF_E_TRANSFORM_STREAM_CHANGE (common on AMD AMF & Intel QSV
    // on the very first output packet) so the first IDR keyframe is never dropped.
    let mut sample_opt = None;
    for attempt in 0..2 {
        let prealloc_sample = if pipe.mft_provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample().map_err(mf_err("MFCreateSample(out)"))? };
            let b = unsafe {
                MFCreateMemoryBuffer(pipe.output_buf_size)
                    .map_err(mf_err("MFCreateMemoryBuffer"))?
            };
            unsafe {
                s.AddBuffer(&b).map_err(mf_err("AddBuffer(out)"))?;
            }
            Some(s)
        };

        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: pipe.output_stream_id,
            pSample: std::mem::ManuallyDrop::new(prealloc_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status: u32 = 0;

        let res = unsafe {
            pipe.transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
        };

        // Always reclaim ManuallyDrop COM references so zero COM handles ever leak!
        let cur_sample = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
        let _events_opt = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

        match res {
            Ok(()) => {
                sample_opt = cur_sample;
                break;
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                return Ok(None);
            }
            // An async encoder that has no output yet. After a stream change Intel sends a new
            // event first, and the packet is read then.
            Err(err) if err.code() == E_UNEXPECTED && pipe.is_async => {
                return Ok(None);
            }
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE && attempt == 0 => {
                // Iterate available output types to select the subtype matching our requested codec
                // (prevents AMD AMF / Intel QSV from switching to an unexpected subtype at index 0).
                let wanted_subtype = codec_to_mf_subtype(codec);
                let mut chosen = None;
                let mut first = None;
                for idx in 0..16u32 {
                    let Ok(avail) = (unsafe {
                        pipe.transform
                            .GetOutputAvailableType(pipe.output_stream_id, idx)
                    }) else {
                        break;
                    };
                    if first.is_none() {
                        first = Some(avail.clone());
                    }
                    if unsafe { avail.GetGUID(&MF_MT_SUBTYPE).ok() } == Some(wanted_subtype) {
                        chosen = Some(avail);
                        break;
                    }
                }
                if let Some(new_type) = chosen.or(first) {
                    let _ = unsafe {
                        pipe.transform
                            .SetOutputType(pipe.output_stream_id, &new_type, 0)
                    };
                }
                if let Ok(info) =
                    unsafe { pipe.transform.GetOutputStreamInfo(pipe.output_stream_id) }
                {
                    let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                        as u32;
                    pipe.mft_provides_samples = (info.dwFlags & provides_mask) != 0;
                    pipe.output_buf_size = info.cbSize.max(512 * 1024);
                }
                extract_sequence_header_from_mft(
                    &pipe.transform,
                    pipe.output_stream_id,
                    codec,
                    track_config,
                );
                continue;
            }
            Err(err) => {
                return Err(EncodeError::EncodeFailed(format!(
                    "ProcessOutput failed: {err}"
                )));
            }
        }
    }

    let Some(sample) = sample_opt else {
        return Ok(None);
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
            .map_err(mf_err("IMFMediaBuffer::Lock"))?;
    }
    let data_vec = if !ptr.is_null() && cur_len > 0 {
        unsafe { std::slice::from_raw_parts(ptr, cur_len as usize).to_vec() }
    } else {
        Vec::new()
    };
    unsafe {
        let _ = media_buf.Unlock();
    }

    if data_vec.is_empty() {
        return Ok(None);
    }

    let raw_pts_us = unsafe { sample.GetSampleTime().unwrap_or(0) } / 10;
    let dur_us = {
        let hns = unsafe { sample.GetSampleDuration().unwrap_or(0) };
        if hns > 0 {
            (hns / 10).max(1) as u32
        } else {
            default_dur_us
        }
    };
    let pts_us = match pipe.last_output_pts_us {
        Some(prev) if raw_pts_us <= prev => prev.saturating_add(i64::from(dur_us.max(1))),
        _ => raw_pts_us,
    };
    pipe.last_output_pts_us = Some(pts_us);
    while pipe.in_flight.front().is_some_and(|&t| t <= pts_us) {
        pipe.in_flight.pop_front();
    }

    // Explicit keyframe flag directly from MF hardware encoder + IDR NAL verification.
    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } != 0;
    let is_keyframe = clean_point || bitstream_contains_idr(codec, &data_vec);
    let format = match codec {
        VideoCodec::H264 | VideoCodec::Hevc => BitstreamFormat::AnnexB,
        VideoCodec::Av1 => BitstreamFormat::Raw,
    };

    Ok(Some(EncodedPacket {
        track_id: 0,
        media: MediaKind::Video,
        pts_us,
        dts_us: pts_us,
        duration_us: dur_us,
        is_keyframe,
        format,
        data: Bytes::from(data_vec),
    }))
}

fn bitstream_contains_idr(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => split_annex_b_nals(data)
            .iter()
            .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5),
        VideoCodec::Hevc => split_annex_b_nals(data).iter().any(|nal| {
            if nal.len() < 2 {
                return false;
            }
            let t = (nal[0] >> 1) & 0x3F;
            t == 19 || t == 20 || t == 21
        }),
        VideoCodec::Av1 => false,
    }
}

fn extract_param_sets_into_config(codec: VideoCodec, data: &[u8], cfg: &mut VideoTrackConfig) {
    for nal in split_annex_b_nals(data) {
        if nal.is_empty() {
            continue;
        }
        match codec {
            VideoCodec::H264 => {
                let t = nal[0] & 0x1F;
                if t == 7 && cfg.sps.is_empty() {
                    cfg.sps.push(nal.to_vec());
                } else if t == 8 && cfg.pps.is_empty() {
                    cfg.pps.push(nal.to_vec());
                }
            }
            VideoCodec::Hevc if nal.len() >= 2 => {
                let t = (nal[0] >> 1) & 0x3F;
                if t == 32 && cfg.vps.is_empty() {
                    cfg.vps.push(nal.to_vec());
                } else if t == 33 && cfg.sps.is_empty() {
                    cfg.sps.push(nal.to_vec());
                } else if t == 34 && cfg.pps.is_empty() {
                    cfg.pps.push(nal.to_vec());
                }
            }
            _ => {}
        }
    }
}

/// False if this encoder does not know the setting.
fn set_codec_u32(api: &ICodecAPI, key: &GUID, val: u32) -> bool {
    let v = VARIANT::from(val);
    unsafe { api.SetValue(key, &v) }.is_ok()
}

fn set_codec_bool(api: &ICodecAPI, key: &GUID, val: bool) {
    let v = VARIANT::from(val);
    let _ = unsafe { api.SetValue(key, &v) };
}

fn pack_u32_pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn format_device_or_mf_err(
    ctx: &'static str,
    err: windows::core::Error,
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
) -> EncodeError {
    let removed = unsafe { device.GetDeviceRemovedReason() };
    if let Err(reason) = removed {
        return EncodeError::EncodeFailed(format!(
            "{ctx}: GPU driver reset / device removed ({reason}); original MF error: {err}"
        ));
    }
    EncodeError::EncodeFailed(format!("{ctx}: {err}"))
}

fn mf_err(ctx: &'static str) -> impl FnOnce(windows::core::Error) -> EncodeError {
    move |e| EncodeError::EncodeFailed(format!("{ctx}: {e}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use qlen_capture::win::{CropRect, WinGpuFrame};
    use qlen_core::{inspect_mp4, write_fast_start_mp4, PixelFormat};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    use super::*;

    #[test]
    fn an_encoder_without_ten_bits_or_colour_tags_still_starts() {
        // What each driver accepts, what the user wants, and what must come out.
        let run = |accepts: fn(bool, bool) -> bool, want_10bit| {
            let mut last = None;
            let result = negotiate_output(want_10bit, |ten_bit, tagged| {
                last = Some((ten_bit, tagged));
                accepts(ten_bit, tagged).then_some(()).ok_or(())
            });
            (result, last)
        };
        assert_eq!(run(|_, _| true, true), (Ok(true), Some((true, true))));
        assert_eq!(run(|_, _| true, false), (Ok(false), Some((false, true))));
        assert_eq!(run(|_, tags| !tags, true), (Ok(true), Some((true, false))));
        let eight_bit_only = |ten_bit: bool, _: bool| !ten_bit;
        assert_eq!(run(eight_bit_only, true), (Ok(false), Some((false, true))));
        let neither = |ten_bit: bool, tags: bool| !ten_bit && !tags;
        assert_eq!(run(neither, true), (Ok(false), Some((false, false))));
        assert_eq!(run(|_, _| false, true).0, Err(()));
    }

    fn create_warp_bgra_texture(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        seed: u8,
    ) -> ID3D11Texture2D {
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                pixels[idx] = (x as u8).wrapping_add(seed);
                pixels[idx + 1] = (y as u8).wrapping_add(seed.wrapping_mul(3));
                pixels[idx + 2] = seed.wrapping_mul(7);
                pixels[idx + 3] = 255;
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("CreateTexture2D(WARP BGRA)");
        }
        tex.expect("non-null texture")
    }

    #[test]
    fn software_h264_mft_fallback_encodes_warp_resize_and_crop_to_valid_mp4() {
        // Exercises the exact VM / RX 6400 / MX-series / no-HW-encoder path end-to-end:
        // WARP D3D11 -> CpuNv12Converter (with mid-stream resize & clamped Region crop) ->
        // Windows Software H.264 MFT -> fast-start MP4 verified by inspect_mp4().
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("WARP D3D11 device");
        }
        let device = device.expect("device");
        let context = context.expect("context");

        let mut enc = WinMfVideoEncoder::new(VideoEncoderConfig {
            width: 320,
            height: 180,
            fps_num: 30,
            fps_den: 1,
            codec: VideoCodec::H264,
            bitrate_bps: 1_500_000,
            keyframe_interval_secs: 1,
            hdr_mode: HdrMode::ToneMapSdr,
        })
        .expect("WinMfVideoEncoder::new");
        // Clear hardware activates in-memory so this test deterministically exercises the
        // software H.264 fallback without mutating process-global env vars.
        enc.hw_activates.clear();

        let mut packets = Vec::new();
        for i in 0..18u64 {
            // Mid-stream source texture resize + out-of-bounds crop clamp check at frame 9.
            let (src_w, src_h, crop) = if i < 9 {
                (320, 180, None)
            } else {
                (
                    400,
                    226,
                    Some(CropRect {
                        x: 20,
                        y: 10,
                        width: 500, // intentionally exceeds src_w to verify safe clamping
                        height: 300,
                    }),
                )
            };
            let tex = create_warp_bgra_texture(&device, src_w, src_h, (i * 11) as u8);
            let frame = CapturedFrame {
                pts_us: (i as i64) * 33_333,
                width: src_w,
                height: src_h,
                pixel_format: PixelFormat::Bgra8Unorm,
                color_space: ColorSpace::SdrRec709,
                surface: FrameSurface::NativeGpu(Arc::new(WinGpuFrame {
                    device: device.clone(),
                    context: context.clone(),
                    texture: tex,
                    crop_rect: crop,
                })),
            };
            let out = enc.encode(&frame, i == 0).expect("SW encode frame");
            packets.extend(out);
        }
        packets.extend(enc.flush().expect("SW flush"));

        assert!(!enc.capability().hardware_accelerated);
        assert!(!packets.is_empty(), "SW MFT must emit H.264 packets");
        assert!(
            packets.iter().any(|p| p.is_keyframe),
            "SW MFT must emit at least one IDR keyframe"
        );

        let vcfg = enc.track_config();
        let mut mp4_bytes = Vec::new();
        let mux =
            write_fast_start_mp4(&mut mp4_bytes, &vcfg, &[], &packets).expect("mux SW H.264 MP4");
        assert!(mux.video_samples >= 10);
        let inspected = inspect_mp4(&mp4_bytes).expect("inspect SW MP4");
        assert!(inspected.fast_start);
        assert_eq!(inspected.first_video_sync_sample, Some(1));
    }
}
