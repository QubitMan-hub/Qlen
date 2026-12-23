use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;

use bytes::Bytes;
use qlen_capture::mac::MacGpuFrame;
use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::{
    BitstreamFormat, ColorSpace, EncodedPacket, HdrMode, MediaKind, VideoCodec, VideoTrackConfig,
};

use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDataRef = *const c_void;
type VTCompressionSessionRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;

const K_CM_VIDEO_CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const K_CM_VIDEO_CODEC_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const K_CM_VIDEO_CODEC_AV1: u32 = u32::from_be_bytes(*b"av01");
const K_CF_NUMBER_SINT32_TYPE: i32 = 3;
const K_CF_NUMBER_FLOAT64_TYPE: i32 = 6;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    fn from_us(us: i64) -> Self {
        Self {
            value: us,
            timescale: 1_000_000,
            flags: 1, // kCMTimeFlags_Valid
            epoch: 0,
        }
    }

    /// `None` if the time is not known.
    fn to_us(self) -> Option<i64> {
        (self.timescale > 0)
            .then(|| (i128::from(self.value) * 1_000_000 / i128::from(self.timescale)) as i64)
    }

    fn invalid() -> Self {
        Self {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        }
    }
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main10_AutoLevel: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFTypeRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFTypeRef,
        output_callback: Option<
            extern "C" fn(
                output_callback_ref_con: *mut c_void,
                source_frame_ref_con: *mut c_void,
                status: OSStatus,
                info_flags: u32,
                sample_buffer: CMSampleBufferRef,
            ),
        >,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(
        session: VTCompressionSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_pts: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_2020: CFStringRef;
    static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CFStringRef;

    fn CMSampleBufferGetPresentationTimeStamp(sbuf: CMSampleBufferRef) -> CMTime;
    fn CMSampleBufferGetDuration(sbuf: CMSampleBufferRef) -> CMTime;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: CMSampleBufferRef,
        create_if_necessary: bool,
    ) -> CFArrayRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMFormatDescriptionGetExtension(
        desc: CMFormatDescriptionRef,
        extension_key: CFStringRef,
    ) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;

    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(allocator: CFTypeRef, the_type: i32, value_ptr: *const c_void)
        -> CFNumberRef;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external: bool,
    ) -> CFStringRef;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionaryContainsKey(dict: CFDictionaryRef, key: *const c_void) -> bool;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFDataGetBytePtr(data: CFDataRef) -> *const u8;
    fn CFDataGetLength(data: CFDataRef) -> isize;
}

fn create_hw_required_encoder_spec() -> CFDictionaryRef {
    unsafe {
        let keys = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
        ];
        let vals = [kCFBooleanTrue, kCFBooleanTrue];
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            2,
            (&kCFTypeDictionaryKeyCallBacks as *const u8).cast(),
            (&kCFTypeDictionaryValueCallBacks as *const u8).cast(),
        )
    }
}

struct VtCallbackState {
    packets: Vec<EncodedPacket>,
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    av1_config: Option<Vec<u8>>,
    codec: VideoCodec,
    default_dur_us: u32,
}

/// Probes genuinely available Apple VideoToolbox **hardware-accelerated** encoders
/// (`RequireHardwareAcceleratedVideoEncoder = true`) for H.264, HEVC 10-bit, and AV1.
pub fn probe_videotoolbox_encoders() -> EncodeResult<Vec<EncoderCapability>> {
    let mut caps = Vec::new();
    let hw_spec = create_hw_required_encoder_spec();

    for (codec, fourcc, name, hdr10) in [
        (
            VideoCodec::H264,
            K_CM_VIDEO_CODEC_H264,
            "Apple VideoToolbox H.264",
            false,
        ),
        (
            VideoCodec::Hevc,
            K_CM_VIDEO_CODEC_HEVC,
            "Apple VideoToolbox HEVC",
            true,
        ),
        (
            VideoCodec::Av1,
            K_CM_VIDEO_CODEC_AV1,
            "Apple VideoToolbox AV1",
            true,
        ),
    ] {
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        let st = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                1280,
                720,
                fourcc,
                hw_spec,
                ptr::null(),
                ptr::null(),
                None,
                ptr::null_mut(),
                &mut session,
            )
        };
        if st == 0 && !session.is_null() {
            unsafe {
                VTCompressionSessionInvalidate(session);
                CFRelease(session.cast());
            }
            caps.push(EncoderCapability {
                codec,
                display_name: name.to_string(),
                vendor: "Apple".to_string(),
                hardware_accelerated: true,
                zero_copy_gpu: true,
                supports_hdr10: hdr10,
                max_width: 4096,
                max_height: 2160,
            });
        }
    }

    if !hw_spec.is_null() {
        unsafe { CFRelease(hw_spec) };
    }
    Ok(caps)
}

/// Zero-copy Apple `VideoToolbox` hardware video encoder consuming `MacGpuFrame` (`CVPixelBuffer`)
/// with real parameter-set extraction for H.264 (`avcC`), HEVC (`hvcC` + 10-bit HDR10), and AV1 (`av1C`).
pub struct MacVtVideoEncoder {
    session: VTCompressionSessionRef,
    capability: EncoderCapability,
    track_config: VideoTrackConfig,
    cb_state: Box<Mutex<VtCallbackState>>,
    default_dur_us: u32,
}

// SAFETY: `MacVtVideoEncoder` is owned by a single encoder thread via `&mut self`.
unsafe impl Send for MacVtVideoEncoder {}

impl MacVtVideoEncoder {
    pub fn new(config: VideoEncoderConfig) -> EncodeResult<Self> {
        let codec_type = match config.codec {
            VideoCodec::H264 => K_CM_VIDEO_CODEC_H264,
            VideoCodec::Hevc => K_CM_VIDEO_CODEC_HEVC,
            VideoCodec::Av1 => K_CM_VIDEO_CODEC_AV1,
        };
        let width = (config.width & !1).max(16);
        let height = (config.height & !1).max(16);
        let fps = (config.fps_num.max(1) / config.fps_den.max(1)).max(1);
        let default_dur_us = (1_000_000 / fps).max(1);

        let cb_state = Box::new(Mutex::new(VtCallbackState {
            packets: Vec::new(),
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            av1_config: None,
            codec: config.codec,
            default_dur_us,
        }));
        let refcon = (cb_state.as_ref() as *const Mutex<VtCallbackState>) as *mut c_void;

        let hw_spec = create_hw_required_encoder_spec();
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                codec_type,
                hw_spec,
                ptr::null(),
                ptr::null(),
                Some(vt_output_callback),
                refcon,
                &mut session,
            )
        };
        if !hw_spec.is_null() {
            unsafe { CFRelease(hw_spec) };
        }
        if status != 0 || session.is_null() {
            return Err(EncodeError::InitFailed(format!(
                "VTCompressionSessionCreate(hardware {:?}) failed ({status})",
                config.codec
            )));
        }

        let want_hdr10 = config.hdr_mode == HdrMode::PreserveHdr10
            && matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1);

        unsafe {
            let _ =
                VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse,
            );

            let br = config.bitrate_bps as i32;
            let br_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&br as *const i32).cast(),
            );
            if !br_num.is_null() {
                let _ =
                    VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, br_num);
                CFRelease(br_num);
            }

            let gop = (fps * config.keyframe_interval_secs.max(1)) as i32;
            let gop_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&gop as *const i32).cast(),
            );
            if !gop_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    gop_num,
                );
                CFRelease(gop_num);
            }

            let fps_f = f64::from(fps);
            let fps_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_FLOAT64_TYPE,
                (&fps_f as *const f64).cast(),
            );
            if !fps_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ExpectedFrameRate,
                    fps_num,
                );
                CFRelease(fps_num);
            }

            // High profile is sharper than the default Main at the same bitrate.
            let profile = match config.codec {
                VideoCodec::H264 => Some(kVTProfileLevel_H264_High_AutoLevel),
                VideoCodec::Hevc if want_hdr10 => Some(kVTProfileLevel_HEVC_Main10_AutoLevel),
                _ => None,
            };
            if let Some(profile) = profile {
                let _ =
                    VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, profile);
            }
            let (primaries, transfer, matrix) = if want_hdr10 {
                (
                    kCVImageBufferColorPrimaries_ITU_R_2020,
                    kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
                    kCVImageBufferYCbCrMatrix_ITU_R_2020,
                )
            } else {
                (
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                )
            };
            for (key, value) in [
                (kVTCompressionPropertyKey_ColorPrimaries, primaries),
                (kVTCompressionPropertyKey_TransferFunction, transfer),
                (kVTCompressionPropertyKey_YCbCrMatrix, matrix),
            ] {
                let _ = VTSessionSetProperty(session, key, value);
            }

            let _ = VTCompressionSessionPrepareToEncodeFrames(session);
        }

        let mut track_config = VideoTrackConfig::new_h264(width, height, fps, 1);
        track_config.codec = config.codec;
        track_config.color_space = if want_hdr10 {
            ColorSpace::Hdr10PqRec2020
        } else {
            ColorSpace::SdrRec709
        };

        let capability = EncoderCapability {
            codec: config.codec,
            display_name: format!("Apple VideoToolbox {:?}", config.codec),
            vendor: "Apple".to_string(),
            hardware_accelerated: true,
            zero_copy_gpu: true,
            supports_hdr10: matches!(config.codec, VideoCodec::Hevc | VideoCodec::Av1),
            max_width: 4096,
            max_height: 2160,
        };

        Ok(Self {
            session,
            capability,
            track_config,
            cb_state,
            default_dur_us,
        })
    }

    fn has_parameter_sets(&self) -> bool {
        match self.track_config.codec {
            VideoCodec::H264 => {
                !self.track_config.sps.is_empty() && !self.track_config.pps.is_empty()
            }
            VideoCodec::Hevc => {
                !self.track_config.vps.is_empty()
                    && !self.track_config.sps.is_empty()
                    && !self.track_config.pps.is_empty()
            }
            VideoCodec::Av1 => self.track_config.av1_config.is_some(),
        }
    }

    fn drain_packets(&mut self) -> Vec<EncodedPacket> {
        let Ok(mut guard) = self.cb_state.lock() else {
            return Vec::new();
        };
        if self.track_config.vps.is_empty() && !guard.vps.is_empty() {
            self.track_config.vps = guard.vps.clone();
        }
        if self.track_config.sps.is_empty() && !guard.sps.is_empty() {
            self.track_config.sps = guard.sps.clone();
        }
        if self.track_config.pps.is_empty() && !guard.pps.is_empty() {
            self.track_config.pps = guard.pps.clone();
        }
        if self.track_config.av1_config.is_none() && guard.av1_config.is_some() {
            self.track_config.av1_config = guard.av1_config.clone();
        }
        std::mem::take(&mut guard.packets)
    }
}

impl VideoEncoder for MacVtVideoEncoder {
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
        let mac_gpu = match &frame.surface {
            FrameSurface::NativeGpu(any_arc) => any_arc
                .downcast_ref::<MacGpuFrame>()
                .ok_or_else(|| EncodeError::EncodeFailed("NativeGpu is not MacGpuFrame".into()))?,
            FrameSurface::CpuBgra8 { .. } => {
                return Err(EncodeError::EncodeFailed(
                    "MacVtVideoEncoder requires CVPixelBuffer MacGpuFrame".into(),
                ));
            }
        };

        let frame_props = if force_keyframe {
            unsafe {
                let keys = [kVTEncodeFrameOptionKey_ForceKeyFrame];
                let vals = [kCFBooleanTrue];
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    1,
                    (&kCFTypeDictionaryKeyCallBacks as *const u8).cast(),
                    (&kCFTypeDictionaryValueCallBacks as *const u8).cast(),
                )
            }
        } else {
            ptr::null()
        };

        let mut flags: u32 = 0;
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session,
                mac_gpu.pixel_buffer_raw(),
                CMTime::from_us(frame.pts_us),
                CMTime::from_us(i64::from(self.default_dur_us)),
                frame_props,
                ptr::null_mut(),
                &mut flags,
            )
        };
        if !frame_props.is_null() {
            unsafe { CFRelease(frame_props) };
        }
        if status != 0 {
            return Err(EncodeError::EncodeFailed(format!(
                "VTCompressionSessionEncodeFrame failed ({status})"
            )));
        }

        // VideoToolbox invokes the output callback asynchronously; on the initial warmup keyframe
        // (before codec parameter sets are populated), complete the frame synchronously so
        // `track_config()` is guaranteed to carry avcC/hvcC/av1C before Fmp4Writer opens!
        if force_keyframe && !self.has_parameter_sets() {
            unsafe {
                let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::invalid());
            }
        }

        Ok(self.drain_packets())
    }

    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>> {
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::invalid());
        }
        Ok(self.drain_packets())
    }
}

impl Drop for MacVtVideoEncoder {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
        }
    }
}

fn extract_codec_parameter_sets(desc: CMFormatDescriptionRef, state: &mut VtCallbackState) {
    match state.codec {
        VideoCodec::H264 => {
            if !state.sps.is_empty() && !state.pps.is_empty() {
                return;
            }
            let mut param_count: usize = 0;
            let _ = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    desc,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut param_count,
                    ptr::null_mut(),
                )
            };
            let count = param_count.clamp(2, 16);
            for idx in 0..count {
                let mut ptr_out: *const u8 = ptr::null();
                let mut sz_out: usize = 0;
                let st = unsafe {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        desc,
                        idx,
                        &mut ptr_out,
                        &mut sz_out,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if st == 0 && !ptr_out.is_null() && sz_out > 0 {
                    let slice = unsafe { std::slice::from_raw_parts(ptr_out, sz_out).to_vec() };
                    match slice[0] & 0x1F {
                        7 => state.sps.push(slice),
                        8 => state.pps.push(slice),
                        _ => {}
                    }
                }
            }
        }
        VideoCodec::Hevc => {
            if !state.vps.is_empty() && !state.sps.is_empty() && !state.pps.is_empty() {
                return;
            }
            let mut param_count: usize = 0;
            let _ = unsafe {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    desc,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut param_count,
                    ptr::null_mut(),
                )
            };
            let count = param_count.clamp(3, 16);
            for idx in 0..count {
                let mut ptr_out: *const u8 = ptr::null();
                let mut sz_out: usize = 0;
                let st = unsafe {
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        desc,
                        idx,
                        &mut ptr_out,
                        &mut sz_out,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if st == 0 && !ptr_out.is_null() && sz_out > 0 {
                    let slice = unsafe { std::slice::from_raw_parts(ptr_out, sz_out).to_vec() };
                    // Inspect actual HEVC NAL unit type instead of assuming fixed 0/1/2 indices.
                    match (slice[0] >> 1) & 0x3F {
                        32 => state.vps.push(slice),
                        33 => state.sps.push(slice),
                        34 => state.pps.push(slice),
                        _ => {}
                    }
                }
            }
        }
        VideoCodec::Av1 => {
            if state.av1_config.is_some() {
                return;
            }
            unsafe {
                let atoms = CMFormatDescriptionGetExtension(
                    desc,
                    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
                );
                if atoms.is_null() {
                    return;
                }
                let av1c_key = CFStringCreateWithBytes(
                    ptr::null(),
                    b"av1C".as_ptr(),
                    4,
                    K_CF_STRING_ENCODING_UTF8,
                    false,
                );
                if !av1c_key.is_null() {
                    let av1c_data = CFDictionaryGetValue(atoms, av1c_key);
                    if !av1c_data.is_null() {
                        let ptr_bytes = CFDataGetBytePtr(av1c_data);
                        let len = CFDataGetLength(av1c_data);
                        if !ptr_bytes.is_null() && len > 0 {
                            state.av1_config =
                                Some(std::slice::from_raw_parts(ptr_bytes, len as usize).to_vec());
                        }
                    }
                    CFRelease(av1c_key);
                }
            }
        }
    }
}

extern "C" fn vt_output_callback(
    refcon: *mut c_void,
    _source_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if status != 0 || sample_buffer.is_null() || refcon.is_null() {
        return;
    }
    let state_mutex = unsafe { &*(refcon as *const Mutex<VtCallbackState>) };
    let Ok(mut state) = state_mutex.lock() else {
        return;
    };

    let block = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block.is_null() {
        return;
    }
    let len = unsafe { CMBlockBufferGetDataLength(block) };
    if len == 0 {
        return;
    }
    let mut buf = vec![0u8; len];
    if unsafe { CMBlockBufferCopyDataBytes(block, 0, len, buf.as_mut_ptr().cast()) } != 0 {
        return;
    }

    // Explicit encoder keyframe detection via kCMSampleAttachmentKey_NotSync.
    let mut is_keyframe = true;
    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false) };
    if !attachments.is_null() && unsafe { CFArrayGetCount(attachments) } > 0 {
        let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) };
        if !dict.is_null()
            && unsafe { CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync.cast()) }
        {
            let val = unsafe { CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync.cast()) };
            if val == (unsafe { kCFBooleanTrue }) {
                is_keyframe = false;
            }
        }
    }

    if is_keyframe {
        let desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
        if !desc.is_null() {
            extract_codec_parameter_sets(desc, &mut state);
        }
    }

    let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample_buffer) };
    let dur = unsafe { CMSampleBufferGetDuration(sample_buffer) };
    let pts_us = pts.to_us().unwrap_or(0);
    let dur_us = dur
        .to_us()
        .filter(|&us| us > 0)
        .map_or(state.default_dur_us, |us| us as u32);

    let format = match state.codec {
        VideoCodec::H264 | VideoCodec::Hevc => BitstreamFormat::LengthPrefixed4,
        VideoCodec::Av1 => BitstreamFormat::Raw,
    };

    state.packets.push(EncodedPacket {
        track_id: 0,
        media: MediaKind::Video,
        pts_us,
        dts_us: pts_us,
        duration_us: dur_us,
        is_keyframe,
        format,
        data: Bytes::from(buf),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_in_nanoseconds_stay_right_after_hours() {
        let time = CMTime {
            value: 36_000_000_000_000,
            timescale: 1_000_000_000,
            ..CMTime::invalid()
        };
        assert_eq!(time.to_us(), Some(36_000_000_000));
        assert_eq!(CMTime::invalid().to_us(), None);
    }
}
