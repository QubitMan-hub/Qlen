//! Zero-FFmpeg Windows Media Foundation native transcoder for Discord 10/50 MB auto-fit,
//! 9:16 vertical crop, and animated GIF89a export.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, ICodecAPI, IMF2DBuffer, IMF2DBuffer2, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    IMFVideoSampleAllocatorEx, MF2DBuffer_LockFlags_Read, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL,
    MFCreateVideoSampleAllocatorEx, MFMediaType_Audio, MFMediaType_Video, MFNominalRange_16_235,
    MFStartup, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoFormat_P010,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, MFSTARTUP_NOSOCKET, MF_E_SAMPLEALLOCATOR_EMPTY,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SA_D3D11_BINDFLAGS, MF_SINK_WRITER_D3D_MANAGER,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Variant::VARIANT;

use crate::gif_enc::GifEncoder;
use crate::share::{
    audio_tracks_in_mix, normalize_windows_shell_path, TranscodeSettings, GIF_MAX_SECS,
};
use crate::trim::ClipInfo;
use crate::{ExportError, ExportJob, ExportResult};

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const HNS_PER_SEC: i64 = 10_000_000;
const AUDIO_RATE: u32 = 48_000;

static MF_EXPORT_INIT: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mf_started() -> ExportResult<()> {
    // Both last until Qlen quits, for all threads: each request runs on a new one.
    let res = MF_EXPORT_INIT.get_or_init(|| unsafe {
        let _ = CoIncrementMTAUsage();
        qlen_core::check_media_parts()?;
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup failed: {e}"))
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(ExportError::Failed(msg.clone())),
    }
}

/// Labels a Media Foundation error with the step that failed.
fn mf(step: &'static str) -> impl FnOnce(windows::core::Error) -> ExportError {
    move |e| ExportError::Failed(format!("{step}: {e}"))
}

fn wide_clean_path(p: &Path) -> Vec<u16> {
    let clean = normalize_windows_shell_path(&p.to_string_lossy());
    clean.encode_utf16().chain(std::iter::once(0)).collect()
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Unfinished output file. Deleted on drop unless it was moved to its final name.
struct TempOutput(PathBuf);

impl TempOutput {
    fn commit(self, output: &Path) -> ExportResult<()> {
        qlen_core::config::atomic_rename_with_retry(&self.0, output)
            .map_err(|e| ExportError::Failed(format!("finalize output failed: {e}")))
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn new_media_type(major: &GUID, subtype: &GUID) -> ExportResult<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType().map_err(mf("MFCreateMediaType"))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, major)
            .map_err(mf("major type"))?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(mf("subtype"))?;
        Ok(mt)
    }
}

fn video_media_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> ExportResult<IMFMediaType> {
    let mt = new_media_type(&MFMediaType_Video, subtype)?;
    unsafe {
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .and_then(|()| mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(w, h)))
            .and_then(|()| mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1)))
            .and_then(|()| mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1)))
            // Players guess the colours of untagged clips, and get them wrong below 720p.
            .and_then(|()| mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32))
            .and_then(|()| mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32))
            .and_then(|()| mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32))
            .and_then(|()| mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32))
            .map_err(mf("video media type"))?;
    }
    Ok(mt)
}

/// 48 kHz 16-bit stereo, the only PCM layout this module uses.
fn audio_media_type(subtype: &GUID, bytes_per_sec: u32) -> ExportResult<IMFMediaType> {
    let mt = new_media_type(&MFMediaType_Audio, subtype)?;
    unsafe {
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec))
            .map_err(mf("audio media type"))?;
    }
    Ok(mt)
}

fn pcm_media_type() -> ExportResult<IMFMediaType> {
    let mt = audio_media_type(&MFAudioFormat_PCM, AUDIO_RATE * 4)?;
    unsafe { mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4) }.map_err(mf("PCM block align"))?;
    Ok(mt)
}

fn new_sample(bytes: &[u8], time_hns: i64, duration_hns: i64) -> ExportResult<IMFSample> {
    unsafe {
        let buf = MFCreateMemoryBuffer(bytes.len() as u32).map_err(mf("MFCreateMemoryBuffer"))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None).map_err(mf("Lock(out)"))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buf.Unlock().map_err(mf("Unlock(out)"))?;
        buf.SetCurrentLength(bytes.len() as u32)
            .map_err(mf("SetCurrentLength"))?;
        let sample = MFCreateSample().map_err(mf("MFCreateSample"))?;
        sample.AddBuffer(&buf).map_err(mf("AddBuffer"))?;
        sample
            .SetSampleTime(time_hns)
            .map_err(mf("SetSampleTime"))?;
        sample
            .SetSampleDuration(duration_hns)
            .map_err(mf("SetSampleDuration"))?;
        Ok(sample)
    }
}

/// Runs `f` on the bytes of a decoded sample.
fn with_sample_bytes<R>(sample: &IMFSample, f: impl FnOnce(&[u8]) -> R) -> ExportResult<R> {
    unsafe {
        let buf = sample
            .ConvertToContiguousBuffer()
            .map_err(mf("ConvertToContiguousBuffer"))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))
            .map_err(mf("Lock(decoded)"))?;
        let out = if ptr.is_null() {
            None
        } else {
            Some(f(std::slice::from_raw_parts(ptr, len as usize)))
        };
        let _ = buf.Unlock();
        out.ok_or_else(|| ExportError::Failed("decoder returned an empty buffer".into()))
    }
}

/// Runs `f` on the bytes of a decoded picture and the length of its rows in memory.
fn with_picture_bytes<R>(
    sample: &IMFSample,
    row_bytes: usize,
    f: impl FnOnce(&[u8], usize) -> R,
) -> ExportResult<R> {
    let picture = unsafe { sample.GetBufferByIndex(0) }.and_then(|b| b.cast::<IMF2DBuffer2>());
    let Ok(picture) = picture else {
        return with_sample_bytes(sample, |bytes| f(bytes, row_bytes));
    };
    let (mut first_row, mut start) = (std::ptr::null_mut(), std::ptr::null_mut());
    let (mut stride, mut len) = (0i32, 0u32);
    unsafe {
        picture
            .Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut first_row,
                &mut stride,
                &mut start,
                &mut len,
            )
            .map_err(mf("Lock(picture)"))?;
        let out = (!start.is_null()).then(|| {
            f(
                std::slice::from_raw_parts(start, len as usize),
                stride.unsigned_abs() as usize,
            )
        });
        let _ = picture.Unlock2D();
        out.ok_or_else(|| ExportError::Failed("decoder returned an empty picture".into()))
    }
}

/// Graphics device for exports that never leave the GPU.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    fn new() -> ExportResult<Self> {
        ensure_mf_started()?;
        let null = || ExportError::Failed("no graphics device".into());
        let (mut device, mut context) = (None, None);
        let (mut token, mut manager) = (0u32, None);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(mf("D3D11CreateDevice"))?;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(mf("MFCreateDXGIDeviceManager"))?;
        }
        let device: ID3D11Device = device.ok_or_else(null)?;
        let context: ID3D11DeviceContext = context.ok_or_else(null)?;
        let manager = manager.ok_or_else(null)?;
        unsafe {
            // The decoder and the encoder use the device from their own threads.
            let threads: ID3D11Multithread = context.cast().map_err(mf("ID3D11Multithread"))?;
            let _ = threads.SetMultithreadProtected(true);
            manager
                .ResetDevice(&device, token)
                .map_err(mf("ResetDevice"))?;
        }
        Ok(Self {
            device,
            context,
            manager,
        })
    }
}

/// Crops and scales decoded frames on the GPU.
struct GpuScaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    info: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    allocator: IMFVideoSampleAllocatorEx,
}

impl GpuScaler {
    fn new(
        gpu: &Gpu,
        src: (u32, u32),
        crop: RECT,
        out: (u32, u32),
        fps: u32,
    ) -> ExportResult<Self> {
        let video_device: ID3D11VideoDevice = gpu.device.cast().map_err(mf("video device"))?;
        let video_context: ID3D11VideoContext = gpu.context.cast().map_err(mf("video context"))?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: src.0,
            InputHeight: src.1,
            OutputWidth: out.0,
            OutputHeight: out.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            ..Default::default()
        };
        let whole = RECT {
            left: 0,
            top: 0,
            right: out.0 as i32,
            bottom: out.1 as i32,
        };
        // Bits: 2 = BT.709 matrix, 4 = 16-235 range. The same on both sides, so colours stay.
        let bt709 = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };
        let frame = video_media_type(&MFVideoFormat_NV12, out.0, out.1, fps)?;
        let mut attrs = None;
        unsafe {
            let info = video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(mf("CreateVideoProcessorEnumerator"))?;
            let processor = video_device
                .CreateVideoProcessor(&info, 0)
                .map_err(mf("CreateVideoProcessor"))?;
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&crop));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&whole));
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &bt709);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &bt709);
            // Drivers may add denoising or sharpening of their own.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            MFCreateAttributes(&mut attrs, 1).map_err(mf("MFCreateAttributes(frames)"))?;
            let attrs = attrs.ok_or_else(|| ExportError::Failed("null attributes".into()))?;
            attrs
                .SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
                .map_err(mf("bind flags"))?;
            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
                .map_err(mf("MFCreateVideoSampleAllocatorEx"))?;
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            allocator
                .SetDirectXManager(&gpu.manager)
                .and_then(|()| allocator.InitializeSampleAllocatorEx(4, 16, &attrs, &frame))
                .map_err(mf("frame pool"))?;
            Ok(Self {
                video_device,
                video_context,
                info,
                processor,
                allocator,
            })
        }
    }

    /// A free frame from the pool. The encoder gives frames back once it has read them.
    fn free_frame(&self, job: &ExportJob) -> ExportResult<IMFSample> {
        for _ in 0..5_000 {
            match unsafe { self.allocator.AllocateSample() } {
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => {
                    job.check_cancelled()?;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                other => return other.map_err(mf("AllocateSample")),
            }
        }
        Err(ExportError::Failed("the video encoder is stuck".into()))
    }

    fn scale(&self, decoded: &IMFSample, job: &ExportJob) -> ExportResult<IMFSample> {
        let out = self.free_frame(job)?;
        let (src_tex, src_index) = texture_of(decoded)?;
        let (out_tex, out_index) = texture_of(&out)?;
        let mut in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        in_desc.Anonymous.Texture2D.ArraySlice = src_index;
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if out_index != 0 {
            return Err(ExportError::Failed("unexpected frame layout".into()));
        }
        let (mut in_view, mut out_view) = (None, None);
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(&src_tex, &self.info, &in_desc, Some(&mut in_view))
                .map_err(mf("input view"))?;
            self.video_device
                .CreateVideoProcessorOutputView(
                    &out_tex,
                    &self.info,
                    &out_desc,
                    Some(&mut out_view),
                )
                .map_err(mf("output view"))?;
            let out_view = out_view.ok_or_else(|| ExportError::Failed("null view".into()))?;
            let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ..Default::default()
            }];
            let res = self
                .video_context
                .VideoProcessorBlt(&self.processor, &out_view, 0, &streams);
            let [stream] = streams;
            drop(std::mem::ManuallyDrop::into_inner(stream.pInputSurface));
            res.map_err(mf("VideoProcessorBlt"))?;
            // The pool hands out frames that say they are empty, and encoders refuse those.
            let buffer = out.GetBufferByIndex(0).map_err(mf("frame buffer"))?;
            buffer
                .cast::<IMF2DBuffer>()
                .and_then(|b| b.GetContiguousLength())
                .and_then(|len| buffer.SetCurrentLength(len))
                .map_err(mf("frame length"))?;
        }
        Ok(out)
    }
}

/// The GPU texture behind a sample, and its index in a texture array.
fn texture_of(sample: &IMFSample) -> ExportResult<(ID3D11Texture2D, u32)> {
    unsafe {
        let buffer: IMFDXGIBuffer = sample
            .GetBufferByIndex(0)
            .and_then(|b| b.cast())
            .map_err(mf("frame is not on the GPU"))?;
        let mut raw = std::ptr::null_mut();
        buffer
            .GetResource(&ID3D11Texture2D::IID, &mut raw)
            .map_err(mf("GetResource"))?;
        let texture = ID3D11Texture2D::from_raw(raw);
        let index = buffer.GetSubresourceIndex().map_err(mf("frame index"))?;
        Ok((texture, index))
    }
}

/// Decodes one clip: SDR NV12 video, plus the audio streams as 48 kHz stereo PCM.
struct ClipReader {
    reader: IMFSourceReader,
    width: usize,
    height: usize,
    hdr: Option<HdrToSdr>,
    audio_streams: Vec<u32>,
}

impl ClipReader {
    fn open(
        input: &Path,
        is_hdr: bool,
        audio_tracks: &[usize],
        gpu: Option<&Gpu>,
    ) -> ExportResult<Self> {
        ensure_mf_started()?;
        let path_w = wide_clean_path(input);
        let mut attrs = None;
        unsafe { MFCreateAttributes(&mut attrs, 1) }.map_err(mf("MFCreateAttributes(reader)"))?;
        let attrs = attrs.ok_or_else(|| ExportError::Failed("null MF attributes".into()))?;
        let reader = unsafe {
            match gpu {
                Some(gpu) => attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.manager),
                None => attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1),
            }
            .map_err(mf("reader attributes"))?;
            MFCreateSourceReaderFromURL(PCWSTR(path_w.as_ptr()), &attrs).map_err(mf("open clip"))?
        };

        // Decoders of 10-bit HDR clips only offer P010. Everything else decodes to NV12.
        let format = if is_hdr {
            &MFVideoFormat_P010
        } else {
            &MFVideoFormat_NV12
        };
        let video_type = new_media_type(&MFMediaType_Video, format)?;
        let pcm = pcm_media_type()?;
        let mut audio_streams = Vec::new();
        let mut audio_seen = 0usize;
        unsafe {
            // Streams that nobody reads would pile up in memory, so select only what is used.
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .and_then(|()| reader.SetStreamSelection(VIDEO_STREAM, true))
                .map_err(mf("select streams"))?;
            reader
                .SetCurrentMediaType(VIDEO_STREAM, None, &video_type)
                .map_err(|e| {
                    ExportError::Failed(format!(
                        "Windows cannot decode this clip's video codec ({e}). For HEVC or AV1 clips, install the codec extension from the Microsoft Store."
                    ))
                })?;
            for idx in 0u32.. {
                let Ok(mt) = reader.GetNativeMediaType(idx, 0) else {
                    break;
                };
                if mt.GetGUID(&MF_MT_MAJOR_TYPE).ok() != Some(MFMediaType_Audio) {
                    continue;
                }
                if audio_tracks.contains(&audio_seen) {
                    reader
                        .SetStreamSelection(idx, true)
                        .and_then(|()| reader.SetCurrentMediaType(idx, None, &pcm))
                        .map_err(mf("decode audio track"))?;
                    audio_streams.push(idx);
                }
                audio_seen += 1;
            }
        }

        let cur = unsafe { reader.GetCurrentMediaType(VIDEO_STREAM) }.map_err(mf("video type"))?;
        let size = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.map_err(mf("frame size"))?;
        let (width, height) = ((size >> 32) as usize, (size & 0xFFFF_FFFF) as usize);
        if width < 2 || height < 2 {
            return Err(ExportError::Failed("clip has no video size".into()));
        }
        Ok(Self {
            reader,
            width,
            height,
            hdr: is_hdr.then(HdrToSdr::new),
            audio_streams,
        })
    }

    /// Next decoded sample of a stream, or `None` at the end. A decode error is an error, never
    /// a silent early end that would ship a cut-off file.
    fn read(&self, stream: u32) -> ExportResult<Option<(i64, IMFSample)>> {
        loop {
            let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
            unsafe {
                self.reader
                    .ReadSample(
                        stream,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .map_err(mf("decode clip"))?;
            }
            if let Some(s) = sample {
                return Ok(Some((ts, s)));
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                return Ok(None);
            }
        }
    }

    /// Runs `f` with the frame as SDR NV12: bytes, stride, and offset of the UV plane.
    fn with_nv12<R>(
        &mut self,
        sample: &IMFSample,
        f: impl FnOnce(&[u8], usize, usize) -> R,
    ) -> ExportResult<R> {
        let (w, h) = (self.width, self.height);
        let hdr = self.hdr.as_mut();
        let row_bytes = if hdr.is_some() { w * 2 } else { w };
        with_picture_bytes(sample, row_bytes, |src, stride| {
            let uv = uv_plane_offset(src.len(), stride, row_bytes, h)
                .ok_or_else(|| ExportError::Failed("unknown decoded frame layout".into()))?;
            Ok(match hdr {
                Some(hdr) => f(hdr.convert(src, w, h, stride, uv), w, w * h),
                None => f(src, stride, uv),
            })
        })?
    }
}

/// Where the UV plane of a decoded NV12 or P010 frame starts.
///
/// Decoders add rows below the picture (1080 become 1088 or 1152), and nothing says how many. The
/// buffer is always 1.5 planes, so its length tells.
fn uv_plane_offset(len: usize, stride: usize, row_bytes: usize, height: usize) -> Option<usize> {
    let rows = (len * 2 / 3).checked_div(stride)?;
    (stride >= row_bytes && rows >= height).then_some(rows * stride)
}

/// Adds the PCM of several tracks into one, aligned by time stamp.
struct AudioMixer {
    /// Mixed samples from `start_frame` on, stereo interleaved.
    pending: Vec<i32>,
    start_frame: i64,
    /// How far each stream has been read, in frames. `i64::MAX` once it ended.
    read_to: Vec<i64>,
}

impl AudioMixer {
    fn new(streams: usize) -> Self {
        Self {
            pending: Vec::new(),
            start_frame: 0,
            read_to: vec![0; streams],
        }
    }

    fn add(&mut self, stream: usize, time_hns: i64, pcm: &[u8]) {
        let at = time_hns * i64::from(AUDIO_RATE) / HNS_PER_SEC;
        // Timestamps round to slightly less or more than the previous end. Keep it gapless.
        let expected = self.read_to[stream];
        let at = if (at - expected).abs() <= 64 {
            expected
        } else {
            at
        };
        // Sound from before the start, or that this stream already gave, is left out.
        let frames = pcm.as_chunks::<4>().0;
        let skip = ((expected - at).max(0) as usize).min(frames.len());
        let (at, frames) = (at + skip as i64, &frames[skip..]);
        if frames.is_empty() {
            return;
        }
        let base = ((at - self.start_frame).max(0) * 2) as usize;
        let samples = frames.len() * 2;
        if self.pending.len() < base + samples {
            self.pending.resize(base + samples, 0);
        }
        let new = frames.as_flattened().as_chunks::<2>().0;
        for (dst, s) in self.pending[base..].iter_mut().zip(new) {
            *dst += i32::from(i16::from_le_bytes(*s));
        }
        self.read_to[stream] = at + frames.len() as i64;
    }

    /// Goes on with silence when all sound ended before `frame`. The MP4 writer waits for sound
    /// before it takes more video, which made such an export take minutes.
    fn fill_to(&mut self, frame: i64) {
        let samples = ((frame - self.start_frame).max(0) * 2) as usize;
        if self.pending.len() < samples {
            self.pending.resize(samples, 0);
        }
    }

    /// Takes everything that all streams have already contributed to.
    fn take_ready(&mut self) -> Option<(i64, Vec<u8>)> {
        let have = self.start_frame + (self.pending.len() / 2) as i64;
        let ready = self.read_to.iter().copied().min().unwrap_or(0).min(have);
        let n = ((ready - self.start_frame) * 2) as usize;
        if ready <= self.start_frame {
            return None;
        }
        let bytes = self
            .pending
            .drain(..n)
            .flat_map(|s| (s.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16).to_le_bytes())
            .collect();
        let at = self.start_frame;
        self.start_frame = ready;
        Some((at, bytes))
    }
}

/// H.264 + AAC MP4 output.
struct Mp4Sink {
    writer: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
}

impl Mp4Sink {
    fn create(
        path: &Path,
        w: u32,
        h: u32,
        fps: u32,
        settings: &TranscodeSettings,
        has_audio: bool,
        gpu: Option<&Gpu>,
    ) -> ExportResult<Self> {
        let path_w = wide_clean_path(path);
        let mut attrs = None;
        unsafe { MFCreateAttributes(&mut attrs, 2) }.map_err(mf("MFCreateAttributes(writer)"))?;
        let attrs = attrs.ok_or_else(|| ExportError::Failed("null writer attributes".into()))?;
        // Throttling stays on: it stops decoded frames from piling up in memory.
        let writer = unsafe {
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
            if let Some(gpu) = gpu {
                attrs
                    .SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &gpu.manager)
                    .map_err(mf("writer device"))?;
            }
            MFCreateSinkWriterFromURL(PCWSTR(path_w.as_ptr()), None, &attrs)
                .map_err(mf("MFCreateSinkWriterFromURL"))?
        };

        let bitrate = settings.video_kbps * 1_000;
        let out = video_media_type(&MFVideoFormat_H264, w, h, fps)?;
        let input = video_media_type(&MFVideoFormat_NV12, w, h, fps)?;
        let video = unsafe {
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                .and_then(|()| {
                    out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                })
                .map_err(mf("video bitrate"))?;
            let idx = writer.AddStream(&out).map_err(mf("AddStream(video)"))?;
            writer
                .SetInputMediaType(idx, &input, None)
                .map_err(mf("SetInputMediaType(video)"))?;
            // Encoders treat the media type's bitrate as a hint. Ask for it explicitly.
            let mut api: *mut core::ffi::c_void = std::ptr::null_mut();
            if writer
                .GetServiceForStream(idx, &GUID::zeroed(), &ICodecAPI::IID, &mut api)
                .is_ok()
                && !api.is_null()
            {
                let api = ICodecAPI::from_raw(api);
                let cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
            }
            idx
        };

        let audio = if has_audio {
            // The Windows AAC encoder accepts 96, 128, 160 and 192 kbps.
            let aac_bytes_per_sec = match settings.audio_kbps {
                0..=112 => 12_000,
                113..=144 => 16_000,
                145..=176 => 20_000,
                _ => 24_000,
            };
            let out = audio_media_type(&MFAudioFormat_AAC, aac_bytes_per_sec)?;
            let pcm = pcm_media_type()?;
            unsafe {
                let _ = out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0);
                let idx = writer.AddStream(&out).map_err(mf("AddStream(audio)"))?;
                writer
                    .SetInputMediaType(idx, &pcm, None)
                    .map_err(mf("SetInputMediaType(audio)"))?;
                Some(idx)
            }
        } else {
            None
        };
        unsafe { writer.BeginWriting() }.map_err(mf("BeginWriting"))?;
        Ok(Self {
            writer,
            video,
            audio,
        })
    }

    fn write(&self, stream: u32, bytes: &[u8], time: i64, duration: i64) -> ExportResult<()> {
        self.write_sample(stream, &new_sample(bytes, time, duration)?)
    }

    fn write_sample(&self, stream: u32, sample: &IMFSample) -> ExportResult<()> {
        unsafe { self.writer.WriteSample(stream, sample) }.map_err(mf("WriteSample"))
    }

    fn finish(self) -> ExportResult<()> {
        unsafe { self.writer.Finalize() }.map_err(mf("Finalize"))
    }
}

/// Transcodes an MP4 via Windows Media Foundation to hit Discord file-size targets or a 9:16
/// vertical crop with zero external FFmpeg. All audio tracks end up in one.
pub fn transcode_mp4_native(
    input: &Path,
    output: &Path,
    settings: &TranscodeSettings,
    info: &ClipInfo,
    job: &ExportJob,
) -> ExportResult<()> {
    // The tone curve for HDR clips only exists on the CPU path.
    if !info.is_hdr {
        let done = Gpu::new()
            .and_then(|gpu| transcode_pass(input, output, settings, info, job, Some(&gpu)));
        match done {
            Err(ExportError::Failed(reason)) => {
                tracing::warn!(%reason, "Export on the GPU failed; using the CPU");
            }
            done => return done,
        }
    }
    transcode_pass(input, output, settings, info, job, None)
}

fn transcode_pass(
    input: &Path,
    output: &Path,
    settings: &TranscodeSettings,
    info: &ClipInfo,
    job: &ExportJob,
    gpu: Option<&Gpu>,
) -> ExportResult<()> {
    let audio_tracks = audio_tracks_in_mix(&info.audio_track_names);
    let mut clip = ClipReader::open(input, info.is_hdr, &audio_tracks, gpu)?;
    let (src_w, src_h) = (clip.width, clip.height);

    let (out_w, out_h) = if settings.vertical_9x16 {
        (1080usize, 1920usize)
    } else {
        let h = settings.target_height.map_or(src_h, |h| h as usize) & !1;
        ((src_w * h / src_h) & !1, h)
    };
    let (out_w, out_h) = (out_w.max(64), out_h.max(64));
    // Center crop to 9:16. Sources that are already narrower keep their full width.
    let crop_w = if settings.vertical_9x16 {
        ((src_h * 9 / 16) & !1).clamp(2, src_w)
    } else {
        src_w
    };
    let crop_x = ((src_w - crop_w) / 2) & !1;

    let src_fps = info.fps.clamp(15, 240);
    let step = if settings.halve_fps && src_fps > 30 {
        2
    } else {
        1
    };
    let fps = src_fps / step;
    let frame_hns = HNS_PER_SEC / i64::from(fps);

    let tmp = TempOutput(with_suffix(output, ".tmp.mp4"));
    let has_audio = !clip.audio_streams.is_empty();
    let out_size = (out_w as u32, out_h as u32);
    let sink = Mp4Sink::create(
        &tmp.0, out_size.0, out_size.1, fps, settings, has_audio, gpu,
    )?;
    let crop = RECT {
        left: crop_x as i32,
        top: 0,
        right: (crop_x + crop_w) as i32,
        bottom: src_h as i32,
    };
    let gpu_scaler = gpu
        .map(|gpu| GpuScaler::new(gpu, (src_w as u32, src_h as u32), crop, out_size, fps))
        .transpose()?;
    let mut scaler = Nv12Scaler::new(src_w, src_h, crop_x, crop_w, out_w, out_h);
    let mut mixer = AudioMixer::new(clip.audio_streams.len());
    let total_hns = info.duration_ms as f64 * 10_000.0;

    let mut last_ts: Option<i64> = None;
    let mut decoded = 0u32;
    while let Some((ts, sample)) = clip.read(VIDEO_STREAM)? {
        job.check_cancelled()?;
        decoded += 1;
        if step > 1 && decoded.is_multiple_of(step) {
            continue;
        }
        let ts = match last_ts {
            Some(prev) if ts <= prev => prev + frame_hns,
            _ => ts.max(0),
        };
        last_ts = Some(ts);
        if let Some(gpu_scaler) = &gpu_scaler {
            let frame = gpu_scaler.scale(&sample, job)?;
            unsafe {
                frame
                    .SetSampleTime(ts)
                    .and_then(|()| frame.SetSampleDuration(frame_hns))
                    .map_err(mf("frame time"))?;
            }
            sink.write_sample(sink.video, &frame)?;
        } else {
            clip.with_nv12(&sample, |src, stride, uv| scaler.scale(src, stride, uv))?;
            sink.write(sink.video, &scaler.out, ts, frame_hns)?;
        }
        // Audio goes in step with the video. The MP4 writer would hold all video in memory
        // while it waits for the first audio sample.
        pump_audio(&clip, &mut mixer, &sink, ts, job)?;
        job.set_progress(ts as f64, total_hns);
    }
    if last_ts.is_none() {
        return Err(ExportError::Failed("no video frames in this clip".into()));
    }
    pump_audio(&clip, &mut mixer, &sink, i64::MAX, job)?;
    sink.finish()?;
    drop(clip);
    job.check_cancelled()?;
    tmp.commit(output)
}

/// Reads every audio track up to `until_hns` and writes the finished part of the mix.
fn pump_audio(
    clip: &ClipReader,
    mixer: &mut AudioMixer,
    sink: &Mp4Sink,
    until_hns: i64,
    job: &ExportJob,
) -> ExportResult<()> {
    let Some(out) = sink.audio else {
        return Ok(());
    };
    let until = until_hns
        .saturating_div(HNS_PER_SEC / 1_000)
        .saturating_mul(48);
    for (i, &stream) in clip.audio_streams.iter().enumerate() {
        while mixer.read_to[i] < until {
            job.check_cancelled()?;
            match clip.read(stream)? {
                Some((ts, sample)) => with_sample_bytes(&sample, |pcm| mixer.add(i, ts, pcm))?,
                None => mixer.read_to[i] = i64::MAX,
            }
        }
    }
    if until_hns < i64::MAX {
        mixer.fill_to(until);
    }
    if let Some((frame, pcm)) = mixer.take_ready() {
        let hns = |frames: i64| frames * HNS_PER_SEC / i64::from(AUDIO_RATE);
        sink.write(out, &pcm, hns(frame), hns((pcm.len() / 4) as i64))?;
    }
    Ok(())
}

/// Exports an animated GIF89a loop via Media Foundation decode and the pure-Rust `GifEncoder`.
pub fn export_gif_native(
    input: &Path,
    output: &Path,
    duration_secs: f64,
    job: &ExportJob,
) -> ExportResult<()> {
    // 12.5 fps: 80 ms, or 8 centiseconds, per frame.
    const STEP_HNS: i64 = 800_000;
    let end_hns = GIF_MAX_SECS as i64 * HNS_PER_SEC;

    let info = crate::trim::probe_mp4(input)?;
    let mut clip = ClipReader::open(input, info.is_hdr, &[], None)?;
    // 480 px wide keeps the file small enough to post.
    let out_w = clip.width.clamp(64, 480) & !1;
    let out_h = (clip.height * out_w / clip.width).max(48) & !1;

    let tmp = TempOutput(with_suffix(output, ".tmp"));
    let io = |e: std::io::Error| ExportError::Failed(format!("write GIF: {e}"));
    let file = File::create(&tmp.0).map_err(io)?;
    let mut enc = GifEncoder::new(BufWriter::new(file), out_w as u16, out_h as u16).map_err(io)?;
    let mut scaler = Nv12Scaler::new(clip.width, clip.height, 0, clip.width, out_w, out_h);
    let mut rgb = vec![0u8; out_w * out_h * 3];

    let total_hns = duration_secs.min(GIF_MAX_SECS as f64) * HNS_PER_SEC as f64;
    // Every picture stays up until the next one, whatever the frame rate of the clip.
    let centis = |hns: i64| (hns + 50_000) / 100_000;
    let delay = |from: i64, to: i64| (centis(to) - centis(from)).clamp(2, 6_000) as u16;
    let (mut first_ts, mut next_ts) = (None, 0i64);
    // When the picture in `rgb` is shown.
    let mut shown_at: Option<i64> = None;
    while let Some((ts, sample)) = clip.read(VIDEO_STREAM)? {
        job.check_cancelled()?;
        let ts = ts - *first_ts.get_or_insert(ts);
        if ts >= end_hns {
            break;
        }
        if ts < next_ts {
            continue;
        }
        next_ts = next_ts.max(ts - STEP_HNS / 2) + STEP_HNS;
        if let Some(last) = shown_at.replace(ts) {
            enc.write_rgb_frame(&rgb, delay(last, ts)).map_err(io)?;
        }
        clip.with_nv12(&sample, |src, stride, uv| scaler.scale(src, stride, uv))?;
        nv12_to_rgb24(&scaler.out, out_w, out_h, &mut rgb);
        job.set_progress(ts as f64, total_hns);
    }
    let Some(last) = shown_at else {
        return Err(ExportError::Failed("no video frames in this clip".into()));
    };
    let end = (total_hns as i64).max(last + STEP_HNS);
    enc.write_rgb_frame(&rgb, delay(last, end)).map_err(io)?;
    enc.finish().map_err(io)?;
    tmp.commit(output)
}

/// For one output axis: which source pixels feed each output pixel, and how much.
struct AxisFilter {
    first: Vec<usize>,
    taps: usize,
    /// `taps` weights per output pixel. They add up to 256.
    weights: Vec<u16>,
}

impl AxisFilter {
    /// Triangle filter: bilinear when enlarging, area average when shrinking.
    fn new(offset: usize, src_len: usize, dst_len: usize) -> Self {
        if src_len == dst_len {
            return Self {
                first: (offset..offset + src_len).collect(),
                taps: 1,
                weights: vec![256; dst_len],
            };
        }
        let scale = src_len as f64 / dst_len as f64;
        let radius = scale.max(1.0);
        let taps = ((radius.ceil() as usize) * 2).min(src_len);
        let mut first = Vec::with_capacity(dst_len);
        let mut weights = Vec::with_capacity(dst_len * taps);
        for d in 0..dst_len {
            let center = (d as f64 + 0.5) * scale - 0.5;
            let lo = (center - radius).ceil() as i64;
            let start = lo.clamp(0, (src_len - taps) as i64);
            let mut w = vec![0f64; taps];
            for i in lo..=(center + radius).floor() as i64 {
                // Pixels past the edge repeat the edge pixel.
                let slot = (i.clamp(0, src_len as i64 - 1) - start).clamp(0, taps as i64 - 1);
                w[slot as usize] += (1.0 - (i as f64 - center).abs() / radius).max(0.0);
            }
            let sum: f64 = w.iter().sum();
            let mut fixed: Vec<u16> = w.iter().map(|v| (v / sum * 256.0).round() as u16).collect();
            // Rounding must not change the brightness, so the largest weight takes the rest.
            let total: i32 = fixed.iter().map(|&v| i32::from(v)).sum();
            if let Some(max) = fixed.iter_mut().max() {
                *max = (i32::from(*max) + 256 - total) as u16;
            }
            first.push(offset + start as usize);
            weights.extend(fixed);
        }
        Self {
            first,
            taps,
            weights,
        }
    }
}

/// Crops and scales NV12 frames of one fixed size.
struct Nv12Scaler {
    y: (AxisFilter, AxisFilter),
    uv: (AxisFilter, AxisFilter),
    out_w: usize,
    out_h: usize,
    /// Tightly packed output frame.
    out: Vec<u8>,
}

impl Nv12Scaler {
    fn new(
        src_w: usize,
        src_h: usize,
        crop_x: usize,
        crop_w: usize,
        out_w: usize,
        out_h: usize,
    ) -> Self {
        debug_assert!(crop_x + crop_w <= src_w);
        Self {
            y: (
                AxisFilter::new(crop_x, crop_w, out_w),
                AxisFilter::new(0, src_h, out_h),
            ),
            uv: (
                AxisFilter::new(crop_x / 2, crop_w / 2, out_w / 2),
                AxisFilter::new(0, src_h / 2, out_h / 2),
            ),
            out_w,
            out_h,
            out: vec![0; out_w * out_h * 3 / 2],
        }
    }

    fn scale(&mut self, src: &[u8], stride: usize, uv_offset: usize) {
        let (dst_y, dst_uv) = self.out.split_at_mut(self.out_w * self.out_h);
        scale_plane::<1>(src, stride, &self.y, dst_y);
        scale_plane::<2>(&src[uv_offset..], stride, &self.uv, dst_uv);
    }
}

/// Scales one plane with `CH` interleaved channels, in four bands on four threads.
fn scale_plane<const CH: usize>(
    src: &[u8],
    stride: usize,
    filters: &(AxisFilter, AxisFilter),
    dst: &mut [u8],
) {
    let row_len = filters.0.first.len() * CH;
    let rows = (dst.len() / row_len).div_ceil(4).max(1);
    std::thread::scope(|scope| {
        for (band, out) in dst.chunks_mut(rows * row_len).enumerate() {
            scope.spawn(move || scale_rows::<CH>(src, stride, filters, band * rows, out));
        }
    });
}

/// Scales the output rows from `first_row` on: columns first, then rows.
fn scale_rows<const CH: usize>(
    src: &[u8],
    stride: usize,
    (fx, fy): &(AxisFilter, AxisFilter),
    first_row: usize,
    dst: &mut [u8],
) {
    let from = fx.first.first().map_or(0, |f| f * CH);
    let to = fx.first.last().map_or(0, |f| (f + fx.taps) * CH);
    // Weights add up to 256, so the sum of 8-bit samples always fits.
    let mut acc = vec![0u16; to - from];
    for (y, out) in (first_row..).zip(dst.chunks_exact_mut(fx.first.len() * CH)) {
        acc.fill(0);
        for t in 0..fy.taps {
            let w = fy.weights[y * fy.taps + t];
            if w == 0 {
                continue;
            }
            let row = &src[(fy.first[y] + t) * stride..][from..to];
            for (a, &s) in acc.iter_mut().zip(row) {
                *a += w * u16::from(s);
            }
        }
        for ((px, &first), weights) in out
            .as_chunks_mut::<CH>()
            .0
            .iter_mut()
            .zip(&fx.first)
            .zip(fx.weights.chunks_exact(fx.taps))
        {
            let mut sum = [1u32 << 15; CH];
            let taps = acc[first * CH - from..].as_chunks::<CH>().0;
            for (&w, tap) in weights.iter().zip(taps) {
                for c in 0..CH {
                    sum[c] += u32::from(w) * u32::from(tap[c]);
                }
            }
            for c in 0..CH {
                px[c] = (sum[c] >> 16) as u8;
            }
        }
    }
}

/// Converts tightly packed NV12 (BT.709 studio range) to RGB24.
fn nv12_to_rgb24(src: &[u8], w: usize, h: usize, rgb: &mut [u8]) {
    let (luma, chroma) = src.split_at(w * h);
    for (y, row) in rgb.chunks_exact_mut(w * 3).enumerate() {
        for (x, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let c = 298 * (i32::from(luma[y * w + x]) - 16).max(0);
            let uv = (y / 2) * w + (x & !1);
            let d = i32::from(chroma[uv]) - 128;
            let e = i32::from(chroma[uv + 1]) - 128;
            px[0] = ((c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
            px[1] = ((c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
            px[2] = ((c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
        }
    }
}

/// Turns 10-bit HDR10 frames (PQ, BT.2020) into SDR BT.709 with the same ACES curve that live
/// recording uses.
struct HdrToSdr {
    /// PQ code value to light, where 1.0 is SDR white (203 nits).
    pq_to_linear: Vec<f32>,
    /// Light after tone mapping (0..1) to a gamma-coded value (0..1).
    to_srgb: Vec<f32>,
    out: Vec<u8>,
}

impl HdrToSdr {
    fn new() -> Self {
        let pq = |i: i32| {
            let p = (f64::from(i) / 1023.0).powf(1.0 / 78.84375);
            let y =
                ((p - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * p)).powf(1.0 / 0.1593017578125);
            (y * 10_000.0 / 203.0) as f32
        };
        let srgb = |i: i32| {
            let c = f64::from(i) / 4095.0;
            (if c <= 0.0031308 {
                c * 12.92
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            }) as f32
        };
        Self {
            pq_to_linear: (0..1024).map(pq).collect(),
            to_srgb: (0..4096).map(srgb).collect(),
            out: Vec::new(),
        }
    }

    /// Converts one P010 frame into tightly packed 8-bit NV12.
    fn convert(&mut self, src: &[u8], w: usize, h: usize, stride: usize, uv: usize) -> &[u8] {
        self.out.resize(w * h * 3 / 2, 128);
        let (pq_to_linear, to_srgb) = (&self.pq_to_linear, &self.to_srgb);
        let (luma, chroma) = self.out.split_at_mut(w * h);
        // Four bands of whole 2x2 blocks, one thread each. A single core is too slow for 1080p60.
        let blocks = (h / 2).div_ceil(4).max(1);
        std::thread::scope(|scope| {
            for (band, (luma, chroma)) in luma
                .chunks_mut(blocks * 2 * w)
                .zip(chroma.chunks_mut(blocks * w))
                .enumerate()
            {
                scope.spawn(move || {
                    let sample =
                        |at: usize| f32::from(u16::from_le_bytes([src[at], src[at + 1]]) >> 6);
                    for (row, chroma_row) in chroma.chunks_exact_mut(w).enumerate() {
                        let block_y = band * blocks + row;
                        for x in (0..w & !1).step_by(2) {
                            let uv_at = uv + block_y * stride + x * 2;
                            let cb = (sample(uv_at) - 512.0) / 896.0;
                            let cr = (sample(uv_at + 2) - 512.0) / 896.0;
                            let (mut sum_cb, mut sum_cr) = (0.0f32, 0.0f32);
                            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                                let at = (block_y * 2 + dy) * stride + (x + dx) * 2;
                                let y = (sample(at) - 64.0) / 876.0;
                                let lin =
                                    |v: f32| pq_to_linear[(v * 1023.0).clamp(0.0, 1023.0) as usize];
                                let r = lin(y + 1.4746 * cr);
                                let g = lin(y - 0.16455 * cb - 0.57135 * cr);
                                let b = lin(y + 1.8814 * cb);
                                let map = |v: f32| {
                                    let v = v.max(0.0);
                                    let t =
                                        (v * (2.51 * v + 0.03)) / (v * (2.43 * v + 0.59) + 0.14);
                                    to_srgb[(t.clamp(0.0, 1.0) * 4095.0) as usize]
                                };
                                // BT.2020 to BT.709 primaries, then the tone curve.
                                let r7 = map(1.6605 * r - 0.5876 * g - 0.0728 * b);
                                let g7 = map(-0.1246 * r + 1.1329 * g - 0.0083 * b);
                                let b7 = map(-0.0182 * r - 0.1006 * g + 1.1187 * b);
                                let y7 = 0.2126 * r7 + 0.7152 * g7 + 0.0722 * b7;
                                luma[(row * 2 + dy) * w + x + dx] = (16.5 + 219.0 * y7) as u8;
                                sum_cb += (b7 - y7) / 1.8556;
                                sum_cr += (r7 - y7) / 1.5748;
                            }
                            chroma_row[x] = (128.5 + 224.0 * sum_cb / 4.0) as u8;
                            chroma_row[x + 1] = (128.5 + 224.0 * sum_cr / 4.0) as u8;
                        }
                    }
                });
            }
        });
        &self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [u8; 3] = [63, 102, 240];
    const BLUE: [u8; 3] = [32, 240, 118];

    /// 30 pictures, red on the left half and blue on the right half, with a quiet tone.
    fn write_clip(path: &Path, w: usize, h: usize, frame_hns: i64) {
        ensure_mf_started().expect("MF");
        let settings = TranscodeSettings {
            video_kbps: 4_000,
            audio_kbps: 128,
            target_height: None,
            vertical_9x16: false,
            halve_fps: false,
        };
        let sink =
            Mp4Sink::create(path, w as u32, h as u32, 30, &settings, true, None).expect("sink");
        let mut frame = Vec::new();
        for y in 0..h * 3 / 2 {
            for x in 0..w {
                let color = if x < w / 2 { RED } else { BLUE };
                frame.push(if y < h { color[0] } else { color[1 + (x & 1)] });
            }
        }
        let sound = (frame_hns * i64::from(AUDIO_RATE) + HNS_PER_SEC / 2) / HNS_PER_SEC;
        for i in 0..30i64 {
            sink.write(sink.video, &frame, i * frame_hns, frame_hns)
                .expect("video");
            let tone: Vec<u8> = (0..sound)
                .flat_map(|n| {
                    let t = (i * sound + n) as f32 / AUDIO_RATE as f32;
                    let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                    [s.to_le_bytes(), s.to_le_bytes()].concat()
                })
                .collect();
            sink.write(sink.audio.expect("audio"), &tone, i * frame_hns, frame_hns)
                .expect("audio");
        }
        sink.finish().expect("finish");
    }

    #[test]
    fn export_keeps_colors_when_the_decoder_pads_the_frame() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("in.mp4"), dir.path().join("out.mp4"));
        // Neither side is a multiple of 16, so the decoder adds padding on both.
        write_clip(&src, 854, 360, 333_333);
        let info = crate::trim::probe_mp4(&src).expect("probe");
        assert_eq!((info.width, info.height), (854, 360));
        let settings = TranscodeSettings {
            video_kbps: 1_500,
            audio_kbps: 96,
            target_height: Some(240),
            vertical_9x16: false,
            halve_fps: false,
        };
        for gpu in [None, Gpu::new().ok()] {
            let job = ExportJob::default();
            let done = transcode_pass(&src, &dst, &settings, &info, &job, gpu.as_ref());
            // CI machines have a display adapter that can do nothing with video.
            if gpu.is_some() && std::env::var_os("CI").is_some() && done.is_err() {
                continue;
            }
            done.expect("transcode");
            assert!(job.percent() > 90);
            check_exported_clip(&dst);
        }

        // A cancelled export leaves nothing behind.
        let job = ExportJob::default();
        job.cancel();
        let again = dir.path().join("cancelled.mp4");
        assert!(matches!(
            transcode_mp4_native(&src, &again, &settings, &info, &job),
            Err(ExportError::Cancelled)
        ));
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 2);
    }

    #[test]
    fn a_gif_runs_as_long_as_its_clip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("in.mp4"), dir.path().join("out.gif"));
        for frame_hns in [333_333i64, 2_000_000] {
            write_clip(&src, 320, 180, frame_hns);
            let secs = frame_hns as f64 * 30.0 / HNS_PER_SEC as f64;
            export_gif_native(&src, &dst, secs, &ExportJob::default()).expect("gif");
            let gif = std::fs::read(&dst).expect("read");
            let shown_cs: u32 = gif
                .windows(13)
                .filter(|w| w[..4] == [0x21, 0xF9, 4, 4] && w[6..] == [0, 0, 0x2C, 0, 0, 0, 0])
                .map(|w| u32::from(u16::from_le_bytes([w[4], w[5]])))
                .sum();
            let want = (secs * 100.0).round() as u32;
            assert!(shown_cs.abs_diff(want) <= 8, "{shown_cs} instead of {want}");
        }
    }

    fn check_exported_clip(dst: &Path) {
        let out = crate::trim::probe_mp4(dst).expect("probe out");
        assert_eq!(out.height, 240);
        assert_eq!(out.audio_track_names.len(), 1);
        assert!((950..=1_100).contains(&out.duration_ms), "{out:?}");

        let mut clip = ClipReader::open(dst, false, &[], None).expect("open");
        let (w, h) = (clip.width, clip.height);
        let mut frames = 0;
        while let Some((_, sample)) = clip.read(VIDEO_STREAM).expect("read") {
            frames += 1;
            clip.with_nv12(&sample, |px, stride, uv| {
                for y in [8, h / 2, h - 8] {
                    for (x, want) in [(w / 4, RED), (w * 3 / 4, BLUE)] {
                        let at = uv + y / 2 * stride + (x & !1);
                        for (got, want) in [px[y * stride + x], px[at], px[at + 1]].iter().zip(want)
                        {
                            assert!(got.abs_diff(want) <= 6, "at {x},{y}: {got} != {want}");
                        }
                    }
                }
            })
            .expect("frame");
        }
        assert_eq!(frames, 30);
    }

    #[test]
    fn the_uv_plane_is_found_for_every_padding() {
        let layout = |w: usize, h: usize, stride: usize, rows: usize| {
            uv_plane_offset(stride * rows * 3 / 2, stride, w, h) == Some(stride * rows)
        };
        assert!(layout(1920, 1080, 1920, 1080));
        assert!(layout(1920, 1080, 1920, 1088));
        assert!(layout(1920, 1080, 1920, 1152));
        assert!(layout(1920 * 2, 1080, 1920 * 2, 1152), "10-bit 1080p");
        assert!(layout(3840 * 2, 2160, 8192, 2176), "10-bit 4K");
        assert!(!layout(1920, 1080, 1920, 1000), "too small");
        assert_eq!(uv_plane_offset(100, 0, 10, 10), None);
    }

    #[test]
    fn mixer_adds_tracks_by_time_and_clips_instead_of_wrapping() {
        let pcm = |v: i16, frames: usize| v.to_le_bytes().repeat(frames * 2);
        let mut mixer = AudioMixer::new(2);
        mixer.add(0, 0, &pcm(30_000, 480));
        assert!(mixer.take_ready().is_none(), "track 2 has not arrived yet");
        // The second track starts 5 ms later.
        mixer.add(1, 50_000, &pcm(10_000, 480));
        let (at, out) = mixer.take_ready().expect("mix");
        let sample = |frame: usize| i16::from_le_bytes([out[frame * 4], out[frame * 4 + 1]]);
        assert_eq!((at, out.len()), (0, 480 * 4));
        assert_eq!((sample(0), sample(300)), (30_000, i16::MAX));
        // Once the first track ends, the rest of the second one still comes out.
        mixer.read_to[0] = i64::MAX;
        let (at, out) = mixer.take_ready().expect("tail");
        assert_eq!((at, out.len()), (480, 240 * 4));
        // The video is longer than both.
        mixer.read_to[1] = i64::MAX;
        mixer.fill_to(1_000);
        assert_eq!(mixer.take_ready(), Some((720, pcm(0, 280))));

        // Sound from before the start, and sound that comes twice, is not added on top.
        let mut mixer = AudioMixer::new(1);
        mixer.add(0, -100_000, &pcm(9, 480));
        mixer.add(0, -50_000, &pcm(100, 480));
        mixer.add(0, 0, &pcm(100, 480));
        let (at, out) = mixer.take_ready().expect("mix");
        assert_eq!((at, out), (0, pcm(100, 480)));
    }

    #[test]
    fn scaler_keeps_flat_brightness_at_every_ratio() {
        for (src, dst) in [(1920, 1280), (640, 1080), (100, 100), (7, 64)] {
            let f = AxisFilter::new(0, src, dst);
            assert!(f.first.iter().all(|&s| s + f.taps <= src));
            assert!(f
                .weights
                .chunks(f.taps)
                .all(|w| w.iter().map(|&v| u32::from(v)).sum::<u32>() == 256));
        }
    }

    #[test]
    fn hdr_white_and_black_map_to_sdr_levels() {
        // PQ codes for 0, 203 (SDR white) and 1000 nits, on a 2x2 gray frame.
        let mut hdr = HdrToSdr::new();
        let mut luma = |nits_code: f64| {
            let y = ((64.0 + 876.0 * nits_code) as u16) << 6;
            let gray = 512u16 << 6;
            let p010: Vec<u8> = [y, y, y, y, gray, gray]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let out = hdr.convert(&p010, 2, 2, 4, 8).to_vec();
            assert!(out[4].abs_diff(128) <= 1 && out[5].abs_diff(128) <= 1);
            out[0]
        };
        let (black, white, bright) = (luma(0.0), luma(0.5807), luma(0.7518));
        assert!(black <= 17, "{black}");
        assert!((205..=220).contains(&white), "{white}");
        assert!(bright > white && bright <= 235, "{bright}");
    }
}
