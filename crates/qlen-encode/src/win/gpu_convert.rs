use std::collections::HashMap;

use qlen_capture::win::CropRect;
use qlen_core::{ColorSpace, HdrMode};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RESOURCE_MISC_SHARED, D3D11_RTV_DIMENSION_TEXTURE2D,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use crate::{fit_picture, EncodeError, EncodeResult};

/// Where the picture goes in the output.
fn fit_rect(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> RECT {
    let (x, y, w, h) = fit_picture((src_w, src_h), (out_w, out_h));
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    }
}

/// Embedded HLSL shader for GPU-only HDR (linear scRGB 80-nit=1.0) -> SDR Rec.709 ACES tone-mapping
/// (prevents washed-out/blown-out clips on OLED HDR monitors with 0% CPU cost).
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

/// RGB to NV12 or P010 with plain shaders: BT.709 or BT.2020, 16-235 range, chroma placed as H.264
/// and HEVC expect it (left). The same on every graphics card, and it costs the CPU a fifth of
/// what a driver's video processor does.
const NV12_HLSL: &str = r#"
Texture2D<float4> srcTex : register(t0);
SamplerState linSamp : register(s0);
cbuffer Params : register(b0) {
    float4 crop;   // offset, size (0..1)
    float4 luma;   // red, green, blue weights, size of one code step
    float4 range;  // luma offset and scale, chroma offset and scale, in code steps
    float4 texel;  // width of one output pixel, half the width of a source pixel
};

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    float2 t = float2((id << 1) & 2, id & 2);
    o.uv = crop.xy + t * crop.zw;
    o.pos = float4(t * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float4 PSLuma(VSOut inp) : SV_Target {
    float y = dot(srcTex.Sample(linSamp, inp.uv).rgb, luma.rgb);
    return floor(range.x + range.y * y + 0.5) * luma.w;
}

float4 PSChroma(VSOut inp) : SV_Target {
    float left = max(inp.uv.x - texel.x, crop.x + texel.y);
    float3 rgb = 0.5 * (srcTex.Sample(linSamp, inp.uv).rgb
                      + srcTex.Sample(linSamp, float2(left, inp.uv.y)).rgb);
    float y = dot(rgb, luma.rgb);
    float2 c = (rgb.br - y) / (2.0 * (1.0 - luma.br));
    return float4(floor(range.z + range.w * c + 0.5) * luma.w, 0.0, 0.0);
}
"#;

struct Nv12Shaders {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_luma: ID3D11PixelShader,
    ps_chroma: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    params: ID3D11Buffer,
    /// What `params` holds now.
    current: [f32; 16],
    /// Luma and chroma views of each texture in the pool.
    targets: Vec<[ID3D11RenderTargetView; 2]>,
    /// Views of the few source textures. Each view keeps its texture alive, so a key stays valid.
    sources: HashMap<usize, ID3D11ShaderResourceView>,
    ten_bit: bool,
}

impl Nv12Shaders {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        pool: &[(ID3D11Texture2D, ID3D11VideoProcessorOutputView)],
        ten_bit: bool,
    ) -> EncodeResult<Self> {
        let init = |what: &'static str| {
            move |e: windows::core::Error| EncodeError::InitFailed(format!("{what}: {e}"))
        };
        let null = || EncodeError::InitFailed("null NV12 shader object".into());
        let formats = if ten_bit {
            [DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM]
        } else {
            [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM]
        };
        let view = |tex: &ID3D11Texture2D, format| {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut rtv = None;
            unsafe { device.CreateRenderTargetView(tex, Some(&desc), Some(&mut rtv)) }
                .map_err(init("NV12 plane view"))?;
            rtv.ok_or_else(null)
        };
        let targets = pool
            .iter()
            .map(|(tex, _)| Ok([view(tex, formats[0])?, view(tex, formats[1])?]))
            .collect::<EncodeResult<Vec<_>>>()?;

        let vs_code = compile_hlsl(NV12_HLSL, b"VSMain\0", b"vs_5_0\0")?;
        let luma_code = compile_hlsl(NV12_HLSL, b"PSLuma\0", b"ps_5_0\0")?;
        let chroma_code = compile_hlsl(NV12_HLSL, b"PSChroma\0", b"ps_5_0\0")?;
        let params_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<[f32; 16]>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut vs, mut ps_luma, mut ps_chroma, mut params) = (None, None, None, None);
        unsafe {
            device
                .CreateVertexShader(&vs_code, None, Some(&mut vs))
                .map_err(init("NV12 vertex shader"))?;
            device
                .CreatePixelShader(&luma_code, None, Some(&mut ps_luma))
                .map_err(init("NV12 luma shader"))?;
            device
                .CreatePixelShader(&chroma_code, None, Some(&mut ps_chroma))
                .map_err(init("NV12 chroma shader"))?;
            device
                .CreateBuffer(&params_desc, None, Some(&mut params))
                .map_err(init("NV12 parameters"))?;
        }
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vs: vs.ok_or_else(null)?,
            ps_luma: ps_luma.ok_or_else(null)?,
            ps_chroma: ps_chroma.ok_or_else(null)?,
            sampler: create_linear_sampler(device)?,
            params: params.ok_or_else(null)?,
            current: [0.0; 16],
            targets,
            sources: HashMap::new(),
            ten_bit,
        })
    }

    /// Draws `src_rect` of the source into `dst_rect` of pool texture `index`.
    fn draw(
        &mut self,
        src: &ID3D11Texture2D,
        (src_w, src_h): (u32, u32),
        src_rect: RECT,
        dst_rect: RECT,
        index: usize,
        has_bars: bool,
    ) -> EncodeResult<()> {
        let context = &self.context;
        let (w, h) = (src_w as f32, src_h as f32);
        let crop_w = (src_rect.right - src_rect.left) as f32 / w;
        let dst_w = (dst_rect.right - dst_rect.left) as f32;
        // Code steps: 8 bits fill the byte. 10 bits sit in the top of 16.
        let (weights, step, range) = if self.ten_bit {
            let step = 64.0 / 65_535.0;
            ([0.2627, 0.678, 0.0593], step, [64.0, 876.0, 512.0, 896.0])
        } else {
            let step = 1.0 / 255.0;
            ([0.2126, 0.7152, 0.0722], step, [16.0, 219.0, 128.0, 224.0])
        };
        #[rustfmt::skip]
        let params = [
            src_rect.left as f32 / w,
            src_rect.top as f32 / h,
            crop_w,
            (src_rect.bottom - src_rect.top) as f32 / h,
            weights[0], weights[1], weights[2], step,
            range[0], range[1], range[2], range[3],
            crop_w / dst_w, 0.5 / w, 0.0, 0.0,
        ];

        let key = src.as_raw() as usize;
        if self.sources.len() >= 8 && !self.sources.contains_key(&key) {
            self.sources.clear();
        }
        let source = match self.sources.get(&key) {
            Some(view) => view.clone(),
            None => {
                let mut view = None;
                unsafe {
                    self.device
                        .CreateShaderResourceView(src, None, Some(&mut view))
                }
                .map_err(|e| EncodeError::EncodeFailed(format!("source view: {e}")))?;
                let view =
                    view.ok_or_else(|| EncodeError::EncodeFailed("null source view".into()))?;
                self.sources.insert(key, view.clone());
                view
            }
        };

        let viewport = |div: f32| D3D11_VIEWPORT {
            TopLeftX: dst_rect.left as f32 / div,
            TopLeftY: dst_rect.top as f32 / div,
            Width: (dst_rect.right - dst_rect.left) as f32 / div,
            Height: (dst_rect.bottom - dst_rect.top) as f32 / div,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let [luma, chroma] = &self.targets[index];
        unsafe {
            if self.current != params {
                context.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
                self.current = params;
            }
            if has_bars {
                context.ClearRenderTargetView(luma, &[range[0] * step; 4]);
                context.ClearRenderTargetView(chroma, &[range[2] * step; 4]);
            }
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(source)]));
            for (target, shader, div) in
                [(luma, &self.ps_luma, 1.0), (chroma, &self.ps_chroma, 2.0)]
            {
                context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                context.RSSetViewports(Some(&[viewport(div)]));
                context.PSSetShader(shader, None);
                context.Draw(3, 0);
            }
            // The capture and the encoder use these textures next.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(Some(&[None]), None);
        }
        Ok(())
    }
}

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

/// Pictures that can wait in the encoder, plus the one being drawn.
pub const NV12_POOL_SIZE: usize = 8;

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
    /// `None` if this graphics card cannot draw into NV12. The video processor does it then.
    shaders: Option<Nv12Shaders>,
}

impl GpuNv12Converter {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        (src_width, src_height): (u32, u32),
        (out_width, out_height): (u32, u32),
        ten_bit_p010: bool,
        pool_size: usize,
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

        let mut nv12_pool = Vec::with_capacity(pool_size);
        let mut nv12_desc = D3D11_TEXTURE2D_DESC {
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
            // Saves 20 to 40 MB of memory in Intel's encoder.
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        vpov_desc.Anonymous.Texture2D.MipSlice = 0;

        for _ in 0..pool_size {
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    .or_else(|_| {
                        // Not every driver can share this format.
                        nv12_desc.MiscFlags = 0;
                        device.CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    })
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
        let shaders = Nv12Shaders::new(&device, &context, &nv12_pool, ten_bit_p010)
            .inspect_err(|e| tracing::warn!(error = %e, "Using the driver's colour conversion"))
            .ok();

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
            shaders,
        })
    }

    /// Continues with new textures. The encoder keeps the old ones alive for as long as it reads them.
    pub fn replace_pool(&mut self, pool_size: usize, ten_bit_p010: bool) -> EncodeResult<()> {
        *self = Self::new(
            self.device.clone(),
            self.context.clone(),
            self.last_src_dims,
            (self.out_width, self.out_height),
            ten_bit_p010,
            pool_size,
        )?;
        Ok(())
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

        let (nv12_tex, vpov) = &self.nv12_pool[self.pool_idx];
        let result_tex = nv12_tex.clone();
        let vpov_ref = vpov.clone();
        let index = self.pool_idx;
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
        let out_rect = RECT {
            left: 0,
            top: 0,
            right: self.out_width as i32,
            bottom: self.out_height as i32,
        };
        let dst_rect = fit_rect(
            (src_rect.right - src_rect.left) as u32,
            (src_rect.bottom - src_rect.top) as u32,
            self.out_width,
            self.out_height,
        );
        if let Some(shaders) = &mut self.shaders {
            shaders.draw(
                &vp_source_tex,
                (src_desc.Width, src_desc.Height),
                src_rect,
                dst_rect,
                index,
                dst_rect != out_rect,
            )?;
            // The encoder reads the texture from its own thread.
            unsafe { self.context.Flush() };
            return Ok(result_tex);
        }

        let vpiv = self.video_processor_input(&vp_source_tex)?;
        self.set_color_spaces(color_space.is_hdr() && hdr_mode == HdrMode::PreserveHdr10);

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
                .VideoProcessorSetOutputTargetRect(&self.vp, true, Some(&out_rect));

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

    fn video_processor_input(
        &mut self,
        src: &ID3D11Texture2D,
    ) -> EncodeResult<ID3D11VideoProcessorInputView> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        let key = (
            src.as_raw() as usize,
            desc.Width,
            desc.Height,
            desc.Format.0,
        );
        if let Some(cached) = self.input_view_cache.get(&key) {
            return Ok(cached.clone());
        }
        if self.input_view_cache.len() >= 8 {
            self.input_view_cache.clear();
        }
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(src, &self.vp_enum, &view_desc, Some(&mut view))
                .map_err(|e| {
                    EncodeError::EncodeFailed(format!("CreateVideoProcessorInputView failed: {e}"))
                })?;
        }
        let view =
            view.ok_or_else(|| EncodeError::EncodeFailed("null VideoProcessorInputView".into()))?;
        self.input_view_cache.insert(key, view.clone());
        Ok(view)
    }

    /// Without this each driver picks its own colour matrix, often BT.601, and colours shift.
    fn set_color_spaces(&self, hdr10: bool) {
        // D3D11_VIDEO_PROCESSOR_COLOR_SPACE bits: 2 = BT.709 matrix, 4 = 16-235 range.
        let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let bt709_studio = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        unsafe {
            self.video_context
                .VideoProcessorSetOutputBackgroundColor(&self.vp, false, &black);
            match self.video_context.cast::<ID3D11VideoContext1>() {
                Ok(ctx) if hdr10 => {
                    ctx.VideoProcessorSetStreamColorSpace1(
                        &self.vp,
                        0,
                        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                    );
                    ctx.VideoProcessorSetOutputColorSpace1(
                        &self.vp,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                    );
                }
                _ => {
                    self.video_context
                        .VideoProcessorSetStreamColorSpace(&self.vp, 0, &rgb_full);
                    self.video_context
                        .VideoProcessorSetOutputColorSpace(&self.vp, &bt709_studio);
                }
            }
        }
    }

    fn recreate_video_processor(&mut self, src_width: u32, src_height: u32) -> EncodeResult<()> {
        self.input_view_cache.clear();
        if let Some(shaders) = &mut self.shaders {
            // These views keep the pictures of the old size in graphics memory.
            shaders.sources.clear();
        }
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

    let sampler = create_linear_sampler(device)?;

    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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

fn create_linear_sampler(device: &ID3D11Device) -> EncodeResult<ID3D11SamplerState> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut sampler = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut sampler)) }
        .map_err(|e| EncodeError::InitFailed(format!("CreateSamplerState failed: {e}")))?;
    sampler.ok_or_else(|| EncodeError::InitFailed("null sampler".into()))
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
    staging: Option<(ID3D11Texture2D, (u32, u32, DXGI_FORMAT))>,
    nv12_buf: Vec<u8>,
    /// HDR half float to SDR byte, one entry per possible value. Built on the first HDR frame.
    hdr_lut: Vec<u8>,
}

/// Same curve as `HDR_TONEMAP_HLSL`.
fn build_hdr_lut() -> Vec<u8> {
    (0..=u16::MAX)
        .map(|bits| {
            let exp = i32::from((bits >> 10) & 0x1f);
            let frac = f32::from(bits & 0x3ff) / 1024.0;
            let v = match exp {
                _ if bits & 0x8000 != 0 => 0.0, // below black
                0 => frac * 2f32.powi(-14),
                31 => 65504.0,
                _ => (1.0 + frac) * 2f32.powi(exp - 15),
            };
            let x = v * (80.0 / 203.0);
            let y = ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14)).clamp(0.0, 1.0);
            let s = if y <= 0.003_130_8 {
                y * 12.92
            } else {
                1.055 * y.powf(1.0 / 2.4) - 0.055
            };
            (s * 255.0 + 0.5) as u8
        })
        .collect()
}

/// Integer BT.709, 16-235.
fn luma_709([r, g, b]: [i32; 3]) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8
}

fn chroma_709([r, g, b]: [i32; 3]) -> [u8; 2] {
    let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    [u, v].map(|c| c.clamp(16, 240) as u8)
}

impl CpuNv12Converter {
    /// The picture converted last.
    pub fn converted(&self) -> &[u8] {
        &self.nv12_buf
    }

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
            hdr_lut: Vec::new(),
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

        let kind = (src_w, src_h, src_desc.Format);
        if self.staging.as_ref().is_none_or(|(_, k)| *k != kind) {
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
            self.staging = Some((tex, kind));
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

        let is_hdr = match src_desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => false,
            DXGI_FORMAT_R16G16B16A16_FLOAT => true,
            other => {
                return Err(EncodeError::EncodeFailed(format!(
                    "unsupported capture format {}",
                    other.0
                )))
            }
        };
        if is_hdr && self.hdr_lut.is_empty() {
            self.hdr_lut = build_hdr_lut();
        }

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
        let dst = fit_rect(crop_w, crop_h, self.out_width, self.out_height);
        let (dst_x, dst_y) = (dst.left as usize, dst.top as usize);
        let (dst_w, dst_h) = (
            (dst.right - dst.left) as usize,
            (dst.bottom - dst.top) as usize,
        );
        if (dst_w, dst_h) != (out_w, out_h) {
            self.nv12_buf[..y_plane_len].fill(16);
            self.nv12_buf[y_plane_len..].fill(128);
        }

        if !mapped.pData.is_null() {
            let src_bytes = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), row_pitch * src_h as usize)
            };
            let (y_plane, uv_plane) = self.nv12_buf.split_at_mut(y_plane_len);
            let hdr_lut = &self.hdr_lut;
            let read_rgb = |row_off: usize, sx: usize| -> [i32; 3] {
                if is_hdr {
                    let px = row_off + sx * 8;
                    [0, 2, 4].map(|i| {
                        let bits = u16::from_le_bytes([src_bytes[px + i], src_bytes[px + i + 1]]);
                        i32::from(hdr_lut[usize::from(bits)])
                    })
                } else {
                    let px = row_off + sx * 4;
                    [2, 1, 0].map(|i| i32::from(src_bytes[px + i]))
                }
            };

            // Fast integer BT.709 studio-range RGB -> NV12 conversion.
            for dy in 0..dst_h {
                let sy = (crop_y as usize) + (dy * (crop_h as usize)) / dst_h;
                let row_off = sy * row_pitch;
                let y_off = (dst_y + dy) * out_w + dst_x;
                let y_row = &mut y_plane[y_off..y_off + dst_w];
                let uv_off = (dst_y + dy) / 2 * out_w + dst_x;
                let mut uv_row = if (dy & 1) == 0 {
                    Some(&mut uv_plane[uv_off..uv_off + dst_w])
                } else {
                    None
                };

                if !is_hdr && dst_w == crop_w as usize {
                    // Nothing to scale: simple enough for the compiler to use SIMD.
                    let start = row_off + crop_x as usize * 4;
                    let row = &src_bytes[start..start + dst_w * 4];
                    let rgb = |px: &[u8]| [2, 1, 0].map(|i| i32::from(px[i]));
                    for (y, px) in y_row.iter_mut().zip(row.as_chunks::<4>().0) {
                        *y = luma_709(rgb(px));
                    }
                    if let Some(uv) = uv_row {
                        for (uv, px) in uv
                            .as_chunks_mut::<2>()
                            .0
                            .iter_mut()
                            .zip(row.as_chunks::<8>().0)
                        {
                            *uv = chroma_709(rgb(px));
                        }
                    }
                    continue;
                }

                for dx in 0..dst_w {
                    let sx = (crop_x as usize) + (dx * (crop_w as usize)) / dst_w;
                    let rgb = read_rgb(row_off, sx);
                    y_row[dx] = luma_709(rgb);
                    if let Some(ref mut uv) = uv_row {
                        if (dx & 1) == 0 {
                            uv[dx..dx + 2].copy_from_slice(&chroma_709(rgb));
                        }
                    }
                }
            }
        }

        unsafe {
            self.context.Unmap(staging_tex, 0);
        }

        Ok(&self.nv12_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_SUBRESOURCE_DATA,
    };

    fn device(kind: D3D_DRIVER_TYPE) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                kind,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        Some((device?, context?))
    }

    fn solid(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        fmt: DXGI_FORMAT,
        px: &[u8],
    ) -> ID3D11Texture2D {
        repeated_row(device, w, h, fmt, &px.repeat(w as usize))
    }

    fn repeated_row(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        fmt: DXGI_FORMAT,
        row: &[u8],
    ) -> ID3D11Texture2D {
        let data = row.repeat(h as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: row.len() as u32,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("texture");
        }
        tex.expect("texture")
    }

    /// Y, U, V at a pixel of an NV12 picture.
    fn yuv(nv12: &[u8], pitch: usize, h: usize, x: usize, y: usize) -> [i32; 3] {
        let uv = pitch * h + y / 2 * pitch + (x & !1);
        [nv12[y * pitch + x], nv12[uv], nv12[uv + 1]].map(i32::from)
    }

    fn assert_near(got: [i32; 3], want: [i32; 3], tolerance: i32) {
        let ok = got
            .iter()
            .zip(want)
            .all(|(g, w)| (g - w).abs() <= tolerance);
        assert!(ok, "got {got:?}, want {want:?}");
    }

    #[test]
    fn resized_pictures_keep_their_proportions() {
        let rect = |a, b, c, d| {
            let r = fit_rect(a, b, c, d);
            (r.left, r.top, r.right, r.bottom)
        };
        assert_eq!(rect(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
        assert_eq!(rect(1367, 769, 1366, 768), (0, 0, 1366, 768));
        assert_eq!(rect(800, 800, 1920, 1080), (420, 0, 1500, 1080));
        assert_eq!(rect(1920, 540, 1920, 1080), (0, 270, 1920, 810));
        assert_eq!(rect(5000, 1, 640, 360), (0, 178, 640, 180));
    }

    const SDR_RED: [u8; 4] = [0, 0, 255, 255];
    const RED_709: [i32; 3] = [63, 102, 240];
    const BLACK: [i32; 3] = [16, 128, 128];
    /// scRGB red at 200 nits: 2.5, 0, 0, 1 as half floats.
    const HDR_RED: [u8; 8] = [0x00, 0x41, 0, 0, 0, 0, 0x00, 0x3c];

    #[test]
    fn cpu_converter_handles_hdr_and_adds_black_bars() {
        let (dev, ctx) = device(D3D_DRIVER_TYPE_WARP).expect("WARP");
        let mut conv = CpuNv12Converter::new(dev.clone(), ctx, 64, 32);
        let sdr = solid(&dev, 64, 32, DXGI_FORMAT_B8G8R8A8_UNORM, &SDR_RED);
        let out = conv.convert_to_nv12_bytes(&sdr, None).expect("sdr");
        assert_near(yuv(out, 64, 32, 2, 2), RED_709, 2);

        // Windows can switch HDR on during a recording: another format, the same size.
        let hdr = solid(&dev, 64, 32, DXGI_FORMAT_R16G16B16A16_FLOAT, &HDR_RED);
        let out = conv.convert_to_nv12_bytes(&hdr, None).expect("hdr on");
        let [y, _, v] = yuv(out, 64, 32, 32, 16);
        assert!(y > 50 && v > 200, "HDR red must stay red: {y} {v}");

        let hdr = solid(&dev, 32, 32, DXGI_FORMAT_R16G16B16A16_FLOAT, &HDR_RED);
        let out = conv.convert_to_nv12_bytes(&hdr, None).expect("hdr");
        let [y, u, v] = yuv(out, 64, 32, 32, 16);
        assert!(
            y > 50 && u < 115 && v > 200,
            "HDR red must stay red: {y} {u} {v}"
        );
        assert_near(yuv(out, 64, 32, 2, 16), BLACK, 0);
        assert_near(yuv(out, 64, 32, 61, 16), BLACK, 0);
    }

    #[test]
    fn gpu_converter_writes_the_colours_the_file_declares() {
        // CI machines have no GPU with a video processor.
        let Some((dev, ctx)) = device(D3D_DRIVER_TYPE_HARDWARE) else {
            return;
        };
        let read = |tex: &ID3D11Texture2D| {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            let mut staging = None;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                tex.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                dev.CreateTexture2D(&desc, None, Some(&mut staging))
                    .expect("staging");
                let staging = staging.expect("staging");
                ctx.CopyResource(&staging, tex);
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                    .expect("map");
                let len = (map.RowPitch * desc.Height * 3 / 2) as usize;
                let bytes = std::slice::from_raw_parts(map.pData.cast::<u8>(), len).to_vec();
                ctx.Unmap(&staging, 0);
                (bytes, map.RowPitch as usize)
            }
        };
        let Ok(mut conv) =
            GpuNv12Converter::new(dev.clone(), ctx.clone(), (256, 256), (512, 256), false, 2)
        else {
            return;
        };
        let red = solid(&dev, 256, 256, DXGI_FORMAT_B8G8R8A8_UNORM, &SDR_RED);
        let nv12 = conv
            .convert_to_nv12(&red, ColorSpace::SdrRec709, HdrMode::ToneMapSdr, None)
            .expect("convert");
        let (bytes, pitch) = read(&nv12);
        let exact = if conv.shaders.is_some() { 0 } else { 3 };
        assert_near(yuv(&bytes, pitch, 256, 256, 128), RED_709, exact);
        assert_near(yuv(&bytes, pitch, 256, 20, 128), BLACK, exact);

        // A small window made 8 times larger. Red grows by 16 per pixel, and the colour of output
        // pixel 64 belongs to its middle.
        if conv.shaders.is_some() {
            let mut large =
                GpuNv12Converter::new(dev.clone(), ctx.clone(), (16, 16), (128, 128), false, 2)
                    .expect("converter");
            let row: Vec<u8> = (0..16).flat_map(|x| [0, 0, x * 16, 255]).collect();
            let ramp = repeated_row(&dev, 16, 16, DXGI_FORMAT_B8G8R8A8_UNORM, &row);
            let nv12 = large
                .convert_to_nv12(&ramp, ColorSpace::SdrRec709, HdrMode::ToneMapSdr, None)
                .expect("convert");
            let (bytes, pitch) = read(&nv12);
            let red: f32 = (64.5 / 8.0 - 0.5) * 16.0;
            let [_, _, v] = yuv(&bytes, pitch, 128, 64, 64);
            let want = 128.0 + 112.0 * red / 255.0;
            assert!((v as f32 - want).abs() <= 1.0, "got {v}, want {want}");
        }

        // The same picture from the driver's video processor.
        conv.shaders = None;
        let nv12 = conv
            .convert_to_nv12(&red, ColorSpace::SdrRec709, HdrMode::ToneMapSdr, None)
            .expect("convert");
        let (bytes, pitch) = read(&nv12);
        assert_near(yuv(&bytes, pitch, 256, 256, 128), RED_709, 3);

        let Ok(mut conv) =
            GpuNv12Converter::new(dev.clone(), ctx.clone(), (256, 256), (256, 256), true, 2)
        else {
            return;
        };
        let red = solid(&dev, 256, 256, DXGI_FORMAT_R16G16B16A16_FLOAT, &HDR_RED);
        let p010 = conv
            .convert_to_nv12(&red, ColorSpace::ScRgbLinear, HdrMode::PreserveHdr10, None)
            .expect("convert HDR");
        let (bytes, pitch) = read(&p010);
        let ten_bit = |at: usize| i32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]) >> 6);
        let uv = pitch * 256 + 64 * pitch + 256;
        // BT.2020 PQ, 10 bit, for 200 nit BT.709 red.
        assert_near(
            [ten_bit(pitch * 128 + 256), ten_bit(uv), ten_bit(uv + 2)],
            [391, 439, 608],
            if conv.shaders.is_some() { 2 } else { 8 },
        );
    }
}
