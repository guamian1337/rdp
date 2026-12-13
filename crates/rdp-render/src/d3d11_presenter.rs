#[cfg(windows)]
mod win_impl {
    use std::collections::HashMap;
    use std::ffi::c_void;

    use rdp_core::{CoreError, CoreResult, DirtyRect, FrameSurface, ScaleMode};
    use tracing::{debug, warn};
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
    use windows::Win32::Graphics::Direct3D::{
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
        D3D_SRV_DIMENSION_TEXTURE2DARRAY, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
        ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
        ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
        DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
        DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_DISCARD,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGIFactory5,
        IDXGISwapChain1,
    };
    use windows::core::{Interface, PCSTR, s};

    use crate::coords::compute_dest_rect;
    use crate::device::SharedD3d11Device;

    const SHADER_SRC: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

SamplerState samp : register(s0);

Texture2D<float4> tex_bgra : register(t0);
float4 ps_bgra(VSOut inp) : SV_Target {
    float4 c = tex_bgra.Sample(samp, inp.uv);
    return float4(c.rgb, 1.0);
}

Texture2DArray<float4> tex_bgra_arr : register(t0);
float4 ps_bgra_array(VSOut inp) : SV_Target {
    float4 c = tex_bgra_arr.Sample(samp, float3(inp.uv, 0.0));
    return float4(c.rgb, 1.0);
}

float3 yuv_bt709_to_rgb(float y, float2 uv) {
    float y_lin = max(0.0, (y - (16.0 / 255.0)) * (255.0 / 219.0));
    float u = (uv.x - (128.0 / 255.0)) * (255.0 / 224.0);
    float v = (uv.y - (128.0 / 255.0)) * (255.0 / 224.0);
    float r = y_lin + 1.5748 * v;
    float g = y_lin - 0.187324 * u - 0.468124 * v;
    float b = y_lin + 1.8556 * u;
    return saturate(float3(r, g, b));
}

Texture2D<float> tex_y : register(t0);
Texture2D<float2> tex_uv : register(t1);
float4 ps_nv12(VSOut inp) : SV_Target {
    float y = tex_y.Sample(samp, inp.uv);
    float2 uv = tex_uv.Sample(samp, inp.uv);
    return float4(yuv_bt709_to_rgb(y, uv), 1.0);
}

Texture2DArray<float> tex_y_arr : register(t0);
Texture2DArray<float2> tex_uv_arr : register(t1);
float4 ps_nv12_array(VSOut inp) : SV_Target {
    float y = tex_y_arr.Sample(samp, float3(inp.uv, 0.0));
    float2 uv = tex_uv_arr.Sample(samp, float3(inp.uv, 0.0));
    return float4(yuv_bt709_to_rgb(y, uv), 1.0);
}
"#;

    fn compile_shader(entry: PCSTR, target: PCSTR) -> CoreResult<Vec<u8>> {
        let mut code_blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;

        let res = unsafe {
            D3DCompile(
                SHADER_SRC.as_ptr() as *const c_void,
                SHADER_SRC.len(),
                None,
                None,
                None,
                entry,
                target,
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code_blob,
                Some(&mut err_blob),
            )
        };

        if let Err(e) = res {
            let err_msg = err_blob
                .map(|b| unsafe {
                    let slice = std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    );
                    String::from_utf8_lossy(slice).into_owned()
                })
                .unwrap_or_default();
            return Err(CoreError::RenderBackend(format!(
                "D3DCompile failed: {e} {err_msg}"
            )));
        }

        let blob = code_blob.ok_or_else(|| {
            CoreError::RenderBackend("D3DCompile returned null bytecode blob".to_string())
        })?;
        let bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
                .to_vec()
        };
        Ok(bytes)
    }

    struct TexWithSrv {
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        tex: ID3D11Texture2D,
        srv: ID3D11ShaderResourceView,
    }

    struct Nv12CopyTarget {
        width: u32,
        height: u32,
        tex: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LastPresentedSource {
        BgraUpload,
        Nv12Upload,
        GpuNv12Copy(u32, u32),
        GpuBgraCopy(u32, u32),
    }

    pub struct D3d11Presenter {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        swapchain: IDXGISwapChain1,
        swapchain_flags: u32,
        allow_tearing: bool,
        rtv: Option<ID3D11RenderTargetView>,
        swapchain_size: (u32, u32),

        vs: ID3D11VertexShader,
        ps_bgra: ID3D11PixelShader,
        ps_bgra_array: ID3D11PixelShader,
        ps_nv12: ID3D11PixelShader,
        ps_nv12_array: ID3D11PixelShader,
        sampler_linear: ID3D11SamplerState,
        sampler_point: ID3D11SamplerState,

        bgra_upload: Option<TexWithSrv>,
        nv12_y_upload: Option<TexWithSrv>,
        nv12_uv_upload: Option<TexWithSrv>,
        gpu_nv12_copy: Option<Nv12CopyTarget>,
        gpu_bgra_copy: Option<TexWithSrv>,
        nv12_srv_cache_tex: usize,
        nv12_srv_cache: HashMap<u32, (ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        last_source: Option<LastPresentedSource>,
    }

    impl D3d11Presenter {
        pub fn new(shared: &SharedD3d11Device, hwnd: HWND, width: u32, height: u32) -> CoreResult<Self> {
            let device = shared.device().clone();
            let context = shared.context().clone();

            let dxgi_device: IDXGIDevice = device.cast().map_err(|e| {
                CoreError::RenderBackend(format!("Query IDXGIDevice failed: {e}"))
            })?;
            let adapter = unsafe { dxgi_device.GetAdapter() }.map_err(|e| {
                CoreError::RenderBackend(format!("IDXGIDevice::GetAdapter failed: {e}"))
            })?;
            let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }.map_err(|e| {
                CoreError::RenderBackend(format!("IDXGIAdapter::GetParent(IDXGIFactory2) failed: {e}"))
            })?;

            let allow_tearing = factory
                .cast::<IDXGIFactory5>()
                .ok()
                .map(|f5| {
                    let mut supported: u32 = 0;
                    let ok = unsafe {
                        f5.CheckFeatureSupport(
                            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                            &mut supported as *mut u32 as *mut c_void,
                            std::mem::size_of::<u32>() as u32,
                        )
                    };
                    ok.is_ok() && supported != 0
                })
                .unwrap_or(false);

            let w = width.max(1);
            let h = height.max(1);

            let (swapchain, swapchain_flags, effective_tearing) =
                Self::create_swapchain(&factory, &device, hwnd, w, h, allow_tearing)?;

            // Compile shaders
            let vs_bytes = compile_shader(s!("vs_main"), s!("vs_4_0"))?;
            let ps_bgra_bytes = compile_shader(s!("ps_bgra"), s!("ps_4_0"))?;
            let ps_bgra_arr_bytes = compile_shader(s!("ps_bgra_array"), s!("ps_4_0"))?;
            let ps_nv12_bytes = compile_shader(s!("ps_nv12"), s!("ps_4_0"))?;
            let ps_nv12_arr_bytes = compile_shader(s!("ps_nv12_array"), s!("ps_4_0"))?;

            let mut vs = None;
            let mut ps_bgra = None;
            let mut ps_bgra_array = None;
            let mut ps_nv12 = None;
            let mut ps_nv12_array = None;

            unsafe {
                device
                    .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateVertexShader: {e}")))?;
                device
                    .CreatePixelShader(&ps_bgra_bytes, None, Some(&mut ps_bgra))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(bgra): {e}")))?;
                device
                    .CreatePixelShader(&ps_bgra_arr_bytes, None, Some(&mut ps_bgra_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(bgra_arr): {e}")))?;
                device
                    .CreatePixelShader(&ps_nv12_bytes, None, Some(&mut ps_nv12))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(nv12): {e}")))?;
                device
                    .CreatePixelShader(&ps_nv12_arr_bytes, None, Some(&mut ps_nv12_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(nv12_arr): {e}")))?;
            }

            let sampler_linear = Self::create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
            let sampler_point = Self::create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_POINT)?;

            let mut presenter = Self {
                device,
                context,
                swapchain,
                swapchain_flags,
                allow_tearing: effective_tearing,
                rtv: None,
                swapchain_size: (w, h),
                vs: vs.unwrap(),
                ps_bgra: ps_bgra.unwrap(),
                ps_bgra_array: ps_bgra_array.unwrap(),
                ps_nv12: ps_nv12.unwrap(),
                ps_nv12_array: ps_nv12_array.unwrap(),
                sampler_linear,
                sampler_point,
                bgra_upload: None,
                nv12_y_upload: None,
                nv12_uv_upload: None,
                gpu_nv12_copy: None,
                gpu_bgra_copy: None,
                nv12_srv_cache_tex: 0,
                nv12_srv_cache: HashMap::new(),
                last_source: None,
            };
            presenter.recreate_rtv()?;
            Ok(presenter)
        }

        fn create_swapchain(
            factory: &IDXGIFactory2,
            device: &ID3D11Device,
            hwnd: HWND,
            width: u32,
            height: u32,
            allow_tearing: bool,
        ) -> CoreResult<(IDXGISwapChain1, u32, bool)> {
            let attempts = [
                (
                    DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    if allow_tearing {
                        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                    } else {
                        0
                    },
                    allow_tearing,
                ),
                (DXGI_SWAP_EFFECT_FLIP_DISCARD, 0, false),
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 0, false),
                (DXGI_SWAP_EFFECT_DISCARD, 0, false),
            ];

            let mut last_err = String::new();
            for (effect, flags, tearing) in attempts {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: width,
                    Height: height,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: effect,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: flags,
                };

                match unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) } {
                    Ok(sc) => {
                        debug!(
                            swap_effect = effect.0,
                            allow_tearing = tearing,
                            width,
                            height,
                            "Created DXGI swapchain for child HWND"
                        );
                        return Ok((sc, flags, tearing));
                    }
                    Err(e) => {
                        last_err = format!("{e}");
                    }
                }
            }

            Err(CoreError::RenderBackend(format!(
                "CreateSwapChainForHwnd failed for all swap effects: {last_err}"
            )))
        }

        fn create_sampler(
            device: &ID3D11Device,
            filter: windows::Win32::Graphics::Direct3D11::D3D11_FILTER,
        ) -> CoreResult<ID3D11SamplerState> {
            let desc = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut sampler = None;
            unsafe {
                device
                    .CreateSamplerState(&desc, Some(&mut sampler))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateSamplerState: {e}")))?;
            }
            Ok(sampler.unwrap())
        }

        fn recreate_rtv(&mut self) -> CoreResult<()> {
            let backbuffer: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }.map_err(|e| {
                CoreError::RenderBackend(format!("SwapChain::GetBuffer(0) failed: {e}"))
            })?;
            let mut rtv = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateRenderTargetView: {e}")))?;
            }
            self.rtv = rtv;
            Ok(())
        }

        pub fn resize(&mut self, width: u32, height: u32) -> CoreResult<()> {
            let w = width.max(1);
            let h = height.max(1);
            if self.swapchain_size == (w, h) {
                return Ok(());
            }
            self.nv12_srv_cache_tex = 0;
            self.nv12_srv_cache.clear();

            // Release all references to backbuffer before calling ResizeBuffers.
            unsafe {
                self.context.OMSetRenderTargets(None, None);
            }
            self.rtv = None;

            let res = unsafe {
                self.swapchain.ResizeBuffers(
                    0,
                    w,
                    h,
                    DXGI_FORMAT_UNKNOWN,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(self.swapchain_flags as i32),
                )
            };
            if let Err(e) = res {
                let code = e.code();
                if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
                    return Err(CoreError::DeviceLost(format!("ResizeBuffers: {e}")));
                }
                return Err(CoreError::RenderBackend(format!("ResizeBuffers failed: {e}")));
            }

            self.swapchain_size = (w, h);
            self.recreate_rtv()?;
            Ok(())
        }

        fn ensure_tex_with_srv<'a>(
            device: &ID3D11Device,
            slot: &'a mut Option<TexWithSrv>,
            width: u32,
            height: u32,
            format: DXGI_FORMAT,
        ) -> CoreResult<&'a TexWithSrv> {
            let needs_recreate = match slot {
                Some(t) => t.width != width || t.height != height || t.format != format,
                None => true,
            };
            if needs_recreate {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| CoreError::RenderBackend(format!("CreateTexture2D: {e}")))?;
                }
                let tex = tex.unwrap();
                let mut srv = None;
                unsafe {
                    device
                        .CreateShaderResourceView(&tex, None, Some(&mut srv))
                        .map_err(|e| {
                            CoreError::RenderBackend(format!("CreateShaderResourceView: {e}"))
                        })?;
                }
                *slot = Some(TexWithSrv {
                    width,
                    height,
                    format,
                    tex,
                    srv: srv.unwrap(),
                });
            }
            Ok(slot.as_ref().unwrap())
        }

        fn ensure_nv12_copy_target<'a>(
            device: &ID3D11Device,
            slot: &'a mut Option<Nv12CopyTarget>,
            width: u32,
            height: u32,
        ) -> CoreResult<&'a Nv12CopyTarget> {
            let needs_recreate = match slot {
                Some(t) => t.width != width || t.height != height,
                None => true,
            };
            if needs_recreate {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| {
                            CoreError::RenderBackend(format!("CreateTexture2D(NV12): {e}"))
                        })?;
                }
                let tex = tex.unwrap();
                let (y_srv, uv_srv) = Self::create_nv12_srvs(device, &tex, 1, 0)?;
                *slot = Some(Nv12CopyTarget {
                    width,
                    height,
                    tex,
                    y_srv,
                    uv_srv,
                });
            }
            Ok(slot.as_ref().unwrap())
        }

        fn create_nv12_srvs(
            device: &ID3D11Device,
            tex: &ID3D11Texture2D,
            array_size: u32,
            subresource_index: u32,
        ) -> CoreResult<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
            let make_desc = |format: DXGI_FORMAT| {
                if array_size > 1 {
                    D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                                FirstArraySlice: subresource_index,
                                ArraySize: 1,
                            },
                        },
                    }
                } else {
                    D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                            },
                        },
                    }
                }
            };

            let y_desc = make_desc(DXGI_FORMAT_R8_UNORM);
            let uv_desc = make_desc(DXGI_FORMAT_R8G8_UNORM);

            let mut y_srv = None;
            let mut uv_srv = None;
            unsafe {
                device
                    .CreateShaderResourceView(tex, Some(&y_desc), Some(&mut y_srv))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateSRV(NV12 Y): {e}")))?;
                device
                    .CreateShaderResourceView(tex, Some(&uv_desc), Some(&mut uv_srv))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateSRV(NV12 UV): {e}")))?;
            }
            Ok((y_srv.unwrap(), uv_srv.unwrap()))
        }

        fn draw_and_present(
            &self,
            src_w: u32,
            src_h: u32,
            scale_mode: ScaleMode,
            ps: &ID3D11PixelShader,
            srvs: &[Option<ID3D11ShaderResourceView>],
        ) -> CoreResult<()> {
            self.draw_and_present_with_dirty(src_w, src_h, scale_mode, ps, srvs, None)
        }

        fn draw_and_present_with_dirty(
            &self,
            src_w: u32,
            src_h: u32,
            scale_mode: ScaleMode,
            ps: &ID3D11PixelShader,
            srvs: &[Option<ID3D11ShaderResourceView>],
            dirty_rects: Option<&[DirtyRect]>,
        ) -> CoreResult<()> {
            let rtv = self.rtv.as_ref().ok_or_else(|| {
                CoreError::RenderBackend("D3D11 render target view is not initialized".to_string())
            })?;

            let (vp_w, vp_h) = self.swapchain_size;
            let dst = compute_dest_rect(vp_w, vp_h, src_w, src_h, scale_mode);
            let clear_color = [11.0f32 / 255.0, 15.0f32 / 255.0, 20.0f32 / 255.0, 1.0f32]; // #0B0F14
            let covers_full_rt = dst.x <= 0
                && dst.y <= 0
                && (dst.x + dst.width as i32) >= vp_w as i32
                && (dst.y + dst.height as i32) >= vp_h as i32;

            let viewport = D3D11_VIEWPORT {
                TopLeftX: dst.x as f32,
                TopLeftY: dst.y as f32,
                Width: dst.width.max(1) as f32,
                Height: dst.height.max(1) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };

            let sampler = if dst.width == src_w && dst.height == src_h {
                &self.sampler_point
            } else {
                &self.sampler_linear
            };

            unsafe {
                self.context
                    .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                if !covers_full_rt {
                    self.context.ClearRenderTargetView(rtv, &clear_color);
                }
                self.context.RSSetViewports(Some(&[viewport]));
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.context.IASetInputLayout(None);
                self.context.VSSetShader(&self.vs, None);
                self.context.PSSetShader(ps, None);
                self.context
                    .PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                self.context.PSSetShaderResources(0, Some(srvs));
                self.context.Draw(3, 0);

                // Unbind SRVs so external D3D11VA surfaces are never held bound across frames.
                let nulls: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                self.context.PSSetShaderResources(0, Some(&nulls));
            }

            let present_flags = if self.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };

            let mut dxgi_dirty: Vec<RECT> = if !self.allow_tearing && covers_full_rt {
                dirty_rects
                    .filter(|r| !r.is_empty() && r.len() <= 64)
                    .map(|rects| {
                        map_dirty_rects_to_dxgi(rects, src_w, src_h, dst, vp_w, vp_h)
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let hr = if !dxgi_dirty.is_empty() {
                let params = DXGI_PRESENT_PARAMETERS {
                    DirtyRectsCount: dxgi_dirty.len() as u32,
                    pDirtyRects: dxgi_dirty.as_mut_ptr(),
                    pScrollRect: std::ptr::null_mut(),
                    pScrollOffset: std::ptr::null_mut(),
                };
                let hr1 = unsafe { self.swapchain.Present1(0, DXGI_PRESENT(0), &params) };
                if hr1.is_err()
                    && hr1 != DXGI_ERROR_DEVICE_REMOVED
                    && hr1 != DXGI_ERROR_DEVICE_RESET
                {
                    unsafe { self.swapchain.Present(0, present_flags) }
                } else {
                    hr1
                }
            } else {
                unsafe { self.swapchain.Present(0, present_flags) }
            };
            if hr.is_err() {
                if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
                    return Err(CoreError::DeviceLost(format!(
                        "SwapChain::Present returned 0x{:08x}",
                        hr.0 as u32
                    )));
                }
                return Err(CoreError::RenderBackend(format!(
                    "SwapChain::Present failed: 0x{:08x}",
                    hr.0 as u32
                )));
            }
            Ok(())
        }

        pub fn redraw(&self, scale_mode: ScaleMode) -> CoreResult<()> {
            match self.last_source {
                Some(LastPresentedSource::BgraUpload) => {
                    if let Some(up) = &self.bgra_upload {
                        return self.draw_and_present(
                            up.width,
                            up.height,
                            scale_mode,
                            &self.ps_bgra,
                            &[Some(up.srv.clone())],
                        );
                    }
                }
                Some(LastPresentedSource::Nv12Upload) => {
                    if let (Some(y), Some(uv)) = (&self.nv12_y_upload, &self.nv12_uv_upload) {
                        return self.draw_and_present(
                            y.width,
                            y.height,
                            scale_mode,
                            &self.ps_nv12,
                            &[Some(y.srv.clone()), Some(uv.srv.clone())],
                        );
                    }
                }
                Some(LastPresentedSource::GpuNv12Copy(w, h)) => {
                    if let Some(cp) = &self.gpu_nv12_copy {
                        return self.draw_and_present(
                            w,
                            h,
                            scale_mode,
                            &self.ps_nv12,
                            &[Some(cp.y_srv.clone()), Some(cp.uv_srv.clone())],
                        );
                    }
                }
                Some(LastPresentedSource::GpuBgraCopy(w, h)) => {
                    if let Some(cp) = &self.gpu_bgra_copy {
                        return self.draw_and_present(
                            w,
                            h,
                            scale_mode,
                            &self.ps_bgra,
                            &[Some(cp.srv.clone())],
                        );
                    }
                }
                None => {}
            }
            Ok(())
        }

        pub fn present(
            &mut self,
            surface: &FrameSurface,
            scale_mode: ScaleMode,
        ) -> CoreResult<usize> {
            match surface {
                FrameSurface::BgraDirty {
                    width,
                    height,
                    stride,
                    data,
                    dirty_rects,
                } => {
                    if *width == 0 || *height == 0 {
                        return Err(CoreError::InvalidArgument(
                            "BgraDirty frame dimensions must be non-zero".to_string(),
                        ));
                    }
                    let min_stride = width.saturating_mul(4);
                    if *stride < min_stride {
                        return Err(CoreError::InvalidArgument(format!(
                            "BgraDirty stride ({stride}) < width * 4 ({min_stride})"
                        )));
                    }

                    let recreated = match &self.bgra_upload {
                        Some(t) => t.width != *width || t.height != *height,
                        None => true,
                    };
                    let upload = Self::ensure_tex_with_srv(
                        &self.device,
                        &mut self.bgra_upload,
                        *width,
                        *height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    )?;
                    let srv = upload.srv.clone();
                    let tex = upload.tex.clone();

                    let rects_to_upload: Vec<DirtyRect> = if dirty_rects.is_empty() || recreated {
                        vec![DirtyRect::full(*width, *height)]
                    } else {
                        dirty_rects
                            .iter()
                            .map(|r| r.clamp(*width, *height))
                            .filter(|r| !r.is_empty())
                            .collect()
                    };
                    if rects_to_upload.is_empty() {
                        return Ok(0);
                    }

                    let stride_usize = *stride as usize;
                    for r in &rects_to_upload {
                        let start = (r.y as usize)
                            .saturating_mul(stride_usize)
                            .saturating_add((r.x as usize).saturating_mul(4));
                        let needed = start
                            .saturating_add(((r.height - 1) as usize).saturating_mul(stride_usize))
                            .saturating_add((r.width as usize).saturating_mul(4));
                        if needed > data.len() {
                            return Err(CoreError::InvalidArgument(format!(
                                "BgraDirty buffer too small for rect {r:?}: need {needed}, have {}",
                                data.len()
                            )));
                        }
                        let dst_box = D3D11_BOX {
                            left: r.x,
                            top: r.y,
                            front: 0,
                            right: r.x + r.width,
                            bottom: r.y + r.height,
                            back: 1,
                        };
                        unsafe {
                            self.context.UpdateSubresource(
                                &tex,
                                0,
                                Some(&dst_box),
                                data.as_ptr().add(start) as *const c_void,
                                *stride,
                                0,
                            );
                        }
                    }

                    self.last_source = Some(LastPresentedSource::BgraUpload);
                    self.draw_and_present_with_dirty(
                        *width,
                        *height,
                        scale_mode,
                        &self.ps_bgra,
                        &[Some(srv)],
                        Some(&rects_to_upload),
                    )?;
                    Ok(rects_to_upload.len())
                }

                FrameSurface::BgraPatches {
                    width,
                    height,
                    patches,
                } => {
                    if *width == 0 || *height == 0 {
                        return Err(CoreError::InvalidArgument(
                            "BgraPatches frame dimensions must be non-zero".to_string(),
                        ));
                    }
                    if patches.is_empty() {
                        return Ok(0);
                    }

                    let upload = Self::ensure_tex_with_srv(
                        &self.device,
                        &mut self.bgra_upload,
                        *width,
                        *height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    )?;
                    let srv = upload.srv.clone();
                    let tex = upload.tex.clone();

                    let mut uploaded_rects = Vec::with_capacity(patches.len());
                    for patch in patches {
                        let r = patch.rect.clamp(*width, *height);
                        if r.is_empty() {
                            continue;
                        }
                        let min_stride = r.width.saturating_mul(4);
                        if patch.stride < min_stride {
                            return Err(CoreError::InvalidArgument(format!(
                                "BgraPatch stride ({}) < rect width * 4 ({min_stride})",
                                patch.stride
                            )));
                        }
                        let stride_usize = patch.stride as usize;
                        let dx = r.x.saturating_sub(patch.rect.x) as usize;
                        let dy = r.y.saturating_sub(patch.rect.y) as usize;
                        let start = dy
                            .saturating_mul(stride_usize)
                            .saturating_add(dx.saturating_mul(4));
                        let needed = start
                            .saturating_add(((r.height - 1) as usize).saturating_mul(stride_usize))
                            .saturating_add((r.width as usize).saturating_mul(4));
                        if needed > patch.data.len() {
                            return Err(CoreError::InvalidArgument(format!(
                                "BgraPatch buffer too small for rect {r:?}: need {needed}, have {}",
                                patch.data.len()
                            )));
                        }
                        let dst_box = D3D11_BOX {
                            left: r.x,
                            top: r.y,
                            front: 0,
                            right: r.x + r.width,
                            bottom: r.y + r.height,
                            back: 1,
                        };
                        unsafe {
                            self.context.UpdateSubresource(
                                &tex,
                                0,
                                Some(&dst_box),
                                patch.data.as_ptr().add(start) as *const c_void,
                                patch.stride,
                                0,
                            );
                        }
                        uploaded_rects.push(r);
                    }

                    if uploaded_rects.is_empty() {
                        return Ok(0);
                    }

                    let uploaded_count = uploaded_rects.len();
                    self.last_source = Some(LastPresentedSource::BgraUpload);
                    self.draw_and_present_with_dirty(
                        *width,
                        *height,
                        scale_mode,
                        &self.ps_bgra,
                        &[Some(srv)],
                        Some(&uploaded_rects),
                    )?;
                    Ok(uploaded_count)
                }

                FrameSurface::Nv12 {
                    width,
                    height,
                    y_stride,
                    uv_stride,
                    y_plane,
                    uv_plane,
                } => {
                    if *width == 0 || *height == 0 {
                        return Err(CoreError::InvalidArgument(
                            "NV12 frame dimensions must be non-zero".to_string(),
                        ));
                    }
                    let uv_w = width.div_ceil(2);
                    let uv_h = height.div_ceil(2);

                    let min_y = ((*height - 1) as usize)
                        .saturating_mul(*y_stride as usize)
                        .saturating_add(*width as usize);
                    let min_uv = ((uv_h - 1) as usize)
                        .saturating_mul(*uv_stride as usize)
                        .saturating_add((uv_w as usize) * 2);
                    if y_plane.len() < min_y || uv_plane.len() < min_uv {
                        return Err(CoreError::InvalidArgument(
                            "NV12 plane buffers smaller than declared dimensions/strides"
                                .to_string(),
                        ));
                    }

                    let y_srv = {
                        let y_up = Self::ensure_tex_with_srv(
                            &self.device,
                            &mut self.nv12_y_upload,
                            *width,
                            *height,
                            DXGI_FORMAT_R8_UNORM,
                        )?;
                        unsafe {
                            self.context.UpdateSubresource(
                                &y_up.tex,
                                0,
                                None,
                                y_plane.as_ptr() as *const c_void,
                                *y_stride,
                                0,
                            );
                        }
                        y_up.srv.clone()
                    };

                    let uv_srv = {
                        let uv_up = Self::ensure_tex_with_srv(
                            &self.device,
                            &mut self.nv12_uv_upload,
                            uv_w,
                            uv_h,
                            DXGI_FORMAT_R8G8_UNORM,
                        )?;
                        unsafe {
                            self.context.UpdateSubresource(
                                &uv_up.tex,
                                0,
                                None,
                                uv_plane.as_ptr() as *const c_void,
                                *uv_stride,
                                0,
                            );
                        }
                        uv_up.srv.clone()
                    };

                    self.last_source = Some(LastPresentedSource::Nv12Upload);
                    self.draw_and_present(
                        *width,
                        *height,
                        scale_mode,
                        &self.ps_nv12,
                        &[Some(y_srv), Some(uv_srv)],
                    )?;
                    Ok(1)
                }

                FrameSurface::D3d11Texture {
                    width,
                    height,
                    subresource_index,
                    texture,
                } => {
                    let raw_ptr = texture.as_ptr();
                    let borrowed = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw_ptr) }
                        .ok_or_else(|| {
                            CoreError::InvalidArgument(
                                "Null ID3D11Texture2D pointer in FrameSurface::D3d11Texture"
                                    .to_string(),
                            )
                        })?;

                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe {
                        borrowed.GetDesc(&mut desc);
                    }

                    let src_w = if *width > 0 { *width } else { desc.Width };
                    let src_h = if *height > 0 { *height } else { desc.Height };
                    let has_srv_bind =
                        (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;

                    if desc.Format == DXGI_FORMAT_NV12 {
                        if has_srv_bind {
                            let tex_key = borrowed.as_raw() as usize;
                            if self.nv12_srv_cache_tex != tex_key {
                                self.nv12_srv_cache.clear();
                                self.nv12_srv_cache_tex = tex_key;
                            } else if self.nv12_srv_cache.len() >= 64 {
                                self.nv12_srv_cache.clear();
                            }
                            let (y_srv, uv_srv) =
                                if let Some(cached) = self.nv12_srv_cache.get(subresource_index) {
                                    (cached.0.clone(), cached.1.clone())
                                } else {
                                    let pair = Self::create_nv12_srvs(
                                        &self.device,
                                        borrowed,
                                        desc.ArraySize,
                                        *subresource_index,
                                    )?;
                                    self.nv12_srv_cache
                                        .insert(*subresource_index, (pair.0.clone(), pair.1.clone()));
                                    pair
                                };
                            let ps = if desc.ArraySize > 1 {
                                &self.ps_nv12_array
                            } else {
                                &self.ps_nv12
                            };
                            self.last_source = None;
                            self.draw_and_present(
                                src_w,
                                src_h,
                                scale_mode,
                                ps,
                                &[Some(y_srv), Some(uv_srv)],
                            )?;
                        } else {
                            // GPU-to-GPU copy from D3D11VA decode-only surface (zero CPU readback).
                            let (y_srv, uv_srv) = {
                                let copy_target = Self::ensure_nv12_copy_target(
                                    &self.device,
                                    &mut self.gpu_nv12_copy,
                                    desc.Width,
                                    desc.Height,
                                )?;
                                unsafe {
                                    self.context.CopySubresourceRegion(
                                        &copy_target.tex,
                                        0,
                                        0,
                                        0,
                                        0,
                                        borrowed,
                                        *subresource_index,
                                        None,
                                    );
                                }
                                (copy_target.y_srv.clone(), copy_target.uv_srv.clone())
                            };
                            self.last_source = Some(LastPresentedSource::GpuNv12Copy(src_w, src_h));
                            self.draw_and_present(
                                src_w,
                                src_h,
                                scale_mode,
                                &self.ps_nv12,
                                &[Some(y_srv), Some(uv_srv)],
                            )?;
                        }
                    } else if has_srv_bind {
                        let srv_desc = if desc.ArraySize > 1 {
                            D3D11_SHADER_RESOURCE_VIEW_DESC {
                                Format: desc.Format,
                                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                        FirstArraySlice: *subresource_index,
                                        ArraySize: 1,
                                    },
                                },
                            }
                        } else {
                            D3D11_SHADER_RESOURCE_VIEW_DESC {
                                Format: desc.Format,
                                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                    },
                                },
                            }
                        };
                        let mut srv = None;
                        unsafe {
                            self.device
                                .CreateShaderResourceView(borrowed, Some(&srv_desc), Some(&mut srv))
                                .map_err(|e| {
                                    CoreError::RenderBackend(format!(
                                        "CreateSRV(D3d11Texture BGRA): {e}"
                                    ))
                                })?;
                        }
                        let ps = if desc.ArraySize > 1 {
                            &self.ps_bgra_array
                        } else {
                            &self.ps_bgra
                        };
                        self.last_source = None;
                        self.draw_and_present(src_w, src_h, scale_mode, ps, &[srv])?;
                    } else {
                        let srv = {
                            let copy_target = Self::ensure_tex_with_srv(
                                &self.device,
                                &mut self.gpu_bgra_copy,
                                desc.Width,
                                desc.Height,
                                desc.Format,
                            )?;
                            unsafe {
                                self.context.CopySubresourceRegion(
                                    &copy_target.tex,
                                    0,
                                    0,
                                    0,
                                    0,
                                    borrowed,
                                    *subresource_index,
                                    None,
                                );
                            }
                            copy_target.srv.clone()
                        };
                        self.last_source = Some(LastPresentedSource::GpuBgraCopy(src_w, src_h));
                        self.draw_and_present(src_w, src_h, scale_mode, &self.ps_bgra, &[Some(srv)])?;
                    }

                    Ok(1)
                }
            }
        }
    }

    impl Drop for D3d11Presenter {
        fn drop(&mut self) {
            unsafe {
                self.context.OMSetRenderTargets(None, None);
            }
            self.rtv = None;
            warn!(target: "rdp_render", "Dropping D3d11Presenter");
        }
    }

    fn map_dirty_rects_to_dxgi(
        rects: &[DirtyRect],
        src_w: u32,
        src_h: u32,
        dst: crate::coords::DestRect,
        vp_w: u32,
        vp_h: u32,
    ) -> Vec<RECT> {
        if src_w == 0 || src_h == 0 || dst.width == 0 || dst.height == 0 || vp_w == 0 || vp_h == 0 {
            return Vec::new();
        }
        let vp_wi = vp_w as i32;
        let vp_hi = vp_h as i32;
        let is_one_to_one = dst.width == src_w && dst.height == src_h;
        let mut out = Vec::with_capacity(rects.len());
        for r in rects {
            let clamped = r.clamp(src_w, src_h);
            if clamped.is_empty() {
                continue;
            }
            let (left, top, right, bottom) = if is_one_to_one {
                (
                    dst.x + clamped.x as i32,
                    dst.y + clamped.y as i32,
                    dst.x + (clamped.x + clamped.width) as i32,
                    dst.y + (clamped.y + clamped.height) as i32,
                )
            } else {
                let sx0 = f64::from(clamped.x);
                let sy0 = f64::from(clamped.y);
                let sx1 = f64::from(clamped.x + clamped.width);
                let sy1 = f64::from(clamped.y + clamped.height);
                let scale_x = f64::from(dst.width) / f64::from(src_w);
                let scale_y = f64::from(dst.height) / f64::from(src_h);
                (
                    dst.x + (sx0 * scale_x).floor() as i32 - 1,
                    dst.y + (sy0 * scale_y).floor() as i32 - 1,
                    dst.x + (sx1 * scale_x).ceil() as i32 + 1,
                    dst.y + (sy1 * scale_y).ceil() as i32 + 1,
                )
            };
            let l = left.clamp(0, vp_wi);
            let t = top.clamp(0, vp_hi);
            let ri = right.clamp(0, vp_wi);
            let b = bottom.clamp(0, vp_hi);
            if l < ri && t < b {
                out.push(RECT {
                    left: l,
                    top: t,
                    right: ri,
                    bottom: b,
                });
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::coords::DestRect;

        #[test]
        fn map_dirty_rects_to_dxgi_handles_one_to_one_and_scaled() {
            let rects = [DirtyRect::new(10, 20, 100, 50)];
            let dst_1_1 = DestRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            };
            let mapped = map_dirty_rects_to_dxgi(&rects, 1920, 1080, dst_1_1, 1920, 1080);
            assert_eq!(mapped.len(), 1);
            assert_eq!(
                (mapped[0].left, mapped[0].top, mapped[0].right, mapped[0].bottom),
                (10, 20, 110, 70)
            );

            let dst_half = DestRect {
                x: 0,
                y: 0,
                width: 960,
                height: 540,
            };
            let mapped_scaled = map_dirty_rects_to_dxgi(&rects, 1920, 1080, dst_half, 960, 540);
            assert_eq!(mapped_scaled.len(), 1);
            assert!(mapped_scaled[0].left <= 5 && mapped_scaled[0].right >= 55);
            assert!(mapped_scaled[0].top <= 10 && mapped_scaled[0].bottom >= 35);
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use rdp_core::{CoreError, CoreResult, FrameSurface, ScaleMode};

    pub struct D3d11Presenter;

    impl D3d11Presenter {
        pub fn resize(&mut self, _width: u32, _height: u32) -> CoreResult<()> {
            Ok(())
        }

        pub fn redraw(&self, _scale_mode: ScaleMode) -> CoreResult<()> {
            Ok(())
        }

        pub fn present(&mut self, _surface: &FrameSurface, _scale_mode: ScaleMode) -> CoreResult<usize> {
            Err(CoreError::Unsupported(
                "D3d11Presenter is only supported on Windows".to_string(),
            ))
        }
    }
}

pub use win_impl::D3d11Presenter;
