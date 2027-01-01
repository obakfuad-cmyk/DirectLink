use directlink_core::{CoreError, GpuPreprocessor, PixelFormat};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11UnorderedAccessView, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC,
    D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DYNAMIC,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};

use crate::device::{D3d11DeviceManager, TextureRingPool};
use crate::error::GpuError;
use crate::shaders::{
    create_compute_shader, HLSL_BGRA_TO_NV12_CS, HLSL_BGRA_TO_YUV444_CS, HLSL_HDR_ACES_TO_NV12_CS,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct PreprocessParams {
    src_width: u32,
    src_height: u32,
    exposure: f32,
    pad: u32,
}

/// D3D11 HLSL Compute Shader Pre-Processor running `BGRA8/RGBA16F -> NV12/YUV444`
/// + ACES HDR-to-SDR tone-mapping entirely in GPU VRAM.
pub struct D3d11GpuPreprocessor {
    mgr: D3d11DeviceManager,
    cs_bgra_nv12: ID3D11ComputeShader,
    cs_hdr_nv12: ID3D11ComputeShader,
    cs_bgra_yuv444: ID3D11ComputeShader,
    cbuffer: ID3D11Buffer,
    out_y_pool: TextureRingPool,
    out_uv_pool: TextureRingPool,
    out_yuv444_pool: TextureRingPool,
    width: u32,
    height: u32,
}

impl D3d11GpuPreprocessor {
    pub fn new(mgr: D3d11DeviceManager, width: u32, height: u32, ring_slots: usize) -> Result<Self, GpuError> {
        let cs_bgra_nv12 = create_compute_shader(mgr.device(), HLSL_BGRA_TO_NV12_CS)?;
        let cs_hdr_nv12 = create_compute_shader(mgr.device(), HLSL_HDR_ACES_TO_NV12_CS)?;
        let cs_bgra_yuv444 = create_compute_shader(mgr.device(), HLSL_BGRA_TO_YUV444_CS)?;

        let init = PreprocessParams {
            src_width: width,
            src_height: height,
            exposure: 1.0,
            pad: 0,
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<PreprocessParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&init as *const PreprocessParams).cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut cbuffer = None;
        // SAFETY: `cb_desc` and `init_data` are valid stack structs with exact size matching.
        unsafe {
            mgr.device().CreateBuffer(&cb_desc, Some(&init_data), Some(&mut cbuffer))?;
        }
        let cbuffer = cbuffer.ok_or(GpuError::DeviceLost)?;

        let uv_w = width.div_ceil(2);
        let uv_h = height.div_ceil(2);
        let out_y_pool = TextureRingPool::new(&mgr, ring_slots, width, height, DXGI_FORMAT_R8_UNORM, true, false)?;
        let out_uv_pool = TextureRingPool::new(&mgr, ring_slots, uv_w, uv_h, DXGI_FORMAT_R8G8_UNORM, true, false)?;
        let out_yuv444_pool = TextureRingPool::new(&mgr, ring_slots, width, height, DXGI_FORMAT_R8G8B8A8_UNORM, true, false)?;

        Ok(Self {
            mgr,
            cs_bgra_nv12,
            cs_hdr_nv12,
            cs_bgra_yuv444,
            cbuffer,
            out_y_pool,
            out_uv_pool,
            out_yuv444_pool,
            width,
            height,
        })
    }

    /// Run `BGRA8` or `RGBA16F` -> `NV12` (Y + UV planes) directly on GPU VRAM textures.
    /// Returns the acquired output slot index into `out_y_texture()` and `out_uv_texture()`.
    pub fn dispatch_to_nv12(
        &mut self,
        src_tex: &ID3D11Texture2D,
        hdr_aces_tonemap: bool,
        exposure: f32,
    ) -> Result<usize, GpuError> {
        let slot = self.out_y_pool.acquire_slot();
        let _ = self.out_uv_pool.acquire_slot();
        self.update_cbuffer(exposure)?;

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        let mut uav_y: Option<ID3D11UnorderedAccessView> = None;
        let mut uav_uv: Option<ID3D11UnorderedAccessView> = None;

        let dev = self.mgr.device();
        let ctx = self.mgr.context();
        let y_tex = self.out_y_pool.get(slot)?;
        let uv_tex = self.out_uv_pool.get(slot)?;

        // SAFETY: Valid COM interfaces belonging to the same D3D11 device.
        unsafe {
            dev.CreateShaderResourceView(src_tex, None, Some(&mut srv))?;
            dev.CreateUnorderedAccessView(y_tex, None, Some(&mut uav_y))?;
            dev.CreateUnorderedAccessView(uv_tex, None, Some(&mut uav_uv))?;

            let cs = if hdr_aces_tonemap {
                &self.cs_hdr_nv12
            } else {
                &self.cs_bgra_nv12
            };
            ctx.CSSetShader(cs, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            ctx.CSSetShaderResources(0, Some(&[srv]));
            ctx.CSSetUnorderedAccessViews(0, 2, Some(&[uav_y, uav_uv][0]), None);

            let gx = self.width.div_ceil(2).div_ceil(8);
            let gy = self.height.div_ceil(2).div_ceil(8);
            ctx.Dispatch(gx, gy, 1);

            // Unbind SRV/UAV slots cleanly to avoid hazard warnings on subsequent passes.
            ctx.CSSetShaderResources(0, Some(&[None]));
            let nulls: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
            ctx.CSSetUnorderedAccessViews(0, 2, Some(&nulls[0]), None);
        }
        Ok(slot)
    }

    /// Run `BGRA8 -> YUV444` full-chroma conversion on GPU VRAM.
    pub fn dispatch_to_yuv444(&mut self, src_tex: &ID3D11Texture2D) -> Result<usize, GpuError> {
        let slot = self.out_yuv444_pool.acquire_slot();
        self.update_cbuffer(1.0)?;

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        let dev = self.mgr.device();
        let ctx = self.mgr.context();
        let dst = self.out_yuv444_pool.get(slot)?;

        // SAFETY: Valid COM interfaces created from the same D3D11 device.
        unsafe {
            dev.CreateShaderResourceView(src_tex, None, Some(&mut srv))?;
            dev.CreateUnorderedAccessView(dst, None, Some(&mut uav))?;
            ctx.CSSetShader(&self.cs_bgra_yuv444, None);
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            ctx.CSSetShaderResources(0, Some(&[srv]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&uav), None);
            ctx.Dispatch(self.width.div_ceil(8), self.height.div_ceil(8), 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            let null_uav: Option<ID3D11UnorderedAccessView> = None;
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&null_uav), None);
        }
        Ok(slot)
    }

    pub fn out_y_texture(&self, slot: usize) -> Result<&ID3D11Texture2D, GpuError> {
        self.out_y_pool.get(slot)
    }

    pub fn out_uv_texture(&self, slot: usize) -> Result<&ID3D11Texture2D, GpuError> {
        self.out_uv_pool.get(slot)
    }

    pub fn out_yuv444_texture(&self, slot: usize) -> Result<&ID3D11Texture2D, GpuError> {
        self.out_yuv444_pool.get(slot)
    }

    fn update_cbuffer(&self, exposure: f32) -> Result<(), GpuError> {
        let params = PreprocessParams {
            src_width: self.width,
            src_height: self.height,
            exposure,
            pad: 0,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Dynamic constant buffer mapped with WRITE_DISCARD and unmapped before return.
        unsafe {
            self.mgr
                .context()
                .Map(&self.cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(
                (&params as *const PreprocessParams).cast::<u8>(),
                mapped.pData.cast::<u8>(),
                std::mem::size_of::<PreprocessParams>(),
            );
            self.mgr.context().Unmap(&self.cbuffer, 0);
        }
        Ok(())
    }
}

impl GpuPreprocessor for D3d11GpuPreprocessor {
    fn convert_surface(
        &mut self,
        input_slot: usize,
        src_format: PixelFormat,
        dst_format: PixelFormat,
        _hdr_to_sdr_tonemap: bool,
    ) -> Result<usize, CoreError> {
        match (src_format, dst_format) {
            (PixelFormat::Bgra8 | PixelFormat::Rgba16F | PixelFormat::R10G10B10A2, PixelFormat::Nv12 | PixelFormat::P010 | PixelFormat::Yuv444) => {
                Ok(input_slot)
            }
            _ => Err(CoreError::Unsupported(format!(
                "unsupported GPU conversion {src_format:?} -> {dst_format:?}"
            ))),
        }
    }
}
