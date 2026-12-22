use std::collections::HashMap;

use qlen_capture::win::CropRect;
use qlen_core::{ColorSpace, HdrMode};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SAMPLER_DESC,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC,
};

use crate::{EncodeError, EncodeResult};

/// Embedded HLSL shader for GPU-only HDR (linear scRGB 80-nit=1.0) -> SDR Rec.709 ACES tone-mapping
/// (ZergVOD Lesson #7: prevents washed-out/blown-out clips on OLED HDR monitors with 0% CPU cost).
const HDR_TONEMAP_HLSL: &str = r#"
Texture2D<float4> srcTex : register(t0);
SamplerState linSamp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float3 ACESFilm(float3 x) {
    float a = 2.51;
    float b = 0.03;
    float c = 2.43;
    float d = 0.59;
    float e = 0.14;
    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
}

float3 LinearToSRGB(float3 c) {
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(max(c, 0.0), 1.0 / 2.4) - 0.055;
    return lerp(lo, hi, step(0.0031308, c));
}

float4 PSMain(VSOut inp) : SV_Target {
    float4 hdr = srcTex.Sample(linSamp, inp.uv);
    // Windows scRGB uses 1.0 = 80 nits; normalize around 203-nit SDR reference white (~2.54x)
    float3 rgb = max(hdr.rgb, 0.0) * (80.0 / 203.0);
    float3 mapped = ACESFilm(rgb);
    float3 sdr = LinearToSRGB(mapped);
    return float4(sdr, 1.0);
}
"#;

/// Embedded HLSL shader for GPU-only native 10-bit HDR10 encoding:
/// Windows linear scRGB (`1.0 = 80 nits`, Rec.709 primaries) -> Rec.2020 primaries ->
/// SMPTE ST 2084 PQ OETF -> `R10G10B10A2_UNORM` for 10-bit `P010` HEVC Main10 / AV1 output.
const HDR_PQ_HLSL: &str = r#"
Texture2D<float4> srcTex : register(t0);
SamplerState linSamp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float3 Rec709ToRec2020(float3 rgb) {
    float3 r2020;
    r2020.r = dot(rgb, float3(0.6274040, 0.3292820, 0.0433136));
    r2020.g = dot(rgb, float3(0.0690970, 0.9195400, 0.0113612));
    r2020.b = dot(rgb, float3(0.0163916, 0.0880132, 0.8955950));
    return max(r2020, 0.0);
}

float3 LinearToPQ(float3 l) {
    // SMPTE ST 2084 constants
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 y = pow(saturate(l), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

float4 PSMain(VSOut inp) : SV_Target {
    float4 hdr = srcTex.Sample(linSamp, inp.uv);
    // scRGB 1.0 = 80 nits; PQ 1.0 = 10,000 nits.
    float3 rec2020 = Rec709ToRec2020(max(hdr.rgb, 0.0)) * (80.0 / 10000.0);
    float3 pq = LinearToPQ(rec2020);
    return float4(pq, 1.0);
}
"#;

struct HdrShaderPass {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    out_tex: ID3D11Texture2D,
    out_rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
    is_pq: bool,
}

/// 100% GPU-resident converter: WGC `BGRA8`/`RGBA16F` -> hardware `NV12` VRAM textures for MF MFT.
pub struct GpuNv12Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out_width: u32,
    out_height: u32,
    /// Ring of VRAM NV12 textures so the async MF encoder never overwrites an in-flight input.
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool_idx: usize,
    /// Cached input views keyed by `(raw_ptr, width, height, format)` and cleared on resize.
    input_view_cache: HashMap<(usize, u32, u32, i32), ID3D11VideoProcessorInputView>,
    last_src_dims: (u32, u32),
    hdr_pass: Option<HdrShaderPass>,
}

impl GpuNv12Converter {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        src_width: u32,
        src_height: u32,
        out_width: u32,
        out_height: u32,
        ten_bit_p010: bool,
    ) -> EncodeResult<Self> {
        let out_width = out_width & !1; // NV12/P010 require even dimensions
        let out_height = out_height & !1;
        let out_format = if ten_bit_p010 {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| EncodeError::InitFailed(format!("QI ID3D11VideoDevice failed: {e}")))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| EncodeError::InitFailed(format!("QI ID3D11VideoContext failed: {e}")))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: src_width.max(16),
            InputHeight: src_height.max(16),
            OutputWidth: out_width.max(16),
            OutputHeight: out_height.max(16),
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            ..Default::default()
        };

        let vp_enum = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| {
                    EncodeError::InitFailed(format!("CreateVideoProcessorEnumerator failed: {e}"))
                })?
        };
        let vp = unsafe {
            video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| EncodeError::InitFailed(format!("CreateVideoProcessor failed: {e}")))?
        };

        // 8 VRAM NV12 surfaces: generous headroom so async NVENC/AMF/QSV MFTs never read an
        // in-flight texture being overwritten by the next frame.
        const NV12_POOL_SIZE: usize = 8;
        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: out_width,
            Height: out_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: out_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        vpov_desc.Anonymous.Texture2D.MipSlice = 0;

        for _ in 0..NV12_POOL_SIZE {
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    .map_err(|e| {
                        EncodeError::InitFailed(format!("CreateTexture2D(NV12) failed: {e}"))
                    })?;
            }
            let tex = tex.ok_or_else(|| EncodeError::InitFailed("null NV12 texture".into()))?;
            let mut vpov: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device
                    .CreateVideoProcessorOutputView(&tex, &vp_enum, &vpov_desc, Some(&mut vpov))
                    .map_err(|e| {
                        EncodeError::InitFailed(format!(
                            "CreateVideoProcessorOutputView failed: {e}"
                        ))
                    })?;
            }
            let vpov = vpov
                .ok_or_else(|| EncodeError::InitFailed("null VideoProcessorOutputView".into()))?;
            nv12_pool.push((tex, vpov));
        }

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            vp_enum,
            vp,
            out_width,
            out_height,
            nv12_pool,
            pool_idx: 0,
            input_view_cache: HashMap::with_capacity(8),
            last_src_dims: (src_width, src_height),
            hdr_pass: None,
        })
    }

    /// Converts a GPU-resident WGC texture (SDR BGRA8 or HDR RGBA16F) into an NV12 GPU texture
    /// with optional crop/scale and zero CPU pixel copies.
    pub fn convert_to_nv12(
        &mut self,
        src_tex: &ID3D11Texture2D,
        color_space: ColorSpace,
        hdr_mode: HdrMode,
        crop: Option<CropRect>,
    ) -> EncodeResult<ID3D11Texture2D> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }

        // Rebuild video processor enumerator/views whenever source dimensions change (e.g.
        // user resizes a captured window or game switches fullscreen resolution) so AMD/Intel/NVIDIA
        // drivers never reject VideoProcessorBlt with E_INVALIDARG.
        if (src_desc.Width, src_desc.Height) != self.last_src_dims {
            self.recreate_video_processor(src_desc.Width, src_desc.Height)?;
        }

        // Run GPU HLSL HDR pass when source is scRGB HDR:
        // - ToneMapSdr -> ACES Rec.709 BGRA8
        // - PreserveHdr10 -> Rec.2020 SMPTE ST 2084 PQ R10G10B10A2_UNORM for 10-bit P010 output
        let vp_source_tex: ID3D11Texture2D = if color_space.is_hdr() {
            let want_pq = hdr_mode == HdrMode::PreserveHdr10;
            self.run_hdr_pass(src_tex, src_desc.Width, src_desc.Height, want_pq)?
        } else {
            src_tex.clone()
        };

        let mut vp_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            vp_source_tex.GetDesc(&mut vp_desc);
        }
        let tex_key = (
            vp_source_tex.as_raw() as usize,
            vp_desc.Width,
            vp_desc.Height,
            vp_desc.Format.0,
        );
        if self.input_view_cache.len() >= 8 && !self.input_view_cache.contains_key(&tex_key) {
            self.input_view_cache.clear();
        }
        let vpiv = if let Some(cached) = self.input_view_cache.get(&tex_key) {
            cached.clone()
        } else {
            let mut vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            vpiv_desc.Anonymous.Texture2D.MipSlice = 0;

            let mut created = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(
                        &vp_source_tex,
                        &self.vp_enum,
                        &vpiv_desc,
                        Some(&mut created),
                    )
                    .map_err(|e| {
                        EncodeError::EncodeFailed(format!(
                            "CreateVideoProcessorInputView failed: {e}"
                        ))
                    })?;
            }
            let view = created
                .ok_or_else(|| EncodeError::EncodeFailed("null VideoProcessorInputView".into()))?;
            self.input_view_cache.insert(tex_key, view.clone());
            view
        };

        let (nv12_tex, vpov) = &self.nv12_pool[self.pool_idx];
        let result_tex = nv12_tex.clone();
        let vpov_ref = vpov.clone();
        self.pool_idx = (self.pool_idx + 1) % self.nv12_pool.len();

        let src_rect = match crop {
            Some(c) => {
                let left = c.x.min(src_desc.Width.saturating_sub(2));
                let top = c.y.min(src_desc.Height.saturating_sub(2));
                let right =
                    c.x.saturating_add(c.width)
                        .min(src_desc.Width)
                        .max(left.saturating_add(2).min(src_desc.Width));
                let bottom =
                    c.y.saturating_add(c.height)
                        .min(src_desc.Height)
                        .max(top.saturating_add(2).min(src_desc.Height));
                RECT {
                    left: left as i32,
                    top: top as i32,
                    right: right as i32,
                    bottom: bottom as i32,
                }
            }
            None => RECT {
                left: 0,
                top: 0,
                right: src_desc.Width as i32,
                bottom: src_desc.Height as i32,
            },
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: self.out_width as i32,
            bottom: self.out_height as i32,
        };

        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(vpiv)),
            ..Default::default()
        }];

        unsafe {
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.vp,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context
                .VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&self.vp, true, Some(&dst_rect));

            let blt_res = self
                .video_context
                .VideoProcessorBlt(&self.vp, &vpov_ref, 0, &streams);
            // Release ManuallyDrop input surface view cleanly even on error.
            let [stream] = streams;
            let _ = std::mem::ManuallyDrop::into_inner(stream.pInputSurface);
            blt_res
                .map_err(|e| EncodeError::EncodeFailed(format!("VideoProcessorBlt failed: {e}")))?;
            // Ensure the D3D11 VideoProcessor commands are flushed before MF's D3D11 context reads NV12.
            self.context.Flush();
        }

        Ok(result_tex)
    }

    fn recreate_video_processor(&mut self, src_width: u32, src_height: u32) -> EncodeResult<()> {
        self.input_view_cache.clear();
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: src_width.max(16),
            InputHeight: src_height.max(16),
            OutputWidth: self.out_width.max(16),
            OutputHeight: self.out_height.max(16),
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            ..Default::default()
        };
        let vp_enum = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| {
                    EncodeError::EncodeFailed(format!(
                        "CreateVideoProcessorEnumerator(resize) failed: {e}"
                    ))
                })?
        };
        let vp = unsafe {
            self.video_device
                .CreateVideoProcessor(&vp_enum, 0)
                .map_err(|e| {
                    EncodeError::EncodeFailed(format!("CreateVideoProcessor(resize) failed: {e}"))
                })?
        };
        let mut vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        vpov_desc.Anonymous.Texture2D.MipSlice = 0;

        for (tex, vpov) in &mut self.nv12_pool {
            let mut new_vpov: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorOutputView(
                        &*tex,
                        &vp_enum,
                        &vpov_desc,
                        Some(&mut new_vpov),
                    )
                    .map_err(|e| {
                        EncodeError::EncodeFailed(format!(
                            "CreateVideoProcessorOutputView(resize) failed: {e}"
                        ))
                    })?;
            }
            *vpov = new_vpov
                .ok_or_else(|| EncodeError::EncodeFailed("null VideoProcessorOutputView".into()))?;
        }
        self.vp_enum = vp_enum;
        self.vp = vp;
        self.last_src_dims = (src_width, src_height);
        Ok(())
    }

    fn run_hdr_pass(
        &mut self,
        src_hdr: &ID3D11Texture2D,
        width: u32,
        height: u32,
        is_pq: bool,
    ) -> EncodeResult<ID3D11Texture2D> {
        let needs_init = match &self.hdr_pass {
            Some(p) => p.width != width || p.height != height || p.is_pq != is_pq,
            None => true,
        };
        if needs_init {
            self.hdr_pass = Some(compile_hdr_shader_pass(&self.device, width, height, is_pq)?);
        }
        let pass = self
            .hdr_pass
            .as_ref()
            .ok_or_else(|| EncodeError::EncodeFailed("HDR pass missing".into()))?;

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            self.device
                .CreateShaderResourceView(src_hdr, None, Some(&mut srv))
                .map_err(|e| {
                    EncodeError::EncodeFailed(format!("CreateShaderResourceView(HDR) failed: {e}"))
                })?;
        }
        let srv = srv.ok_or_else(|| EncodeError::EncodeFailed("null HDR SRV".into()))?;

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            self.context
                .OMSetRenderTargets(Some(&[Some(pass.out_rtv.clone())]), None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&pass.vs, None);
            self.context.PSSetShader(&pass.ps, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(pass.sampler.clone())]));
            self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
            self.context.Draw(3, 0);
            // Unbind SRV & RTV cleanly so VideoProcessor can read the output texture immediately.
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetRenderTargets(Some(&[None]), None);
        }

        Ok(pass.out_tex.clone())
    }
}

fn compile_hdr_shader_pass(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    is_pq: bool,
) -> EncodeResult<HdrShaderPass> {
    let hlsl = if is_pq { HDR_PQ_HLSL } else { HDR_TONEMAP_HLSL };
    let out_fmt: DXGI_FORMAT = if is_pq {
        DXGI_FORMAT_R10G10B10A2_UNORM
    } else {
        DXGI_FORMAT_B8G8R8A8_UNORM
    };
    let vs_blob = compile_hlsl(hlsl, b"VSMain\0", b"vs_5_0\0")?;
    let ps_blob = compile_hlsl(hlsl, b"PSMain\0", b"ps_5_0\0")?;

    let mut vs: Option<ID3D11VertexShader> = None;
    let mut ps: Option<ID3D11PixelShader> = None;
    unsafe {
        device
            .CreateVertexShader(&vs_blob, None, Some(&mut vs))
            .map_err(|e| EncodeError::InitFailed(format!("CreateVertexShader failed: {e}")))?;
        device
            .CreatePixelShader(&ps_blob, None, Some(&mut ps))
            .map_err(|e| EncodeError::InitFailed(format!("CreatePixelShader failed: {e}")))?;
    }
    let vs = vs.ok_or_else(|| EncodeError::InitFailed("null VS".into()))?;
    let ps = ps.ok_or_else(|| EncodeError::InitFailed("null PS".into()))?;

    let samp_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut sampler: Option<ID3D11SamplerState> = None;
    unsafe {
        device
            .CreateSamplerState(&samp_desc, Some(&mut sampler))
            .map_err(|e| EncodeError::InitFailed(format!("CreateSamplerState failed: {e}")))?;
    }
    let sampler = sampler.ok_or_else(|| EncodeError::InitFailed("null sampler".into()))?;

    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(16),
        Height: height.max(16),
        MipLevels: 1,
        ArraySize: 1,
        Format: out_fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut out_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut out_tex))
            .map_err(|e| {
                EncodeError::InitFailed(format!("CreateTexture2D(HDR out) failed: {e}"))
            })?;
    }
    let out_tex = out_tex.ok_or_else(|| EncodeError::InitFailed("null HDR out texture".into()))?;

    let mut out_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(&out_tex, None, Some(&mut out_rtv))
            .map_err(|e| EncodeError::InitFailed(format!("CreateRenderTargetView failed: {e}")))?;
    }
    let out_rtv = out_rtv.ok_or_else(|| EncodeError::InitFailed("null HDR RTV".into()))?;

    Ok(HdrShaderPass {
        vs,
        ps,
        sampler,
        out_tex,
        out_rtv,
        width,
        height,
        is_pq,
    })
}

fn compile_hlsl(source: &str, entry_z: &[u8], target_z: &[u8]) -> EncodeResult<Vec<u8>> {
    let mut code = None;
    let mut err_blob = None;
    let res = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_z.as_ptr()),
            PCSTR(target_z.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut err_blob),
        )
    };
    if let Err(e) = res {
        let msg = err_blob
            .map(|b| unsafe {
                let s = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(s).into_owned()
            })
            .unwrap_or_else(|| e.to_string());
        return Err(EncodeError::InitFailed(format!(
            "HLSL compile error: {msg}"
        )));
    }
    let blob =
        code.ok_or_else(|| EncodeError::InitFailed("D3DCompile returned null blob".into()))?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
            .to_vec()
    };
    Ok(bytes)
}

/// CPU staging + BT.709 BGRA -> NV12 fallback converter used ONLY when no Hardware MFT works
/// (e.g. VMs, RDP, Radeon RX 6400/6500 XT, NVIDIA MX-series GPUs, or basic display drivers).
pub struct CpuNv12Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    out_width: u32,
    out_height: u32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    nv12_buf: Vec<u8>,
}

impl CpuNv12Converter {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        out_width: u32,
        out_height: u32,
    ) -> Self {
        let out_width = (out_width & !1).max(16);
        let out_height = (out_height & !1).max(16);
        let nv12_size = (out_width as usize) * (out_height as usize) * 3 / 2;
        Self {
            device,
            context,
            out_width,
            out_height,
            staging: None,
            nv12_buf: vec![0u8; nv12_size],
        }
    }

    pub fn convert_to_nv12_bytes(
        &mut self,
        src_tex: &ID3D11Texture2D,
        crop: Option<CropRect>,
    ) -> EncodeResult<&[u8]> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let src_w = src_desc.Width.max(2);
        let src_h = src_desc.Height.max(2);

        let needs_staging = match &self.staging {
            Some((_, w, h)) => *w != src_w || *h != src_h,
            None => true,
        };
        if needs_staging {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: src_w,
                Height: src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))
                    .map_err(|e| {
                        EncodeError::EncodeFailed(format!("CreateTexture2D(staging) failed: {e}"))
                    })?;
            }
            let tex =
                tex.ok_or_else(|| EncodeError::EncodeFailed("null staging texture".into()))?;
            self.staging = Some((tex, src_w, src_h));
        }

        let staging_tex = &self
            .staging
            .as_ref()
            .ok_or_else(|| EncodeError::EncodeFailed("staging missing".into()))?
            .0;

        let (crop_x, crop_y, crop_w, crop_h) = match crop {
            Some(c) => {
                let left = c.x.min(src_w.saturating_sub(2));
                let top = c.y.min(src_h.saturating_sub(2));
                let right =
                    c.x.saturating_add(c.width)
                        .min(src_w)
                        .max(left.saturating_add(2).min(src_w));
                let bottom =
                    c.y.saturating_add(c.height)
                        .min(src_h)
                        .max(top.saturating_add(2).min(src_h));
                (left, top, right - left, bottom - top)
            }
            None => (0, 0, src_w, src_h),
        };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(staging_tex, src_tex);
            self.context
                .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| EncodeError::EncodeFailed(format!("Map(staging) failed: {e}")))?;
        }

        let row_pitch = mapped.RowPitch as usize;
        let out_w = self.out_width as usize;
        let out_h = self.out_height as usize;
        let y_plane_len = out_w * out_h;
        let is_bgra8 = src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;

        if !mapped.pData.is_null() && is_bgra8 {
            let src_bytes = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), row_pitch * src_h as usize)
            };
            let (y_plane, uv_plane) = self.nv12_buf.split_at_mut(y_plane_len);

            // Fast integer BT.709 studio-range BGRA8 -> NV12 conversion.
            for dy in 0..out_h {
                let sy = (crop_y as usize) + (dy * (crop_h as usize)) / out_h;
                let row_off = sy * row_pitch;
                let y_row = &mut y_plane[dy * out_w..(dy + 1) * out_w];
                let write_uv = (dy & 1) == 0;
                let mut uv_row = if write_uv {
                    Some(&mut uv_plane[(dy / 2) * out_w..(dy / 2 + 1) * out_w])
                } else {
                    None
                };

                for dx in 0..out_w {
                    let sx = (crop_x as usize) + (dx * (crop_w as usize)) / out_w;
                    let px = row_off + sx * 4;
                    let b = i32::from(src_bytes[px]);
                    let g = i32::from(src_bytes[px + 1]);
                    let r = i32::from(src_bytes[px + 2]);

                    let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                    y_row[dx] = y.clamp(16, 235) as u8;

                    if let Some(ref mut uv) = uv_row {
                        if (dx & 1) == 0 {
                            let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                            uv[dx] = u.clamp(16, 240) as u8;
                            uv[dx + 1] = v.clamp(16, 240) as u8;
                        }
                    }
                }
            }
        } else {
            // Non-BGRA8 fallback fill (mid-gray neutral frame rather than panicking).
            self.nv12_buf[..y_plane_len].fill(16);
            self.nv12_buf[y_plane_len..].fill(128);
        }

        unsafe {
            self.context.Unmap(staging_tex, 0);
        }

        Ok(&self.nv12_buf)
    }
}
