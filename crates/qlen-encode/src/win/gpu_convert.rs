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
    D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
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

struct HdrToneMapPass {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    sdr_bgra: ID3D11Texture2D,
    sdr_rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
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
    hdr_pass: Option<HdrToneMapPass>,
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

        // 4 VRAM NV12 surfaces: plenty of headroom for low-latency async MFT input queueing.
        let mut nv12_pool = Vec::with_capacity(4);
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

        for _ in 0..4 {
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

        // Clear cached input views whenever source dimensions change to avoid stale VRAM refs.
        if (src_desc.Width, src_desc.Height) != self.last_src_dims {
            self.input_view_cache.clear();
            self.last_src_dims = (src_desc.Width, src_desc.Height);
        }

        // If the source is HDR and user selected ToneMapSdr (default), run the GPU HLSL tone-map pass first.
        let vp_source_tex: ID3D11Texture2D =
            if color_space.is_hdr() && hdr_mode == HdrMode::ToneMapSdr {
                self.run_hdr_tonemap(src_tex, src_desc.Width, src_desc.Height)?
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
            Some(c) => RECT {
                left: c.x as i32,
                top: c.y as i32,
                right: (c.x + c.width).min(src_desc.Width) as i32,
                bottom: (c.y + c.height).min(src_desc.Height) as i32,
            },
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
        }

        Ok(result_tex)
    }

    fn run_hdr_tonemap(
        &mut self,
        src_hdr: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> EncodeResult<ID3D11Texture2D> {
        let needs_init = match &self.hdr_pass {
            Some(p) => p.width != width || p.height != height,
            None => true,
        };
        if needs_init {
            self.hdr_pass = Some(compile_hdr_tonemap_pass(&self.device, width, height)?);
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
                .OMSetRenderTargets(Some(&[Some(pass.sdr_rtv.clone())]), None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&pass.vs, None);
            self.context.PSSetShader(&pass.ps, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(pass.sampler.clone())]));
            self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
            self.context.Draw(3, 0);
            // Unbind SRV & RTV cleanly so VideoProcessor can read sdr_bgra immediately.
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.OMSetRenderTargets(Some(&[None]), None);
        }

        Ok(pass.sdr_bgra.clone())
    }
}

fn compile_hdr_tonemap_pass(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> EncodeResult<HdrToneMapPass> {
    let vs_blob = compile_hlsl(HDR_TONEMAP_HLSL, b"VSMain\0", b"vs_5_0\0")?;
    let ps_blob = compile_hlsl(HDR_TONEMAP_HLSL, b"PSMain\0", b"ps_5_0\0")?;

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
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut sdr_bgra: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut sdr_bgra))
            .map_err(|e| EncodeError::InitFailed(format!("CreateTexture2D(SDR) failed: {e}")))?;
    }
    let sdr_bgra = sdr_bgra.ok_or_else(|| EncodeError::InitFailed("null SDR texture".into()))?;

    let mut sdr_rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device
            .CreateRenderTargetView(&sdr_bgra, None, Some(&mut sdr_rtv))
            .map_err(|e| EncodeError::InitFailed(format!("CreateRenderTargetView failed: {e}")))?;
    }
    let sdr_rtv = sdr_rtv.ok_or_else(|| EncodeError::InitFailed("null SDR RTV".into()))?;

    Ok(HdrToneMapPass {
        vs,
        ps,
        sampler,
        sdr_bgra,
        sdr_rtv,
        width,
        height,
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
