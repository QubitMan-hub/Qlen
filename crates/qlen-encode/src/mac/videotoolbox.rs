use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use qlen_capture::mac::MacGpuFrame;
use qlen_capture::{CapturedFrame, FrameSurface};
use qlen_core::{
    BitstreamFormat, ColorSpace, EncodedPacket, MediaKind, VideoCodec, VideoTrackConfig,
};

use crate::{EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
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
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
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

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;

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
}

struct VtCallbackState {
    packets: Vec<EncodedPacket>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    codec: VideoCodec,
    default_dur_us: u32,
}

/// Probes available Apple VideoToolbox hardware encoders (H.264, HEVC 10-bit, AV1 on M3/M4).
pub fn probe_videotoolbox_encoders() -> EncodeResult<Vec<EncoderCapability>> {
    let mut caps = Vec::new();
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
                ptr::null(),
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
    Ok(caps)
}

/// Zero-copy Apple `VideoToolbox` hardware video encoder consuming `MacGpuFrame` (`CVPixelBuffer`).
pub struct MacVtVideoEncoder {
    session: VTCompressionSessionRef,
    capability: EncoderCapability,
    track_config: VideoTrackConfig,
    cb_state: Box<Arc<Mutex<VtCallbackState>>>,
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

        let cb_state = Box::new(Arc::new(Mutex::new(VtCallbackState {
            packets: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            codec: config.codec,
            default_dur_us,
        })));
        let refcon = (cb_state.as_ref() as *const Arc<Mutex<VtCallbackState>>) as *mut c_void;

        let mut session: VTCompressionSessionRef = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                codec_type,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                Some(vt_output_callback),
                refcon,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            return Err(EncodeError::InitFailed(format!(
                "VTCompressionSessionCreate({:?}) failed ({status})",
                config.codec
            )));
        }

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

            let _ = VTCompressionSessionPrepareToEncodeFrames(session);
        }

        let mut track_config = VideoTrackConfig::new_h264(width, height, fps, 1);
        track_config.codec = config.codec;
        track_config.color_space = ColorSpace::SdrRec709;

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

    fn drain_packets(&mut self) -> Vec<EncodedPacket> {
        let Ok(mut guard) = self.cb_state.lock() else {
            return Vec::new();
        };
        if self.track_config.sps.is_empty() && !guard.sps.is_empty() {
            self.track_config.sps = guard.sps.clone();
            self.track_config.pps = guard.pps.clone();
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
    let state_arc = unsafe { &*(refcon as *const Arc<Mutex<VtCallbackState>>) };
    let Ok(mut state) = state_arc.lock() else {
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

    // Lesson #1: Explicit encoder keyframe detection via kCMSampleAttachmentKey_NotSync.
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

    if is_keyframe && state.codec == VideoCodec::H264 && state.sps.is_empty() {
        let desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
        if !desc.is_null() {
            for idx in 0..2usize {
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
                    if idx == 0 {
                        state.sps.push(slice);
                    } else {
                        state.pps.push(slice);
                    }
                }
            }
        }
    }

    let pts = unsafe { CMSampleBufferGetPresentationTimeStamp(sample_buffer) };
    let dur = unsafe { CMSampleBufferGetDuration(sample_buffer) };
    let pts_us = if pts.timescale > 0 {
        (pts.value * 1_000_000) / i64::from(pts.timescale)
    } else {
        0
    };
    let dur_us = if dur.timescale > 0 && dur.value > 0 {
        ((dur.value * 1_000_000) / i64::from(dur.timescale)).max(1) as u32
    } else {
        state.default_dur_us
    };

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
