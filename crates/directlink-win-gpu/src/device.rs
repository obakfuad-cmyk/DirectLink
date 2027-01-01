use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIAdapter1};
use windows_core::Interface;

use crate::error::GpuError;

/// Multithread-protected D3D11 device & immediate context shared by capture, HLSL CSC,
/// hardware codec MFT, flip-model swapchain, and `egui` D3D11 overlay.
#[derive(Clone)]
pub struct D3d11DeviceManager {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    is_warp: bool,
}

impl D3d11DeviceManager {
    /// Create a D3D11 device bound explicitly to a specific DXGI adapter (required for
    /// DXGI Desktop Duplication on Optimus / multi-GPU laptops).
    pub fn for_adapter(adapter: &IDXGIAdapter1) -> Result<Self, GpuError> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let base_adapter: IDXGIAdapter = adapter.cast()?;
        let mut device = None;
        let mut context = None;

        // SAFETY: Output pointers are valid local stack variables; D3D_DRIVER_TYPE_UNKNOWN is required when supplying an adapter.
        let res = unsafe {
            D3D11CreateDevice(
                &base_adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if res.is_err() {
            // Retry without VIDEO_SUPPORT flag for virtual/legacy adapters.
            // SAFETY: Same valid stack pointers.
            unsafe {
                D3D11CreateDevice(
                    &base_adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
            }
        }
        let device = device.ok_or(GpuError::DeviceLost)?;
        let context = context.ok_or(GpuError::DeviceLost)?;
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            // SAFETY: Safe immediately after device creation.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        Ok(Self {
            device,
            context,
            is_warp: false,
        })
    }

    /// Create a hardware D3D11 device with `BGRA_SUPPORT | VIDEO_SUPPORT`, falling back cleanly
    /// to WARP software rasterizer if no hardware GPU is reachable (e.g. headless CI).
    pub fn new(allow_warp_fallback: bool) -> Result<Self, GpuError> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        let mut is_warp = false;

        // SAFETY: Output pointers are valid local stack variables; D3D11CreateDevice initializes them on success.
        let hw_res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };

        if hw_res.is_err() {
            // Retry hardware without VIDEO_SUPPORT flag (some virtual adapters reject it).
            // SAFETY: Same valid stack pointers.
            let hw_retry = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if hw_retry.is_err() {
                if !allow_warp_fallback {
                    return Err(GpuError::Win32(hw_retry.unwrap_err()));
                }
                is_warp = true;
                // SAFETY: Same valid stack pointers; WARP device provides full CS 5.0 / D3D11.1 support.
                unsafe {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_WARP,
                        None,
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                }
            }
        }

        let device = device.ok_or(GpuError::DeviceLost)?;
        let context = context.ok_or(GpuError::DeviceLost)?;

        // Enable ID3D11Multithread protection so capture/encode/present threads share safely.
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            // SAFETY: ID3D11Multithread::SetMultithreadProtected is safe to call immediately after creation.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        Ok(Self {
            device,
            context,
            is_warp,
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn is_warp(&self) -> bool {
        self.is_warp
    }

    /// Allocate a VRAM-resident `D3D11_USAGE_DEFAULT` 2D texture.
    pub fn create_default_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_uav: bool,
        bind_rtv: bool,
    ) -> Result<ID3D11Texture2D, GpuError> {
        let mut bind = D3D11_BIND_SHADER_RESOURCE;
        if bind_uav {
            bind |= D3D11_BIND_UNORDERED_ACCESS;
        }
        if bind_rtv {
            bind |= D3D11_BIND_RENDER_TARGET;
        }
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
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: `desc` is fully initialized and `tex` is a valid out-pointer.
        unsafe {
            self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        }
        tex.ok_or(GpuError::DeviceLost)
    }
}

/// Zero-allocation pre-allocated ring pool of VRAM `ID3D11Texture2D` surfaces.
pub struct TextureRingPool {
    textures: Vec<ID3D11Texture2D>,
    next_idx: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl TextureRingPool {
    pub fn new(
        mgr: &D3d11DeviceManager,
        slot_count: usize,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_uav: bool,
        bind_rtv: bool,
    ) -> Result<Self, GpuError> {
        let count = slot_count.max(1);
        let mut textures = Vec::with_capacity(count);
        for _ in 0..count {
            textures.push(mgr.create_default_texture(width, height, format, bind_uav, bind_rtv)?);
        }
        Ok(Self {
            textures,
            next_idx: 0,
            width,
            height,
            format,
        })
    }

    pub fn acquire_slot(&mut self) -> usize {
        let slot = self.next_idx;
        self.next_idx = (self.next_idx + 1) % self.textures.len();
        slot
    }

    pub fn get(&self, slot: usize) -> Result<&ID3D11Texture2D, GpuError> {
        self.textures.get(slot).ok_or(GpuError::InvalidSlot(slot))
    }

    pub fn len(&self) -> usize {
        self.textures.len()
    }

    pub fn is_empty(&self) -> bool {
        self.textures.is_empty()
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn format(&self) -> DXGI_FORMAT {
        self.format
    }
}
