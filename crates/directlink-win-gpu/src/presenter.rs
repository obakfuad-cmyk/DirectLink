use std::cell::Cell;
use std::collections::HashMap;

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT_ALLOW_TEARING, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON, ICONINFO};
use windows_core::Interface;

use crate::device::D3d11DeviceManager;
use crate::error::GpuError;
use crate::shaders::{create_pixel_shader, create_vertex_shader, HLSL_CAS_PRESENT_PS, HLSL_PRESENT_VS};
use crate::video::{Nv12Picture, VideoConverter};

#[repr(C)]
#[derive(Clone, Copy)]
struct CasParams {
    texel_x: f32,
    texel_y: f32,
    sharpness: f32,
    pad: f32,
}

/// Zero-buffer Direct3D 11 Flip-Model Waitable Swapchain presenter with optional VRR tearing
/// and FidelityFX-style CAS sharpening pass.
pub struct FlipModelPresenter {
    mgr: D3d11DeviceManager,
    swapchain: IDXGISwapChain1,
    swapchain2: Option<IDXGISwapChain2>,
    waitable_handle: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps_cas: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster_state: ID3D11RasterizerState,
    cbuffer: ID3D11Buffer,
    frame_tex: Option<(ID3D11Texture2D, u32, u32)>,
    converter: Option<VideoConverter>,
    last_video_rect: Cell<(f32, f32, f32, f32)>,
    allow_tearing: bool,
    width: u32,
    height: u32,
}

/// Compute an aspect-ratio-preserving letterboxed viewport `(x, y, w, h)`.
pub fn compute_aspect_viewport(dst_w: u32, dst_h: u32, src_w: u32, src_h: u32) -> (f32, f32, f32, f32) {
    let dw = dst_w.max(1) as f32;
    let dh = dst_h.max(1) as f32;
    let sw = src_w.max(1) as f32;
    let sh = src_h.max(1) as f32;
    let scale = (dw / sw).min(dh / sh);
    let vw = (sw * scale).max(1.0);
    let vh = (sh * scale).max(1.0);
    let vx = (dw - vw) * 0.5;
    let vy = (dh - vh) * 0.5;
    (vx, vy, vw, vh)
}

/// Shared D3D11 CAS fullscreen draw helper that explicitly resets rasterizer, scissor,
/// blend, depth-stencil, and input-layout state left behind by `egui` or other overlays.
#[allow(clippy::too_many_arguments)]
pub fn draw_frame_cas_with_reset(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    rtv: &ID3D11RenderTargetView,
    dst_w: u32,
    dst_h: u32,
    frame_tex: &ID3D11Texture2D,
    vs: &ID3D11VertexShader,
    ps_cas: &ID3D11PixelShader,
    sampler: &ID3D11SamplerState,
    raster_state: &ID3D11RasterizerState,
    cbuffer: &ID3D11Buffer,
    sharpness: f32,
) -> Result<(f32, f32, f32, f32), GpuError> {
    let mut tex_desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
    // SAFETY: Valid D3D11 texture queried for its actual dimensions.
    unsafe {
        frame_tex.GetDesc(&mut tex_desc);
    }
    let src_w = tex_desc.Width.max(1);
    let src_h = tex_desc.Height.max(1);
    let (vx, vy, vw, vh) = compute_aspect_viewport(dst_w, dst_h, src_w, src_h);

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let params = CasParams {
        texel_x: 1.0 / src_w as f32,
        texel_y: 1.0 / src_h as f32,
        sharpness,
        pad: 0.0,
    };
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    // SAFETY: All COM resources belong to `device`; resetting pipeline state guarantees `egui`'s
    // scissor rect / blend state / input layout never clip or corrupt the video frame.
    unsafe {
        ctx.Map(cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
        std::ptr::copy_nonoverlapping(
            (&params as *const CasParams).cast::<u8>(),
            mapped.pData.cast::<u8>(),
            std::mem::size_of::<CasParams>(),
        );
        ctx.Unmap(cbuffer, 0);

        device.CreateShaderResourceView(frame_tex, None, Some(&mut srv))?;

        // Explicitly reset pipeline state corrupted by prior overlay (`egui`) passes!
        ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
        ctx.ClearRenderTargetView(rtv, &[0.03, 0.04, 0.07, 1.0]);
        ctx.RSSetState(raster_state);
        ctx.RSSetScissorRects(None);
        ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
        ctx.OMSetDepthStencilState(None, 0);
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

        let vp = D3D11_VIEWPORT {
            TopLeftX: vx,
            TopLeftY: vy,
            Width: vw,
            Height: vh,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        ctx.RSSetViewports(Some(&[vp]));
        ctx.VSSetShader(vs, None);
        ctx.PSSetShader(ps_cas, None);
        ctx.PSSetConstantBuffers(0, Some(&[Some(cbuffer.clone())]));
        ctx.PSSetShaderResources(0, Some(&[srv]));
        ctx.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
        ctx.Draw(3, 0);
        ctx.PSSetShaderResources(0, Some(&[None]));
    }
    Ok((vx, vy, vw, vh))
}

impl FlipModelPresenter {
    pub fn new(mgr: D3d11DeviceManager, hwnd: HWND, width: u32, height: u32) -> Result<Self, GpuError> {
        // SAFETY: CreateDXGIFactory1 initializes a valid factory COM object.
        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory1()? };

        let mut allow_tearing = false;
        if let Ok(factory5) = factory.cast::<IDXGIFactory5>() {
            let mut tearing: i32 = 0;
            // SAFETY: Valid stack pointer for BOOL out parameter.
            if unsafe {
                factory5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&mut tearing as *mut i32).cast(),
                    std::mem::size_of::<i32>() as u32,
                )
            }
            .is_ok()
            {
                allow_tearing = tearing != 0;
            }
        }

        let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if allow_tearing {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            Flags: flags,
            ..Default::default()
        };

        // SAFETY: Valid D3D11 device, HWND, and fully initialized DXGI_SWAP_CHAIN_DESC1.
        let swapchain = unsafe { factory.CreateSwapChainForHwnd(mgr.device(), hwnd, &desc, None, None)? };

        let swapchain2 = swapchain.cast::<IDXGISwapChain2>().ok();
        let waitable_handle = if let Some(ref sc2) = swapchain2 {
            // SAFETY: Setting maximum frame latency to 1 enforces zero-buffer playout.
            unsafe {
                let _ = sc2.SetMaximumFrameLatency(1);
                sc2.GetFrameLatencyWaitableObject()
            }
        } else {
            HANDLE::default()
        };

        // SAFETY: Back buffer 0 exists immediately after swapchain creation.
        let back_buf: ID3D11Texture2D = unsafe { swapchain.GetBuffer(0)? };
        let mut rtv = None;
        // SAFETY: Creating RTV for swapchain backbuffer.
        unsafe {
            mgr.device().CreateRenderTargetView(&back_buf, None, Some(&mut rtv))?;
        }
        let rtv = rtv.ok_or(GpuError::DeviceLost)?;

        let (vs, _vs_blob) = create_vertex_shader(mgr.device(), HLSL_PRESENT_VS)?;
        let ps_cas = create_pixel_shader(mgr.device(), HLSL_CAS_PRESENT_PS)?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        // SAFETY: Valid sampler descriptor.
        unsafe {
            mgr.device().CreateSamplerState(&samp_desc, Some(&mut sampler))?;
        }
        let sampler = sampler.ok_or(GpuError::DeviceLost)?;

        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ScissorEnable: false.into(),
            DepthClipEnable: false.into(),
            ..Default::default()
        };
        let mut raster_state = None;
        // SAFETY: Valid rasterizer descriptor with scissor disabled for fullscreen video output.
        unsafe {
            mgr.device()
                .CreateRasterizerState(&raster_desc, Some(&mut raster_state))?;
        }
        let raster_state = raster_state.ok_or(GpuError::DeviceLost)?;

        let params = CasParams {
            texel_x: 1.0 / width.max(1) as f32,
            texel_y: 1.0 / height.max(1) as f32,
            sharpness: 0.5,
            pad: 0.0,
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<CasParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&params as *const CasParams).cast(),
            ..Default::default()
        };
        let mut cbuffer = None;
        // SAFETY: Valid constant buffer descriptor and initial stack data.
        unsafe {
            mgr.device().CreateBuffer(&cb_desc, Some(&init_data), Some(&mut cbuffer))?;
        }
        let cbuffer = cbuffer.ok_or(GpuError::DeviceLost)?;

        Ok(Self {
            mgr,
            swapchain,
            swapchain2,
            waitable_handle,
            rtv: Some(rtv),
            vs,
            ps_cas,
            sampler,
            raster_state,
            cbuffer,
            frame_tex: None,
            converter: None,
            last_video_rect: Cell::new((0.0, 0.0, width.max(1) as f32, height.max(1) as f32)),
            allow_tearing,
            width: width.max(1),
            height: height.max(1),
        })
    }

    /// Returns the last letterboxed video viewport rectangle `(x, y, w, h)` in pixels.
    pub fn video_viewport_rect(&self) -> (f32, f32, f32, f32) {
        self.last_video_rect.get()
    }

    pub fn back_buffer_rtv(&self) -> Option<&ID3D11RenderTargetView> {
        self.rtv.as_ref()
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Clear the swapchain backbuffer (used in launcher mode before rendering `egui`).
    pub fn clear_background(&self, rgba: [f32; 4]) {
        let Some(ref rtv) = self.rtv else { return };
        // SAFETY: Valid RTV owned by this presenter.
        unsafe {
            self.mgr
                .context()
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.mgr.context().ClearRenderTargetView(rtv, &rgba);
        }
    }

    /// Resize flip-model swapchain backbuffers cleanly on `WM_SIZE`.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.width && h == self.height {
            return Ok(());
        }
        let ctx = self.mgr.context();
        // SAFETY: Unbind render targets and drop RTV before ResizeBuffers so buffer 0 has 0 refs.
        unsafe {
            ctx.OMSetRenderTargets(None, None);
            self.rtv = None;
            ctx.Flush();
        }
        let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if self.allow_tearing {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        // SAFETY: Zero outstanding references to swapchain buffers.
        unsafe {
            self.swapchain
                .ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(flags as i32))?;
            let back_buf: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            let mut rtv = None;
            self.mgr
                .device()
                .CreateRenderTargetView(&back_buf, None, Some(&mut rtv))?;
            self.rtv = rtv;
        }
        self.width = w;
        self.height = h;
        Ok(())
    }

    /// Upload a decoded BGRA8 video frame into a reusable VRAM texture and draw via CAS sharpening.
    pub fn upload_and_render_bgra(
        &mut self,
        src_w: u32,
        src_h: u32,
        bgra: &[u8],
        sharpness: f32,
    ) -> Result<(), GpuError> {
        let expected = (src_w as usize) * (src_h as usize) * 4;
        if src_w == 0 || src_h == 0 || bgra.len() < expected {
            return Ok(());
        }
        let tex = &self.frame_texture(src_w, src_h)?;
        // SAFETY: Valid D3D11 default texture updated with matching RowPitch = src_w * 4.
        unsafe {
            self.mgr.context().UpdateSubresource(
                tex,
                0,
                None,
                bgra.as_ptr().cast(),
                src_w * 4,
                0,
            );
        }
        self.render_frame_cas(tex, sharpness)
    }

    /// Draw a picture that is already in video memory on this presenter's device.
    pub fn render_nv12(&mut self, picture: &Nv12Picture, sharpness: f32) -> Result<(), GpuError> {
        let tex = self.frame_texture(picture.width(), picture.height())?;
        if self.converter.is_none() {
            self.converter = Some(VideoConverter::new(self.mgr.clone())?);
        }
        let mut target = None;
        // SAFETY: `tex` is a live render-target texture on this device.
        unsafe {
            self.mgr.device().CreateRenderTargetView(&tex, None, Some(&mut target))?;
        }
        if let (Some(c), Some(target)) = (&self.converter, &target) {
            c.nv12_to_bgra(picture, target);
        }
        self.render_frame_cas(&tex, sharpness)
    }

    /// Texture holding the shown picture, recreated when the size changes.
    fn frame_texture(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D, GpuError> {
        if let Some((tex, w, h)) = &self.frame_tex {
            if (*w, *h) == (width, height) {
                return Ok(tex.clone());
            }
        }
        let tex = self.mgr.create_default_texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, false, true)?;
        self.frame_tex = Some((tex.clone(), width, height));
        Ok(tex)
    }

    /// Re-render the already-uploaded VRAM video texture without re-uploading 1440p BGRA pixels.
    pub fn render_cached_frame(&self, sharpness: f32) -> Result<bool, GpuError> {
        let Some((ref tex, _, _)) = self.frame_tex else {
            return Ok(false);
        };
        self.render_frame_cas(tex, sharpness)?;
        Ok(true)
    }

    pub fn allow_tearing(&self) -> bool {
        self.allow_tearing
    }

    /// Block minimally on the waitable frame latency object for zero-buffer pacing.
    pub fn wait_for_frame_slot(&self, timeout_ms: u32) {
        if !self.waitable_handle.is_invalid() {
            // SAFETY: Waitable handle returned by IDXGISwapChain2 stays valid while swapchain lives.
            unsafe {
                let _ = WaitForSingleObject(self.waitable_handle, timeout_ms);
            }
        }
    }

    /// Draw `frame_tex` through the CAS sharpening pass onto the backbuffer (without presenting yet,
    /// so `egui` D3D11 overlay HUD can render directly on top before `present()`).
    pub fn render_frame_cas(&self, frame_tex: &ID3D11Texture2D, sharpness: f32) -> Result<(), GpuError> {
        let Some(ref rtv) = self.rtv else {
            return Err(GpuError::DeviceLost);
        };
        let rect = draw_frame_cas_with_reset(
            self.mgr.device(),
            self.mgr.context(),
            rtv,
            self.width,
            self.height,
            frame_tex,
            &self.vs,
            &self.ps_cas,
            &self.sampler,
            &self.raster_state,
            &self.cbuffer,
            sharpness,
        )?;
        self.last_video_rect.set(rect);
        Ok(())
    }

    /// Flip immediately (`SyncInterval = 0`) using `DXGI_PRESENT_ALLOW_TEARING` when VRR-capable.
    pub fn present(&self) -> Result<(), GpuError> {
        let flags = if self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0)
        };
        // SAFETY: Swapchain and render target belong to this presenter.
        let hr = unsafe { self.swapchain.Present(0, flags) };
        if hr.is_err() {
            return Err(GpuError::DeviceLost);
        }
        Ok(())
    }

    pub fn swapchain2(&self) -> Option<&IDXGISwapChain2> {
        self.swapchain2.as_ref()
    }
}

/// Client-side hardware cursor shape cache keyed by 8-byte truncated `BLAKE3` hash.
pub struct HardwareCursorCache {
    handles: HashMap<[u8; 8], HICON>,
}

impl Default for HardwareCursorCache {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareCursorCache {
    pub fn new() -> Self {
        Self {
            handles: HashMap::new(),
        }
    }

    /// Compute the 8-byte truncated `BLAKE3` shape hash matching `P0CursorDatagram::shape_hash_short`.
    pub fn shape_hash(bgra_pixels: &[u8]) -> [u8; 8] {
        let digest = blake3::hash(bgra_pixels);
        let mut short = [0u8; 8];
        short.copy_from_slice(&digest.as_bytes()[..8]);
        short
    }

    pub fn get(&self, hash: &[u8; 8]) -> Option<HICON> {
        self.handles.get(hash).copied()
    }

    /// Create and cache a native Win32 hardware cursor handle from BGRA pixel data.
    pub fn insert_bgra(
        &mut self,
        hash: [u8; 8],
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        bgra_pixels: &[u8],
    ) -> Result<HICON, GpuError> {
        if let Some(&existing) = self.handles.get(&hash) {
            return Ok(existing);
        }
        let expected = (width as usize) * (height as usize) * 4;
        if bgra_pixels.len() < expected || width == 0 || height == 0 {
            return Err(GpuError::ShaderCompile("invalid cursor bitmap dimensions".into()));
        }

        // SAFETY: Create Win32 DIB color bitmap + monochrome mask and destroy intermediate GDI objects cleanly.
        let hicon = unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbm_color = windows::Win32::Graphics::Gdi::CreateDIBSection(
                mem_dc,
                &bi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?;
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(bgra_pixels.as_ptr(), bits.cast::<u8>(), expected);
            }
            let hbm_mask = CreateBitmap(width as i32, height as i32, 1, 1, None);
            let info = ICONINFO {
                fIcon: false.into(), // FALSE => cursor
                xHotspot: hotspot_x,
                yHotspot: hotspot_y,
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };
            let icon = CreateIconIndirect(&info)?;
            let _ = DeleteObject(hbm_color);
            let _ = DeleteObject(hbm_mask);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            icon
        };

        self.handles.insert(hash, hicon);
        Ok(hicon)
    }

    pub fn len(&self) -> usize {
        self.handles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }
}

impl Drop for HardwareCursorCache {
    fn drop(&mut self) {
        for (_, hicon) in self.handles.drain() {
            // SAFETY: Each cached HICON was created by CreateIconIndirect and is destroyed exactly once.
            unsafe {
                let _ = DestroyIcon(hicon);
            }
        }
    }
}
