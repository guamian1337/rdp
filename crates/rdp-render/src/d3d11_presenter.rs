#[cfg(windows)]
mod win_impl {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use rdp_core::{
        Avc444LayoutKind, CoreError, CoreResult, DirtyRect, FrameSurface, ScaleMode,
        push_and_cap_dirty_rects,
    };
    use tracing::{debug, warn};
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
    use windows::Win32::Graphics::Direct3D::{
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
        D3D_SRV_DIMENSION_TEXTURE2DARRAY, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BOX, D3D11_BUFFER_DESC,
        D3D11_COLOR_WRITE_ENABLE_BLUE, D3D11_COLOR_WRITE_ENABLE_GREEN,
        D3D11_COLOR_WRITE_ENABLE_RED, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE,
        D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_INSTANCE_DATA,
        D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC,
        D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
        ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
        DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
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

cbuffer Avc444Params : register(b0) {
    uint avc_out_w;
    uint avc_out_h;
    uint avc_half_w;
    uint avc_quarter_w;
};

float4 ps_avc444_main(VSOut inp) : SV_Target {
    int2 p = int2(inp.pos.xy);
    float y = tex_y.Load(int3(p, 0));
    float2 uv = tex_uv.Load(int3(p >> 1, 0));
    return float4(y, uv.x, uv.y, 1.0);
}

float4 ps_avc444_main_array(VSOut inp) : SV_Target {
    int2 p = int2(inp.pos.xy);
    float y = tex_y_arr.Load(int4(p, 0, 0));
    float2 uv = tex_uv_arr.Load(int4(p >> 1, 0, 0));
    return float4(y, uv.x, uv.y, 1.0);
}

float4 ps_avc444_aux_v1(VSOut inp) : SV_Target {
    uint x = (uint)inp.pos.x;
    uint y = (uint)inp.pos.y;
    if ((x & 1u) == 0u && (y & 1u) == 0u) {
        discard;
    }
    float u;
    float v;
    if ((y & 1u) == 1u) {
        uint u_row = (y & ~15u) + ((y & 15u) >> 1);
        u = tex_y.Load(int3((int)x, (int)u_row, 0));
        v = tex_y.Load(int3((int)x, (int)(u_row + 8u), 0));
    } else {
        float2 uv = tex_uv.Load(int3((int)(x >> 1), (int)(y >> 1), 0));
        u = uv.x;
        v = uv.y;
    }
    return float4(0.0, u, v, 1.0);
}

float4 ps_avc444_aux_v1_array(VSOut inp) : SV_Target {
    uint x = (uint)inp.pos.x;
    uint y = (uint)inp.pos.y;
    if ((x & 1u) == 0u && (y & 1u) == 0u) {
        discard;
    }
    float u;
    float v;
    if ((y & 1u) == 1u) {
        uint u_row = (y & ~15u) + ((y & 15u) >> 1);
        u = tex_y_arr.Load(int4((int)x, (int)u_row, 0, 0));
        v = tex_y_arr.Load(int4((int)x, (int)(u_row + 8u), 0, 0));
    } else {
        float2 uv = tex_uv_arr.Load(int4((int)(x >> 1), (int)(y >> 1), 0, 0));
        u = uv.x;
        v = uv.y;
    }
    return float4(0.0, u, v, 1.0);
}

float4 ps_avc444_aux_v2(VSOut inp) : SV_Target {
    uint x = (uint)inp.pos.x;
    uint y = (uint)inp.pos.y;
    if ((x & 1u) == 0u && (y & 1u) == 0u) {
        discard;
    }
    float u;
    float v;
    if ((x & 1u) == 1u) {
        u = tex_y.Load(int3((int)(x >> 1), (int)y, 0));
        v = tex_y.Load(int3((int)(avc_half_w + (x >> 1)), (int)y, 0));
    } else {
        float2 uv_first = tex_uv.Load(int3((int)(x >> 2), (int)(y >> 1), 0));
        float2 uv_second = tex_uv.Load(int3((int)(avc_quarter_w + (x >> 2)), (int)(y >> 1), 0));
        if ((x & 3u) == 0u) {
            u = uv_first.x;
            v = uv_second.x;
        } else {
            u = uv_first.y;
            v = uv_second.y;
        }
    }
    return float4(0.0, u, v, 1.0);
}

float4 ps_avc444_aux_v2_array(VSOut inp) : SV_Target {
    uint x = (uint)inp.pos.x;
    uint y = (uint)inp.pos.y;
    if ((x & 1u) == 0u && (y & 1u) == 0u) {
        discard;
    }
    float u;
    float v;
    if ((x & 1u) == 1u) {
        u = tex_y_arr.Load(int4((int)(x >> 1), (int)y, 0, 0));
        v = tex_y_arr.Load(int4((int)(avc_half_w + (x >> 1)), (int)y, 0, 0));
    } else {
        float2 uv_first = tex_uv_arr.Load(int4((int)(x >> 2), (int)(y >> 1), 0, 0));
        float2 uv_second = tex_uv_arr.Load(int4((int)(avc_quarter_w + (x >> 2)), (int)(y >> 1), 0, 0));
        if ((x & 3u) == 0u) {
            u = uv_first.x;
            v = uv_second.x;
        } else {
            u = uv_first.y;
            v = uv_second.y;
        }
    }
    return float4(0.0, u, v, 1.0);
}

float3 yuv_bt709_full_to_rgb(float y, float2 uv) {
    float u = uv.x - (128.0 / 255.0);
    float v = uv.y - (128.0 / 255.0);
    float r = y + 1.5748 * v;
    float g = y - 0.187324 * u - 0.468124 * v;
    float b = y + 1.8556 * u;
    return saturate(float3(r, g, b));
}

float4 ps_avc444_display(VSOut inp) : SV_Target {
    int2 p = clamp(
        int2(floor(inp.uv * float2((float)avc_out_w, (float)avc_out_h))),
        int2(0, 0),
        int2((int)avc_out_w - 1, (int)avc_out_h - 1)
    );
    float4 c00 = tex_bgra.Load(int3(p, 0));
    float2 uv = c00.gb;
    if (((p.x & 1) == 0) && ((p.y & 1) == 0)) {
        float4 c10 = tex_bgra.Load(int3(p + int2(1, 0), 0));
        float4 c01 = tex_bgra.Load(int3(p + int2(0, 1), 0));
        float4 c11 = tex_bgra.Load(int3(p + int2(1, 1), 0));
        float2 av = round(c00.gb * 255.0);
        float2 ri = round(c10.gb * 255.0);
        float2 be = round(c01.gb * 255.0);
        float2 di = round(c11.gb * 255.0);
        float2 rev = clamp(4.0 * av - ri - be - di, 0.0, 255.0);
        float2 filtered = (abs(rev - av) < 30.0) ? av : rev;
        uv = filtered / 255.0;
    }
    return float4(yuv_bt709_full_to_rgb(c00.r, uv), 1.0);
}

struct VSInstIn {
    float4 rect : INST_RECT;
};

VSOut vs_rect_instanced(VSInstIn inp, uint vid : SV_VertexID) {
    float2 corners[6] = {
        float2(inp.rect.x, inp.rect.y),
        float2(inp.rect.z, inp.rect.y),
        float2(inp.rect.x, inp.rect.w),
        float2(inp.rect.x, inp.rect.w),
        float2(inp.rect.z, inp.rect.y),
        float2(inp.rect.z, inp.rect.w)
    };
    float2 px = corners[vid];
    float2 uv = px / float2((float)avc_out_w, (float)avc_out_h);
    VSOut o;
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}
"#;

    struct CompiledShaders {
        vs: Vec<u8>,
        vs_rect_instanced: Vec<u8>,
        ps_bgra: Vec<u8>,
        ps_bgra_array: Vec<u8>,
        ps_nv12: Vec<u8>,
        ps_nv12_array: Vec<u8>,
        ps_avc444_main: Vec<u8>,
        ps_avc444_main_array: Vec<u8>,
        ps_avc444_aux_v1: Vec<u8>,
        ps_avc444_aux_v1_array: Vec<u8>,
        ps_avc444_aux_v2: Vec<u8>,
        ps_avc444_aux_v2_array: Vec<u8>,
        ps_avc444_display: Vec<u8>,
    }

    static SHADER_CACHE: OnceLock<Result<CompiledShaders, String>> = OnceLock::new();

    fn get_compiled_shaders() -> CoreResult<&'static CompiledShaders> {
        let res = SHADER_CACHE.get_or_init(|| {
            (|| -> CoreResult<CompiledShaders> {
                Ok(CompiledShaders {
                    vs: compile_shader(s!("vs_main"), s!("vs_4_0"))?,
                    vs_rect_instanced: compile_shader(s!("vs_rect_instanced"), s!("vs_4_0"))?,
                    ps_bgra: compile_shader(s!("ps_bgra"), s!("ps_4_0"))?,
                    ps_bgra_array: compile_shader(s!("ps_bgra_array"), s!("ps_4_0"))?,
                    ps_nv12: compile_shader(s!("ps_nv12"), s!("ps_4_0"))?,
                    ps_nv12_array: compile_shader(s!("ps_nv12_array"), s!("ps_4_0"))?,
                    ps_avc444_main: compile_shader(s!("ps_avc444_main"), s!("ps_4_0"))?,
                    ps_avc444_main_array: compile_shader(s!("ps_avc444_main_array"), s!("ps_4_0"))?,
                    ps_avc444_aux_v1: compile_shader(s!("ps_avc444_aux_v1"), s!("ps_4_0"))?,
                    ps_avc444_aux_v1_array: compile_shader(s!("ps_avc444_aux_v1_array"), s!("ps_4_0"))?,
                    ps_avc444_aux_v2: compile_shader(s!("ps_avc444_aux_v2"), s!("ps_4_0"))?,
                    ps_avc444_aux_v2_array: compile_shader(s!("ps_avc444_aux_v2_array"), s!("ps_4_0"))?,
                    ps_avc444_display: compile_shader(s!("ps_avc444_display"), s!("ps_4_0"))?,
                })
            })()
            .map_err(|e| e.to_string())
        });
        res.as_ref().map_err(|e| CoreError::RenderBackend(e.clone()))
    }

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

    struct Avc444Target {
        width: u32,
        height: u32,
        tex_w: u32,
        tex_h: u32,
        _tex: ID3D11Texture2D,
        rtv: ID3D11RenderTargetView,
        srv: ID3D11ShaderResourceView,
    }

    struct BgraIntermediate {
        width: u32,
        height: u32,
        _tex: ID3D11Texture2D,
        rtv: ID3D11RenderTargetView,
        srv: ID3D11ShaderResourceView,
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Avc444Params {
        avc_out_w: u32,
        avc_out_h: u32,
        avc_half_w: u32,
        avc_quarter_w: u32,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LastPresentedSource {
        BgraUpload,
        Nv12Upload,
        GpuNv12Copy(u32, u32),
        GpuBgraCopy(u32, u32),
        GpuAvc444(u32, u32),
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
        vs_rect_instanced: ID3D11VertexShader,
        rect_input_layout: ID3D11InputLayout,
        rect_inst_vb: ID3D11Buffer,
        ps_bgra: ID3D11PixelShader,
        ps_bgra_array: ID3D11PixelShader,
        ps_nv12: ID3D11PixelShader,
        ps_nv12_array: ID3D11PixelShader,
        ps_avc444_main: ID3D11PixelShader,
        ps_avc444_main_array: ID3D11PixelShader,
        ps_avc444_aux_v1: ID3D11PixelShader,
        ps_avc444_aux_v1_array: ID3D11PixelShader,
        ps_avc444_aux_v2: ID3D11PixelShader,
        ps_avc444_aux_v2_array: ID3D11PixelShader,
        ps_avc444_display: ID3D11PixelShader,
        sampler_linear: ID3D11SamplerState,
        sampler_point: ID3D11SamplerState,
        rasterizer_scissor: ID3D11RasterizerState,
        blend_rgb: ID3D11BlendState,
        blend_gb: ID3D11BlendState,
        cb_avc444: ID3D11Buffer,
        last_avc444_params: Option<Avc444Params>,

        bgra_upload: Option<TexWithSrv>,
        nv12_y_upload: Option<TexWithSrv>,
        nv12_uv_upload: Option<TexWithSrv>,
        gpu_nv12_copy: Option<Nv12CopyTarget>,
        gpu_nv12_copy_aux: Option<Nv12CopyTarget>,
        gpu_bgra_copy: Option<TexWithSrv>,
        avc444_target: Option<Avc444Target>,
        avc444_bgra_target: Option<BgraIntermediate>,
        nv12_srv_cache: HashMap<(usize, u32), (ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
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

            let shaders = get_compiled_shaders()?;

            let mut vs = None;
            let mut vs_rect_instanced = None;
            let mut rect_input_layout = None;
            let mut ps_bgra = None;
            let mut ps_bgra_array = None;
            let mut ps_nv12 = None;
            let mut ps_nv12_array = None;
            let mut ps_avc444_main = None;
            let mut ps_avc444_main_array = None;
            let mut ps_avc444_aux_v1 = None;
            let mut ps_avc444_aux_v1_array = None;
            let mut ps_avc444_aux_v2 = None;
            let mut ps_avc444_aux_v2_array = None;
            let mut ps_avc444_display = None;

            let inst_elem = D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("INST_RECT"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
                InstanceDataStepRate: 1,
            };

            unsafe {
                device
                    .CreateVertexShader(&shaders.vs, None, Some(&mut vs))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateVertexShader: {e}")))?;
                device
                    .CreateVertexShader(&shaders.vs_rect_instanced, None, Some(&mut vs_rect_instanced))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateVertexShader(inst): {e}")))?;
                device
                    .CreateInputLayout(
                        &[inst_elem],
                        &shaders.vs_rect_instanced,
                        Some(&mut rect_input_layout),
                    )
                    .map_err(|e| CoreError::RenderBackend(format!("CreateInputLayout: {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_bgra, None, Some(&mut ps_bgra))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(bgra): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_bgra_array, None, Some(&mut ps_bgra_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(bgra_arr): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_nv12, None, Some(&mut ps_nv12))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(nv12): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_nv12_array, None, Some(&mut ps_nv12_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(nv12_arr): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_main, None, Some(&mut ps_avc444_main))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_main): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_main_array, None, Some(&mut ps_avc444_main_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_main_arr): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_aux_v1, None, Some(&mut ps_avc444_aux_v1))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_v1): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_aux_v1_array, None, Some(&mut ps_avc444_aux_v1_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_v1_arr): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_aux_v2, None, Some(&mut ps_avc444_aux_v2))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_v2): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_aux_v2_array, None, Some(&mut ps_avc444_aux_v2_array))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_v2_arr): {e}")))?;
                device
                    .CreatePixelShader(&shaders.ps_avc444_display, None, Some(&mut ps_avc444_display))
                    .map_err(|e| CoreError::RenderBackend(format!("CreatePixelShader(avc444_disp): {e}")))?;
            }

            let sampler_linear = Self::create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
            let sampler_point = Self::create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_POINT)?;
            let rasterizer_scissor = Self::create_scissor_rasterizer(&device)?;
            let blend_rgb = Self::create_write_mask_blend(
                &device,
                (D3D11_COLOR_WRITE_ENABLE_RED.0
                    | D3D11_COLOR_WRITE_ENABLE_GREEN.0
                    | D3D11_COLOR_WRITE_ENABLE_BLUE.0) as u8,
            )?;
            let blend_gb = Self::create_write_mask_blend(
                &device,
                (D3D11_COLOR_WRITE_ENABLE_GREEN.0 | D3D11_COLOR_WRITE_ENABLE_BLUE.0) as u8,
            )?;
            let cb_avc444 = Self::create_avc444_cb(&device)?;
            let rect_inst_vb = Self::create_rect_instance_vb(&device)?;

            let mut presenter = Self {
                device,
                context,
                swapchain,
                swapchain_flags,
                allow_tearing: effective_tearing,
                rtv: None,
                swapchain_size: (w, h),
                vs: vs.unwrap(),
                vs_rect_instanced: vs_rect_instanced.unwrap(),
                rect_input_layout: rect_input_layout.unwrap(),
                rect_inst_vb,
                ps_bgra: ps_bgra.unwrap(),
                ps_bgra_array: ps_bgra_array.unwrap(),
                ps_nv12: ps_nv12.unwrap(),
                ps_nv12_array: ps_nv12_array.unwrap(),
                ps_avc444_main: ps_avc444_main.unwrap(),
                ps_avc444_main_array: ps_avc444_main_array.unwrap(),
                ps_avc444_aux_v1: ps_avc444_aux_v1.unwrap(),
                ps_avc444_aux_v1_array: ps_avc444_aux_v1_array.unwrap(),
                ps_avc444_aux_v2: ps_avc444_aux_v2.unwrap(),
                ps_avc444_aux_v2_array: ps_avc444_aux_v2_array.unwrap(),
                ps_avc444_display: ps_avc444_display.unwrap(),
                sampler_linear,
                sampler_point,
                rasterizer_scissor,
                blend_rgb,
                blend_gb,
                cb_avc444,
                last_avc444_params: None,
                bgra_upload: None,
                nv12_y_upload: None,
                nv12_uv_upload: None,
                gpu_nv12_copy: None,
                gpu_nv12_copy_aux: None,
                gpu_bgra_copy: None,
                avc444_target: None,
                avc444_bgra_target: None,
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

        pub fn redraw(&mut self, scale_mode: ScaleMode) -> CoreResult<()> {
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
                Some(LastPresentedSource::GpuAvc444(w, h)) => {
                    if self.avc444_target.is_some() {
                        return self.present_avc444_display(w, h, scale_mode, None);
                    }
                }
                None => {}
            }
            Ok(())
        }

        pub fn present_batch(
            &mut self,
            surfaces: &[FrameSurface],
            scale_mode: ScaleMode,
        ) -> CoreResult<usize> {
            if surfaces.is_empty() {
                return Ok(0);
            }
            if surfaces.len() == 1 {
                return self.present(&surfaces[0], scale_mode);
            }

            let mut total = 0usize;
            let mut pending_avc444: Option<(u32, u32, Vec<DirtyRect>)> = None;
            let mut pending_bgra: Option<(u32, u32, ID3D11ShaderResourceView, Vec<DirtyRect>)> =
                None;

            for surface in surfaces {
                match surface {
                    FrameSurface::D3d11Avc444 {
                        width,
                        height,
                        layout,
                        main,
                        aux,
                    } => {
                        if let Some((bw, bh, srv, dirty)) = pending_bgra.take() {
                            self.last_source = Some(LastPresentedSource::BgraUpload);
                            self.draw_and_present_with_dirty(
                                bw,
                                bh,
                                scale_mode,
                                &self.ps_bgra,
                                &[Some(srv)],
                                Some(&dirty),
                            )?;
                        }
                        if let Some((aw, ah, _)) = &pending_avc444
                            && (*aw != *width || *ah != *height)
                        {
                            let (aw, ah, dirty) = pending_avc444.take().unwrap();
                            self.last_source = Some(LastPresentedSource::GpuAvc444(aw, ah));
                            self.present_avc444_display(aw, ah, scale_mode, Some(&dirty))?;
                        }
                        let dirty =
                            self.update_avc444_target(*width, *height, *layout, main, aux)?;
                        total += dirty.len().max(1);
                        match &mut pending_avc444 {
                            Some((_, _, acc)) => push_and_cap_dirty_rects(acc, &dirty, 64),
                            None => {
                                let mut acc = Vec::new();
                                push_and_cap_dirty_rects(&mut acc, &dirty, 64);
                                pending_avc444 = Some((*width, *height, acc));
                            }
                        }
                    }
                    FrameSurface::BgraDirty {
                        width,
                        height,
                        stride,
                        data,
                        dirty_rects,
                    } => {
                        if let Some((aw, ah, dirty)) = pending_avc444.take() {
                            self.last_source = Some(LastPresentedSource::GpuAvc444(aw, ah));
                            self.present_avc444_display(aw, ah, scale_mode, Some(&dirty))?;
                        }
                        if let Some((bw, bh, _, _)) = &pending_bgra
                            && (*bw != *width || *bh != *height)
                        {
                            let (bw, bh, srv, dirty) = pending_bgra.take().unwrap();
                            self.last_source = Some(LastPresentedSource::BgraUpload);
                            self.draw_and_present_with_dirty(
                                bw,
                                bh,
                                scale_mode,
                                &self.ps_bgra,
                                &[Some(srv)],
                                Some(&dirty),
                            )?;
                        }
                        let (srv, dirty) =
                            self.upload_bgra_dirty(*width, *height, *stride, data, dirty_rects)?;
                        total += dirty.len();
                        match &mut pending_bgra {
                            Some((_, _, _, acc)) => push_and_cap_dirty_rects(acc, &dirty, 64),
                            None => {
                                let mut acc = Vec::new();
                                push_and_cap_dirty_rects(&mut acc, &dirty, 64);
                                pending_bgra = Some((*width, *height, srv, acc));
                            }
                        }
                    }
                    FrameSurface::BgraPatches {
                        width,
                        height,
                        patches,
                    } => {
                        if let Some((aw, ah, dirty)) = pending_avc444.take() {
                            self.last_source = Some(LastPresentedSource::GpuAvc444(aw, ah));
                            self.present_avc444_display(aw, ah, scale_mode, Some(&dirty))?;
                        }
                        if let Some((bw, bh, _, _)) = &pending_bgra
                            && (*bw != *width || *bh != *height)
                        {
                            let (bw, bh, srv, dirty) = pending_bgra.take().unwrap();
                            self.last_source = Some(LastPresentedSource::BgraUpload);
                            self.draw_and_present_with_dirty(
                                bw,
                                bh,
                                scale_mode,
                                &self.ps_bgra,
                                &[Some(srv)],
                                Some(&dirty),
                            )?;
                        }
                        let Some((srv, dirty)) =
                            self.upload_bgra_patches(*width, *height, patches)?
                        else {
                            continue;
                        };
                        total += dirty.len();
                        match &mut pending_bgra {
                            Some((_, _, _, acc)) => push_and_cap_dirty_rects(acc, &dirty, 64),
                            None => {
                                let mut acc = Vec::new();
                                push_and_cap_dirty_rects(&mut acc, &dirty, 64);
                                pending_bgra = Some((*width, *height, srv, acc));
                            }
                        }
                    }
                    other => {
                        if let Some((aw, ah, dirty)) = pending_avc444.take() {
                            self.last_source = Some(LastPresentedSource::GpuAvc444(aw, ah));
                            self.present_avc444_display(aw, ah, scale_mode, Some(&dirty))?;
                        }
                        if let Some((bw, bh, srv, dirty)) = pending_bgra.take() {
                            self.last_source = Some(LastPresentedSource::BgraUpload);
                            self.draw_and_present_with_dirty(
                                bw,
                                bh,
                                scale_mode,
                                &self.ps_bgra,
                                &[Some(srv)],
                                Some(&dirty),
                            )?;
                        }
                        total += self.present(other, scale_mode)?;
                    }
                }
            }

            if let Some((aw, ah, dirty)) = pending_avc444 {
                self.last_source = Some(LastPresentedSource::GpuAvc444(aw, ah));
                self.present_avc444_display(aw, ah, scale_mode, Some(&dirty))?;
            }
            if let Some((bw, bh, srv, dirty)) = pending_bgra {
                self.last_source = Some(LastPresentedSource::BgraUpload);
                self.draw_and_present_with_dirty(
                    bw,
                    bh,
                    scale_mode,
                    &self.ps_bgra,
                    &[Some(srv)],
                    Some(&dirty),
                )?;
            }

            Ok(total)
        }

        /// Updates persistent GPU targets (`avc444_target` / `bgra_upload`) while the viewport is
        /// hidden so `redraw()` displays an up-to-date frame as soon as the window becomes visible.
        pub fn update_hidden_batch(&mut self, surfaces: &[FrameSurface]) -> CoreResult<usize> {
            let mut total = 0usize;
            for surface in surfaces {
                match surface {
                    FrameSurface::D3d11Avc444 {
                        width,
                        height,
                        layout,
                        main,
                        aux,
                    } => {
                        let dirty =
                            self.update_avc444_target(*width, *height, *layout, main, aux)?;
                        self.last_source = Some(LastPresentedSource::GpuAvc444(*width, *height));
                        total += dirty.len().max(1);
                    }
                    FrameSurface::BgraDirty {
                        width,
                        height,
                        stride,
                        data,
                        dirty_rects,
                    } => {
                        let (_, dirty) =
                            self.upload_bgra_dirty(*width, *height, *stride, data, dirty_rects)?;
                        self.last_source = Some(LastPresentedSource::BgraUpload);
                        total += dirty.len();
                    }
                    FrameSurface::BgraPatches {
                        width,
                        height,
                        patches,
                    } => {
                        if let Some((_, dirty)) =
                            self.upload_bgra_patches(*width, *height, patches)?
                        {
                            self.last_source = Some(LastPresentedSource::BgraUpload);
                            total += dirty.len();
                        }
                    }
                    _ => {}
                }
            }
            Ok(total)
        }

        fn upload_bgra_dirty(
            &mut self,
            width: u32,
            height: u32,
            stride: u32,
            data: &[u8],
            dirty_rects: &[DirtyRect],
        ) -> CoreResult<(ID3D11ShaderResourceView, Vec<DirtyRect>)> {
            if width == 0 || height == 0 {
                return Err(CoreError::InvalidArgument(
                    "BgraDirty frame dimensions must be non-zero".to_string(),
                ));
            }
            let min_stride = width.saturating_mul(4);
            if stride < min_stride {
                return Err(CoreError::InvalidArgument(format!(
                    "BgraDirty stride ({stride}) < width * 4 ({min_stride})"
                )));
            }
            let upload = Self::ensure_tex_with_srv(
                &self.device,
                &mut self.bgra_upload,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )?;
            let srv = upload.srv.clone();
            let tex = upload.tex.clone();
            let stride_usize = stride as usize;
            let rects_to_upload: Vec<DirtyRect> = if dirty_rects.is_empty() {
                vec![DirtyRect::full(width, height)]
            } else {
                dirty_rects
                    .iter()
                    .map(|r| r.clamp(width, height))
                    .filter(|r| !r.is_empty())
                    .collect()
            };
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
                        stride,
                        0,
                    );
                }
            }
            Ok((srv, rects_to_upload))
        }

        fn upload_bgra_patches(
            &mut self,
            width: u32,
            height: u32,
            patches: &[rdp_core::BgraPatch],
        ) -> CoreResult<Option<(ID3D11ShaderResourceView, Vec<DirtyRect>)>> {
            if width == 0 || height == 0 {
                return Err(CoreError::InvalidArgument(
                    "BgraPatches frame dimensions must be non-zero".to_string(),
                ));
            }
            if patches.is_empty() {
                return Ok(None);
            }
            let upload = Self::ensure_tex_with_srv(
                &self.device,
                &mut self.bgra_upload,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )?;
            let srv = upload.srv.clone();
            let tex = upload.tex.clone();
            let mut uploaded_rects = Vec::with_capacity(patches.len());
            for patch in patches {
                let r = patch.rect.clamp(width, height);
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
                return Ok(None);
            }
            Ok(Some((srv, uploaded_rects)))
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
                            let (y_srv, uv_srv) = self.get_or_create_nv12_srvs(
                                borrowed,
                                desc.ArraySize,
                                *subresource_index,
                            )?;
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

                FrameSurface::D3d11Avc444 {
                    width,
                    height,
                    layout,
                    main,
                    aux,
                } => {
                    let all_dirty =
                        self.update_avc444_target(*width, *height, *layout, main, aux)?;
                    self.last_source = Some(LastPresentedSource::GpuAvc444(*width, *height));
                    self.present_avc444_display(*width, *height, scale_mode, Some(&all_dirty))?;
                    Ok(all_dirty.len().max(1))
                }

                FrameSurface::DibDirty { .. } => Ok(0),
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

        #[test]
        fn hlsl_avc444_shaders_compile_cleanly() {
            for entry in [
                s!("vs_main"),
                s!("vs_rect_instanced"),
                s!("ps_bgra"),
                s!("ps_bgra_array"),
                s!("ps_nv12"),
                s!("ps_nv12_array"),
                s!("ps_avc444_main"),
                s!("ps_avc444_main_array"),
                s!("ps_avc444_aux_v1"),
                s!("ps_avc444_aux_v1_array"),
                s!("ps_avc444_aux_v2"),
                s!("ps_avc444_aux_v2_array"),
                s!("ps_avc444_display"),
            ] {
                let target = if unsafe { entry.as_bytes() } == b"vs_main"
                    || unsafe { entry.as_bytes() } == b"vs_rect_instanced"
                {
                    s!("vs_4_0")
                } else {
                    s!("ps_4_0")
                };
                let bytecode = compile_shader(entry, target).expect("HLSL shader must compile");
                assert!(!bytecode.is_empty());
            }
        }

        #[test]
        fn nv12_srv_cache_key_distinguishes_textures_and_subresources() {
            let mut cache: HashMap<(usize, u32), u32> = HashMap::new();
            let main_tex = 0x1000usize;
            let aux_tex = 0x2000usize;
            cache.insert((main_tex, 0), 1);
            cache.insert((aux_tex, 0), 2);
            cache.insert((main_tex, 1), 3);
            assert_eq!(cache.get(&(main_tex, 0)), Some(&1));
            assert_eq!(cache.get(&(aux_tex, 0)), Some(&2));
            assert_eq!(cache.get(&(main_tex, 1)), Some(&3));
        }
    }

    impl D3d11Presenter {
        fn create_scissor_rasterizer(device: &ID3D11Device) -> CoreResult<ID3D11RasterizerState> {
            let desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut state = None;
            unsafe {
                device
                    .CreateRasterizerState(&desc, Some(&mut state))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateRasterizerState: {e}")))?;
            }
            Ok(state.unwrap())
        }

        fn create_write_mask_blend(
            device: &ID3D11Device,
            write_mask: u8,
        ) -> CoreResult<ID3D11BlendState> {
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: false.into(),
                RenderTargetWriteMask: write_mask,
                ..Default::default()
            };
            let mut state = None;
            unsafe {
                device
                    .CreateBlendState(&desc, Some(&mut state))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateBlendState: {e}")))?;
            }
            Ok(state.unwrap())
        }

        fn create_rect_instance_vb(device: &ID3D11Device) -> CoreResult<ID3D11Buffer> {
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (64 * std::mem::size_of::<[f32; 4]>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buf = None;
            unsafe {
                device
                    .CreateBuffer(&desc, None, Some(&mut buf))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateBuffer(inst_vb): {e}")))?;
            }
            Ok(buf.unwrap())
        }

        fn update_avc444_cb(&mut self, params: Avc444Params) {
            if self.last_avc444_params == Some(params) {
                return;
            }
            unsafe {
                self.context.UpdateSubresource(
                    &self.cb_avc444,
                    0,
                    None,
                    &params as *const Avc444Params as *const c_void,
                    0,
                    0,
                );
            }
            self.last_avc444_params = Some(params);
        }

        fn draw_rect_batch(&self, target_w: u32, target_h: u32, rects: &[RECT]) {
            let total_area = u64::from(target_w) * u64::from(target_h);
            let dirty_area: u64 = rects
                .iter()
                .map(|r| {
                    u64::from((r.right - r.left).max(0) as u32)
                        * u64::from((r.bottom - r.top).max(0) as u32)
                })
                .sum();
            let use_fullscreen = rects.is_empty()
                || rects.len() > 64
                || dirty_area.saturating_mul(100) > total_area.saturating_mul(65);

            unsafe {
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                if use_fullscreen {
                    self.context.RSSetState(None);
                    self.context.IASetInputLayout(None);
                    self.context.VSSetShader(&self.vs, None);
                    self.context.Draw(3, 0);
                } else if rects.len() == 1 {
                    self.context.RSSetState(&self.rasterizer_scissor);
                    self.context.RSSetScissorRects(Some(&[rects[0]]));
                    self.context.IASetInputLayout(None);
                    self.context.VSSetShader(&self.vs, None);
                    self.context.Draw(3, 0);
                    self.context.RSSetState(None);
                } else {
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if self
                        .context
                        .Map(
                            &self.rect_inst_vb,
                            0,
                            D3D11_MAP_WRITE_DISCARD,
                            0,
                            Some(&mut mapped),
                        )
                        .is_ok()
                        && !mapped.pData.is_null()
                    {
                        let dst = std::slice::from_raw_parts_mut(
                            mapped.pData as *mut [f32; 4],
                            rects.len(),
                        );
                        for (slot, r) in dst.iter_mut().zip(rects.iter()) {
                            *slot = [r.left as f32, r.top as f32, r.right as f32, r.bottom as f32];
                        }
                        self.context.Unmap(&self.rect_inst_vb, 0);
                        self.context.RSSetState(None);
                        self.context.IASetInputLayout(&self.rect_input_layout);
                        let stride = std::mem::size_of::<[f32; 4]>() as u32;
                        let offset = 0u32;
                        self.context.IASetVertexBuffers(
                            0,
                            1,
                            Some(&Some(self.rect_inst_vb.clone())),
                            Some(&stride),
                            Some(&offset),
                        );
                        self.context.VSSetShader(&self.vs_rect_instanced, None);
                        self.context
                            .VSSetConstantBuffers(0, Some(&[Some(self.cb_avc444.clone())]));
                        self.context.DrawInstanced(6, rects.len() as u32, 0, 0);
                    } else {
                        self.context.RSSetState(None);
                        self.context.IASetInputLayout(None);
                        self.context.VSSetShader(&self.vs, None);
                        self.context.Draw(3, 0);
                    }
                }
            }
        }

        fn update_avc444_target(
            &mut self,
            width: u32,
            height: u32,
            layout: Avc444LayoutKind,
            main: &Option<(rdp_core::D3d11TextureHandle, u32, u32, u32, Vec<DirtyRect>)>,
            aux: &Option<(rdp_core::D3d11TextureHandle, u32, u32, u32, Vec<DirtyRect>)>,
        ) -> CoreResult<Vec<DirtyRect>> {
            if width == 0 || height == 0 {
                return Err(CoreError::InvalidArgument(
                    "D3d11Avc444 dimensions must be non-zero".to_string(),
                ));
            }
            let (target_rtv, tex_w, tex_h) = {
                let target = Self::ensure_avc444_target(
                    &self.device,
                    &mut self.avc444_target,
                    width,
                    height,
                )?;
                (target.rtv.clone(), target.tex_w, target.tex_h)
            };
            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: tex_w as f32,
                Height: tex_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };

            if let Some((handle, subresource_index, _, _, rects)) = main {
                let raw_ptr = handle.as_ptr();
                let borrowed = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw_ptr) }.ok_or_else(
                    || {
                        CoreError::InvalidArgument(
                            "Null ID3D11Texture2D pointer in FrameSurface::D3d11Avc444(main)"
                                .to_string(),
                        )
                    },
                )?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { borrowed.GetDesc(&mut desc) };
                let has_srv_bind = (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;
                let (y_srv, uv_srv, is_array) = if has_srv_bind {
                    let (y, uv) =
                        self.get_or_create_nv12_srvs(borrowed, desc.ArraySize, *subresource_index)?;
                    (y, uv, desc.ArraySize > 1)
                } else {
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
                    (copy_target.y_srv.clone(), copy_target.uv_srv.clone(), false)
                };

                self.update_avc444_cb(Avc444Params {
                    avc_out_w: tex_w,
                    avc_out_h: tex_h,
                    avc_half_w: 0,
                    avc_quarter_w: 0,
                });
                let ps = if is_array {
                    self.ps_avc444_main_array.clone()
                } else {
                    self.ps_avc444_main.clone()
                };
                let scissors = build_chroma_scissors(rects, width, height, tex_w, tex_h);
                unsafe {
                    self.context
                        .OMSetRenderTargets(Some(&[Some(target_rtv.clone())]), None);
                    self.context
                        .OMSetBlendState(&self.blend_rgb, None, 0xFFFF_FFFF);
                    self.context.RSSetViewports(Some(&[viewport]));
                    self.context.PSSetShader(&ps, None);
                    self.context
                        .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
                }
                self.draw_rect_batch(tex_w, tex_h, &scissors);
                unsafe {
                    let nulls: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                    self.context.PSSetShaderResources(0, Some(&nulls));
                }
            }

            if let Some((handle, subresource_index, aux_w, _, rects)) = aux {
                let raw_ptr = handle.as_ptr();
                let borrowed = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw_ptr) }.ok_or_else(
                    || {
                        CoreError::InvalidArgument(
                            "Null ID3D11Texture2D pointer in FrameSurface::D3d11Avc444(aux)"
                                .to_string(),
                        )
                    },
                )?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { borrowed.GetDesc(&mut desc) };
                let has_srv_bind = (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;
                let (y_srv, uv_srv, is_array) = if has_srv_bind {
                    let (y, uv) =
                        self.get_or_create_nv12_srvs(borrowed, desc.ArraySize, *subresource_index)?;
                    (y, uv, desc.ArraySize > 1)
                } else {
                    let copy_target = Self::ensure_nv12_copy_target(
                        &self.device,
                        &mut self.gpu_nv12_copy_aux,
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
                    (copy_target.y_srv.clone(), copy_target.uv_srv.clone(), false)
                };

                let eff_aux_w = if *aux_w > 0 { *aux_w } else { desc.Width };
                let half_w = ((eff_aux_w + 15) & !15) >> 1;
                let quarter_w = half_w >> 1;
                self.update_avc444_cb(Avc444Params {
                    avc_out_w: tex_w,
                    avc_out_h: tex_h,
                    avc_half_w: half_w,
                    avc_quarter_w: quarter_w,
                });
                let ps = match (layout, is_array) {
                    (Avc444LayoutKind::V1, false) => self.ps_avc444_aux_v1.clone(),
                    (Avc444LayoutKind::V1, true) => self.ps_avc444_aux_v1_array.clone(),
                    (Avc444LayoutKind::V2, false) => self.ps_avc444_aux_v2.clone(),
                    (Avc444LayoutKind::V2, true) => self.ps_avc444_aux_v2_array.clone(),
                };
                let scissors = build_chroma_scissors(rects, width, height, tex_w, tex_h);
                unsafe {
                    self.context
                        .OMSetRenderTargets(Some(&[Some(target_rtv)]), None);
                    self.context
                        .OMSetBlendState(&self.blend_gb, None, 0xFFFF_FFFF);
                    self.context.RSSetViewports(Some(&[viewport]));
                    self.context.PSSetShader(&ps, None);
                    self.context
                        .PSSetConstantBuffers(0, Some(&[Some(self.cb_avc444.clone())]));
                    self.context
                        .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
                }
                self.draw_rect_batch(tex_w, tex_h, &scissors);
                unsafe {
                    let nulls: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                    self.context.PSSetShaderResources(0, Some(&nulls));
                }
            }

            unsafe {
                self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
                self.context.RSSetState(None);
            }

            let mut all_dirty: Vec<DirtyRect> = Vec::new();
            if let Some((_, _, _, _, rects)) = main {
                push_and_cap_dirty_rects(&mut all_dirty, rects, 64);
            }
            if let Some((_, _, _, _, rects)) = aux {
                push_and_cap_dirty_rects(&mut all_dirty, rects, 64);
            }
            Ok(all_dirty)
        }

        fn create_avc444_cb(device: &ID3D11Device) -> CoreResult<ID3D11Buffer> {
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Avc444Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut buf = None;
            unsafe {
                device
                    .CreateBuffer(&desc, None, Some(&mut buf))
                    .map_err(|e| CoreError::RenderBackend(format!("CreateBuffer(cb): {e}")))?;
            }
            Ok(buf.unwrap())
        }

        fn ensure_avc444_target<'a>(
            device: &ID3D11Device,
            slot: &'a mut Option<Avc444Target>,
            width: u32,
            height: u32,
        ) -> CoreResult<&'a Avc444Target> {
            let tex_w = width.next_multiple_of(2).max(2);
            let tex_h = height.next_multiple_of(2).max(2);
            let needs_new = slot
                .as_ref()
                .map(|t| t.tex_w != tex_w || t.tex_h != tex_h || t.width != width || t.height != height)
                .unwrap_or(true);
            if needs_new {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: tex_w,
                    Height: tex_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                };
                let mut tex = None;
                let mut rtv = None;
                let mut srv = None;
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| CoreError::RenderBackend(format!("CreateTexture2D(avc444): {e}")))?;
                    let t = tex.as_ref().unwrap();
                    device
                        .CreateRenderTargetView(t, None, Some(&mut rtv))
                        .map_err(|e| CoreError::RenderBackend(format!("CreateRTV(avc444): {e}")))?;
                    device
                        .CreateShaderResourceView(t, None, Some(&mut srv))
                        .map_err(|e| CoreError::RenderBackend(format!("CreateSRV(avc444): {e}")))?;
                }
                *slot = Some(Avc444Target {
                    width,
                    height,
                    tex_w,
                    tex_h,
                    _tex: tex.unwrap(),
                    rtv: rtv.unwrap(),
                    srv: srv.unwrap(),
                });
            }
            Ok(slot.as_ref().unwrap())
        }

        fn get_or_create_nv12_srvs(
            &mut self,
            borrowed: &ID3D11Texture2D,
            array_size: u32,
            subresource_index: u32,
        ) -> CoreResult<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
            let key = (borrowed.as_raw() as usize, subresource_index);
            if let Some(cached) = self.nv12_srv_cache.get(&key) {
                return Ok((cached.0.clone(), cached.1.clone()));
            }
            if self.nv12_srv_cache.len() >= 64 {
                self.nv12_srv_cache.clear();
            }
            let pair = Self::create_nv12_srvs(&self.device, borrowed, array_size, subresource_index)?;
            self.nv12_srv_cache
                .insert(key, (pair.0.clone(), pair.1.clone()));
            Ok(pair)
        }

        fn ensure_avc444_bgra_target<'a>(
            device: &ID3D11Device,
            slot: &'a mut Option<BgraIntermediate>,
            width: u32,
            height: u32,
        ) -> CoreResult<(&'a BgraIntermediate, bool)> {
            let needs_new = slot
                .as_ref()
                .map(|t| t.width != width || t.height != height)
                .unwrap_or(true);
            if needs_new {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                };
                let mut tex = None;
                let mut rtv = None;
                let mut srv = None;
                unsafe {
                    device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .map_err(|e| {
                            CoreError::RenderBackend(format!("CreateTexture2D(avc444_bgra): {e}"))
                        })?;
                    let t = tex.as_ref().unwrap();
                    device
                        .CreateRenderTargetView(t, None, Some(&mut rtv))
                        .map_err(|e| {
                            CoreError::RenderBackend(format!("CreateRTV(avc444_bgra): {e}"))
                        })?;
                    device
                        .CreateShaderResourceView(t, None, Some(&mut srv))
                        .map_err(|e| {
                            CoreError::RenderBackend(format!("CreateSRV(avc444_bgra): {e}"))
                        })?;
                }
                *slot = Some(BgraIntermediate {
                    width,
                    height,
                    _tex: tex.unwrap(),
                    rtv: rtv.unwrap(),
                    srv: srv.unwrap(),
                });
            }
            Ok((slot.as_ref().unwrap(), needs_new))
        }

        fn present_avc444_display(
            &mut self,
            src_w: u32,
            src_h: u32,
            scale_mode: ScaleMode,
            dirty_rects: Option<&[DirtyRect]>,
        ) -> CoreResult<()> {
            let target_srv = self
                .avc444_target
                .as_ref()
                .ok_or_else(|| {
                    CoreError::RenderBackend("avc444_target is not initialized".to_string())
                })?
                .srv
                .clone();

            self.update_avc444_cb(Avc444Params {
                avc_out_w: src_w,
                avc_out_h: src_h,
                avc_half_w: 0,
                avc_quarter_w: 0,
            });
            unsafe {
                self.context
                    .PSSetConstantBuffers(0, Some(&[Some(self.cb_avc444.clone())]));
            }

            let (vp_w, vp_h) = self.swapchain_size;
            let dst = compute_dest_rect(vp_w, vp_h, src_w, src_h, scale_mode);
            if dst.width == src_w && dst.height == src_h {
                return self.draw_and_present_with_dirty(
                    src_w,
                    src_h,
                    scale_mode,
                    &self.ps_avc444_display,
                    &[Some(target_srv)],
                    dirty_rects,
                );
            }

            let (bgra_rtv, bgra_srv, newly_created) = {
                let (bgra, newly_created) = Self::ensure_avc444_bgra_target(
                    &self.device,
                    &mut self.avc444_bgra_target,
                    src_w,
                    src_h,
                )?;
                (bgra.rtv.clone(), bgra.srv.clone(), newly_created)
            };

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: src_w as f32,
                Height: src_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let scissors: Vec<RECT> = if !newly_created {
                dirty_rects
                    .filter(|r| !r.is_empty())
                    .map(|rects| {
                        rects
                            .iter()
                            .filter_map(|r| {
                                let c = r.clamp(src_w, src_h);
                                (!c.is_empty()).then_some(RECT {
                                    left: c.x as i32,
                                    top: c.y as i32,
                                    right: (c.x + c.width) as i32,
                                    bottom: (c.y + c.height) as i32,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            unsafe {
                self.context
                    .OMSetRenderTargets(Some(&[Some(bgra_rtv)]), None);
                self.context.RSSetViewports(Some(&[vp]));
                self.context.PSSetShader(&self.ps_avc444_display, None);
                self.context
                    .PSSetShaderResources(0, Some(&[Some(target_srv)]));
            }
            self.draw_rect_batch(src_w, src_h, &scissors);
            unsafe {
                let nulls: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
                self.context.PSSetShaderResources(0, Some(&nulls));
            }

            self.draw_and_present_with_dirty(
                src_w,
                src_h,
                scale_mode,
                &self.ps_bgra,
                &[Some(bgra_srv)],
                dirty_rects,
            )
        }
    }

    fn build_chroma_scissors(
        rects: &[DirtyRect],
        width: u32,
        height: u32,
        tex_w: u32,
        tex_h: u32,
    ) -> Vec<RECT> {
        if rects.is_empty() {
            return vec![RECT {
                left: 0,
                top: 0,
                right: tex_w as i32,
                bottom: tex_h as i32,
            }];
        }
        let mut out = Vec::with_capacity(rects.len());
        for r in rects {
            let c = r.clamp(width, height);
            if c.is_empty() {
                continue;
            }
            let left = (c.x & !1) as i32;
            let top = (c.y & !1) as i32;
            let right = (c.x + c.width).next_multiple_of(2).min(tex_w) as i32;
            let bottom = (c.y + c.height).next_multiple_of(2).min(tex_h) as i32;
            if left < right && top < bottom {
                out.push(RECT {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
        }
        if out.is_empty() {
            out.push(RECT {
                left: 0,
                top: 0,
                right: tex_w as i32,
                bottom: tex_h as i32,
            });
        }
        out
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
