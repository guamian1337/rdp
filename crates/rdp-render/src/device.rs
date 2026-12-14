use std::any::Any;
use std::sync::Arc;

use rdp_core::{
    ActiveRenderBackend, CoreError, CoreResult, D3d11DeviceHandle, D3d11DeviceProvider,
    GpuAdapterInfo, GpuDeviceConfig, RenderBackend,
};
use tracing::{debug, info, warn};

#[cfg(windows)]
mod win_impl {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_GPU_PREFERENCE_MINIMUM_POWER, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1,
        IDXGIFactory6,
    };
    use windows::core::Interface;

    const VENDOR_INTEL: u32 = 0x8086;
    const VENDOR_AMD: u32 = 0x1002;
    const VENDOR_QUALCOMM_1: u32 = 0x5143;
    const VENDOR_QUALCOMM_2: u32 = 0x4D4F4351;
    const VENDOR_MICROSOFT: u32 = 0x1414;
    const DEVICE_WARP: u32 = 0x008C;

    /// Thread-safe COM lifetime guard for `ID3D11Device` stored inside `D3d11DeviceHandle`.
    struct DeviceLifetimeGuard(#[allow(dead_code)] ID3D11Device);

    // SAFETY: `ID3D11Device` is free-threaded by the Direct3D 11 specification, and we enable
    // `ID3D10Multithread::SetMultithreadProtected(true)` before handing out any handle.
    unsafe impl Send for DeviceLifetimeGuard {}
    unsafe impl Sync for DeviceLifetimeGuard {}

    fn utf16_array_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_string()
    }

    fn is_software_adapter(desc: &DXGI_ADAPTER_DESC1) -> bool {
        let sw_flag = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
        let is_ms_basic = desc.VendorId == VENDOR_MICROSOFT && desc.DeviceId == DEVICE_WARP;
        sw_flag || is_ms_basic
    }

    fn heuristic_is_integrated(
        desc: &DXGI_ADAPTER_DESC1,
        name: &str,
        min_power_luid: Option<(u32, i32)>,
        hw_adapter_count: usize,
    ) -> bool {
        if is_software_adapter(desc) {
            return false;
        }
        let luid = (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);
        let dedicated_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);

        // Discrete GPUs have >= 2 GB dedicated VRAM; integrated GPUs share system RAM
        // and report small dedicated VRAM (typically 0 - 1024 MB).
        if dedicated_mb >= 2048 {
            return false;
        }

        // Most Intel/AMD/Qualcomm iGPUs report <= 512 MB dedicated VRAM + large shared system RAM.
        if dedicated_mb <= 512 {
            return true;
        }

        // If Windows DXGI reports a minimum-power GPU and dedicated VRAM is < 2 GB,
        // trust DXGI's minimum-power preference when multiple hardware GPUs exist.
        if hw_adapter_count > 1 && min_power_luid == Some(luid) {
            return true;
        }

        match desc.VendorId {
            VENDOR_INTEL => true,
            VENDOR_AMD => {
                let lower = name.to_ascii_lowercase();
                lower.contains("radeon(tm) graphics")
                    || lower.contains("radeon graphics")
                    || lower.contains("vega")
                    || lower.contains("780m")
                    || lower.contains("680m")
                    || lower.contains("890m")
            }
            VENDOR_QUALCOMM_1 | VENDOR_QUALCOMM_2 => true,
            _ => false,
        }
    }

    fn desc_to_adapter_info(
        desc: &DXGI_ADAPTER_DESC1,
        min_power_luid: Option<(u32, i32)>,
        hw_adapter_count: usize,
    ) -> GpuAdapterInfo {
        let name = utf16_array_to_string(&desc.Description);
        let is_software = is_software_adapter(desc);
        let is_integrated =
            heuristic_is_integrated(desc, &name, min_power_luid, hw_adapter_count);
        GpuAdapterInfo {
            name,
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            luid_low: desc.AdapterLuid.LowPart,
            luid_high: desc.AdapterLuid.HighPart,
            is_integrated,
            is_software,
            dedicated_vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
            shared_system_mb: (desc.SharedSystemMemory as u64) / (1024 * 1024),
        }
    }

    fn query_min_power_luid(factory: &IDXGIFactory1) -> Option<(u32, i32)> {
        let factory6: IDXGIFactory6 = factory.cast().ok()?;
        let mut idx = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match unsafe {
                factory6.EnumAdapterByGpuPreference(idx, DXGI_GPU_PREFERENCE_MINIMUM_POWER)
            } {
                Ok(a) => a,
                Err(_) => return None,
            };
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                if !is_software_adapter(&desc) {
                    return Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart));
                }
            }
            idx += 1;
        }
    }

    struct EnumeratedAdapter {
        adapter: IDXGIAdapter1,
        info: GpuAdapterInfo,
    }

    fn enumerate_raw_adapters() -> CoreResult<Vec<EnumeratedAdapter>> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| CoreError::RenderBackend(format!("CreateDXGIFactory1 failed: {e}")))?;

        let min_power_luid = query_min_power_luid(&factory);

        let mut raw_list: Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = Vec::new();
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                raw_list.push((adapter, desc));
            }
            idx += 1;
        }

        let hw_count = raw_list
            .iter()
            .filter(|(_, d)| !is_software_adapter(d))
            .count();

        let result = raw_list
            .into_iter()
            .map(|(adapter, desc)| {
                let info = desc_to_adapter_info(&desc, min_power_luid, hw_count);
                EnumeratedAdapter { adapter, info }
            })
            .collect();

        Ok(result)
    }

    pub fn enumerate_adapters() -> CoreResult<Vec<GpuAdapterInfo>> {
        Ok(enumerate_raw_adapters()?
            .into_iter()
            .map(|e| e.info)
            .collect())
    }

    fn pick_adapter_index(
        candidates: &[GpuAdapterInfo],
        config: &GpuDeviceConfig,
    ) -> CoreResult<usize> {
        if candidates.is_empty() {
            return Err(CoreError::RenderBackend(
                "No DXGI graphics adapters found".to_string(),
            ));
        }

        // 1. Explicit LUID override
        if let Some((low, high)) = config.preferred_adapter_luid {
            if let Some(pos) = candidates
                .iter()
                .position(|info| info.luid_low == low && info.luid_high == high)
            {
                return Ok(pos);
            }
            warn!(
                luid_low = low,
                luid_high = high,
                "Preferred adapter LUID not found; falling back to automatic selection"
            );
        }

        // 2. Pick the first hardware adapter in DXGI default enumeration order
        //    (the system/display default primary GPU).
        if let Some(pos) = candidates.iter().position(|info| !info.is_software) {
            return Ok(pos);
        }

        // 3. Fall back to software (WARP) only when allowed.
        if config.allow_warp_fallback {
            return Ok(0);
        }

        Err(CoreError::RenderBackend(
            "No hardware DXGI adapter available and WARP fallback is disabled".to_string(),
        ))
    }

    fn pick_adapter(
        mut candidates: Vec<EnumeratedAdapter>,
        config: &GpuDeviceConfig,
    ) -> CoreResult<EnumeratedAdapter> {
        let infos: Vec<GpuAdapterInfo> = candidates.iter().map(|c| c.info.clone()).collect();
        let chosen_idx = pick_adapter_index(&infos, config)?;
        Ok(candidates.swap_remove(chosen_idx))
    }

    fn try_create_d3d11_device(
        adapter: &IDXGIAdapter,
        flags: D3D11_CREATE_DEVICE_FLAG,
        levels: &[D3D_FEATURE_LEVEL],
    ) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut out_level = D3D_FEATURE_LEVEL_11_0;

        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut out_level),
                Some(&mut context),
            )?;
        }

        let device = device.ok_or_else(|| {
            windows::core::Error::from(windows::Win32::Foundation::E_FAIL)
        })?;
        let context = context.ok_or_else(|| {
            windows::core::Error::from(windows::Win32::Foundation::E_FAIL)
        })?;
        Ok((device, context, out_level))
    }

    /// Single shared `ID3D11Device` + `ID3D11DeviceContext` owned by `rdp-render` and
    /// optionally shared with D3D11VA decoders in `rdp-client`.
    #[derive(Clone)]
    pub struct SharedD3d11Device {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter_info: GpuAdapterInfo,
        video_support: bool,
        multithread_protected: bool,
    }

    // SAFETY: `ID3D11Device` is thread-safe and `ID3D10Multithread::SetMultithreadProtected(true)`
    // protects immediate context access across threads.
    unsafe impl Send for SharedD3d11Device {}
    unsafe impl Sync for SharedD3d11Device {}

    impl SharedD3d11Device {
        pub fn create(config: &GpuDeviceConfig) -> CoreResult<Self> {
            if config.backend == RenderBackend::ForceCpu {
                return Err(CoreError::RenderBackend(
                    "D3D11 creation skipped because backend is ForceCpu".to_string(),
                ));
            }

            let candidates = enumerate_raw_adapters()?;
            for c in &candidates {
                debug!(
                    name = %c.info.name,
                    vendor = format_args!("0x{:04x}", c.info.vendor_id),
                    integrated = c.info.is_integrated,
                    software = c.info.is_software,
                    vram_mb = c.info.dedicated_vram_mb,
                    "Enumerated DXGI adapter"
                );
            }

            let chosen = pick_adapter(candidates, config)?;
            let dxgi_adapter: IDXGIAdapter = chosen.adapter.cast().map_err(|e| {
                CoreError::RenderBackend(format!("IDXGIAdapter1 -> IDXGIAdapter cast failed: {e}"))
            })?;

            let levels_11_1 = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let levels_11_0 = [
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];

            let mut video_support = config.enable_video_support;
            let primary_flags = if video_support {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
            } else {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
            };

            let created = try_create_d3d11_device(&dxgi_adapter, primary_flags, &levels_11_1)
                .or_else(|_| try_create_d3d11_device(&dxgi_adapter, primary_flags, &levels_11_0))
                .or_else(|err| {
                    if video_support {
                        warn!(
                            error = %err,
                            adapter = %chosen.info.name,
                            "D3D11CreateDevice with VIDEO_SUPPORT failed; retrying without VIDEO_SUPPORT"
                        );
                        video_support = false;
                        try_create_d3d11_device(
                            &dxgi_adapter,
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            &levels_11_1,
                        )
                        .or_else(|_| {
                            try_create_d3d11_device(
                                &dxgi_adapter,
                                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                &levels_11_0,
                            )
                        })
                    } else {
                        Err(err)
                    }
                });

            let (device, context, feature_level) = created.map_err(|e| {
                CoreError::RenderBackend(format!(
                    "D3D11CreateDevice failed on '{}': {e}",
                    chosen.info.name
                ))
            })?;

            let multithread_protected = match device.cast::<ID3D10Multithread>() {
                Ok(mt) => unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                    mt.GetMultithreadProtected().as_bool()
                },
                Err(e) => {
                    warn!(error = %e, "Failed to query ID3D10Multithread on D3D11 device");
                    false
                }
            };

            if !multithread_protected {
                warn!(
                    adapter = %chosen.info.name,
                    "D3D11 device multithread protection is disabled; cross-thread context access may be unsafe"
                );
            }

            info!(
                adapter = %chosen.info.name,
                integrated = chosen.info.is_integrated,
                vram_mb = chosen.info.dedicated_vram_mb,
                feature_level = format_args!("0x{:x}", feature_level.0),
                video_support,
                multithread_protected,
                "Initialized shared D3D11 device"
            );

            Ok(Self {
                device,
                context,
                adapter_info: chosen.info,
                video_support,
                multithread_protected,
            })
        }

        #[inline]
        pub fn device(&self) -> &ID3D11Device {
            &self.device
        }

        #[inline]
        pub fn context(&self) -> &ID3D11DeviceContext {
            &self.context
        }

        #[inline]
        pub fn adapter_info(&self) -> &GpuAdapterInfo {
            &self.adapter_info
        }

        #[inline]
        pub fn has_video_support(&self) -> bool {
            self.video_support
        }

        #[inline]
        pub fn is_multithread_protected(&self) -> bool {
            self.multithread_protected
        }

        /// Builds a reference-counted `D3d11DeviceHandle` keeping the underlying COM
        /// `ID3D11Device` alive for as long as any clone of the handle exists.
        pub fn to_handle(&self) -> Option<D3d11DeviceHandle> {
            let guard: Arc<dyn Any + Send + Sync> =
                Arc::new(DeviceLifetimeGuard(self.device.clone()));
            D3d11DeviceHandle::new(self.device.as_raw(), self.adapter_info.clone(), Some(guard))
        }
    }

    impl D3d11DeviceProvider for SharedD3d11Device {
        fn d3d11_device(&self) -> Option<D3d11DeviceHandle> {
            self.to_handle()
        }

        fn active_backend(&self) -> ActiveRenderBackend {
            ActiveRenderBackend::D3d11
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sample_adapter(
            name: &str,
            luid_low: u32,
            is_integrated: bool,
            is_software: bool,
            vram_mb: u64,
        ) -> GpuAdapterInfo {
            GpuAdapterInfo {
                name: name.to_string(),
                vendor_id: 0x10DE,
                device_id: luid_low,
                luid_low,
                luid_high: 0,
                is_integrated,
                is_software,
                dedicated_vram_mb: vram_mb,
                shared_system_mb: 8192,
            }
        }

        #[test]
        fn pick_adapter_uses_dxgi_default_order_and_skips_software() {
            let warp = sample_adapter("Microsoft Basic Render Driver", 1, false, true, 0);
            let dgpu = sample_adapter("NVIDIA GeForce RTX", 2, false, false, 8192);
            let igpu = sample_adapter("Intel(R) Graphics", 3, true, false, 128);

            // Default config skips WARP and picks first hardware adapter (dgpu) without favoring igpu.
            let cfg = GpuDeviceConfig::default();
            assert_eq!(
                pick_adapter_index(&[warp.clone(), dgpu.clone(), igpu.clone()], &cfg).unwrap(),
                1
            );

            // LUID override selects igpu when explicitly requested.
            let luid_cfg = GpuDeviceConfig {
                preferred_adapter_luid: Some((3, 0)),
                ..GpuDeviceConfig::default()
            };
            assert_eq!(
                pick_adapter_index(&[warp.clone(), dgpu, igpu], &luid_cfg).unwrap(),
                2
            );

            // Software-only fails unless allow_warp_fallback is true.
            assert!(pick_adapter_index(std::slice::from_ref(&warp), &cfg).is_err());
            let warp_cfg = GpuDeviceConfig {
                allow_warp_fallback: true,
                ..GpuDeviceConfig::default()
            };
            assert_eq!(pick_adapter_index(&[warp], &warp_cfg).unwrap(), 0);
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
    use super::*;

    pub fn enumerate_adapters() -> CoreResult<Vec<GpuAdapterInfo>> {
        Ok(Vec::new())
    }

    #[derive(Clone)]
    pub struct SharedD3d11Device;

    impl SharedD3d11Device {
        pub fn create(_config: &GpuDeviceConfig) -> CoreResult<Self> {
            Err(CoreError::Unsupported(
                "D3D11 is only supported on Windows".to_string(),
            ))
        }

        pub fn adapter_info(&self) -> &GpuAdapterInfo {
            unreachable!()
        }

        pub fn to_handle(&self) -> Option<D3d11DeviceHandle> {
            None
        }
    }

    impl D3d11DeviceProvider for SharedD3d11Device {
        fn d3d11_device(&self) -> Option<D3d11DeviceHandle> {
            None
        }

        fn active_backend(&self) -> ActiveRenderBackend {
            ActiveRenderBackend::Cpu
        }
    }
}

pub use win_impl::{SharedD3d11Device, enumerate_adapters};
