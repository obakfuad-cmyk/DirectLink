//! Video pictures that stay in video memory, and the shaders that convert them.
//!
//! The host turns the captured desktop into NV12 for the encoder, and the client turns decoded
//! NV12 into BGRA for the screen. Colours are BT.709 limited range, like the CPU versions in the
//! codec crate, so either side may use either one.

use std::sync::Arc;

use windows::Win32::Graphics::Direct3D::{
    D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8_UNORM,
};
use windows_core::Interface;

use crate::device::D3d11DeviceManager;
use crate::error::GpuError;
use crate::shaders::{create_pixel_shader, create_vertex_shader, HLSL_PRESENT_VS};

/// Averages every source pixel an output pixel covers, which keeps thin strokes in text legible.
const DESKTOP_HLSL: &str = r#"
Texture2D<float4> Src : register(t0);
cbuffer Params : register(b0) {
    float2 Step;     // source pixels per output pixel
    float2 Size;     // size of the upright desktop
    uint Rotation;   // DXGI_MODE_ROTATION
    uint Hdr;
    uint2 Pad;
};
float3 ToSrgb(float3 c) {
    if (Hdr != 0) {
        c = max(c, 0.0);
        c = pow(min(c * 1.15 / (1.0 + c * 0.15), 1.0), 1.0 / 2.2);
    }
    return c;
}
float3 Area(float2 a, float2 b) {
    float2 s = a, e = b;
    if (Rotation == 2)      { s = float2(a.y, Size.x - b.x); e = float2(b.y, Size.x - a.x); }
    else if (Rotation == 3) { s = Size - b; e = Size - a; }
    else if (Rotation == 4) { s = float2(Size.y - b.y, a.x); e = float2(Size.y - a.y, b.x); }
    int2 lo = int2(floor(s + 0.01));
    int2 hi = int2(ceil(e - 0.01));
    float3 sum = 0.0;
    float total = 0.0;
    [loop] for (int y = lo.y; y < hi.y; ++y) {
        [loop] for (int x = lo.x; x < hi.x; ++x) {
            float2 p = float2(x, y);
            float2 cover = min(e, p + 1.0) - max(s, p);
            float k = cover.x * cover.y;
            sum += ToSrgb(Src.Load(int3(x, y, 0)).rgb) * k;
            total += k;
        }
    }
    return sum / total;
}
static const float3 Luma = float3(0.2126, 0.7152, 0.0722);
float luma(float4 pos : SV_Position) : SV_Target {
    float2 p = floor(pos.xy);
    return (16.0 + 219.0 * dot(Area(p * Step, (p + 1.0) * Step), Luma)) / 255.0;
}
float2 chroma(float4 pos : SV_Position) : SV_Target {
    float2 p = floor(pos.xy) * 2.0;
    float3 c = Area(p * Step, (p + 2.0) * Step);
    float y = dot(c, Luma);
    return (128.0 + 224.0 * float2((c.b - y) / 1.8556, (c.r - y) / 1.5748)) / 255.0;
}
"#;

const NV12_TO_BGRA_PS: &str = r#"
Texture2D<float> Y : register(t0);
Texture2D<float2> UV : register(t1);
SamplerState LinearClamp : register(s0);
float4 main(float4 pos : SV_Position, float2 uv : TEXCOORD0) : SV_Target {
    float y = (Y.Load(int3(pos.xy, 0)) * 255.0 - 16.0) / 219.0;
    float2 c = (UV.SampleLevel(LinearClamp, uv, 0) * 255.0 - 128.0) / 224.0;
    return float4(saturate(float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x)), 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DesktopParams {
    step: [f32; 2],
    size: [f32; 2],
    rotation: u32,
    hdr: u32,
    pad: [u32; 2],
}

/// Keeps other threads off the immediate context during a sequence of calls. Every single call is
/// protected already, but pipeline state set by one call must survive until the draw.
struct ContextGuard(Option<ID3D11Multithread>);

impl ContextGuard {
    fn new(ctx: &ID3D11DeviceContext) -> Self {
        let mt = ctx.cast::<ID3D11Multithread>().ok();
        if let Some(mt) = &mt {
            // SAFETY: Balanced by Leave in drop.
            unsafe { mt.Enter() };
        }
        Self(mt)
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        if let Some(mt) = &self.0 {
            // SAFETY: Matches Enter.
            unsafe { mt.Leave() };
        }
    }
}

/// NV12 picture in video memory.
pub struct Nv12Picture {
    mgr: D3d11DeviceManager,
    texture: ID3D11Texture2D,
    planes: [ID3D11ShaderResourceView; 2],
    targets: [ID3D11RenderTargetView; 2],
    width: u32,
    height: u32,
}

impl std::fmt::Debug for Nv12Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Nv12Picture({}x{})", self.width, self.height)
    }
}

impl Nv12Picture {
    /// Fails when the GPU cannot draw into or sample from NV12. Sizes must be even.
    pub fn new(mgr: &D3d11DeviceManager, width: u32, height: u32) -> Result<Self, GpuError> {
        let device = mgr.device();
        let texture = mgr.create_default_texture(width, height, DXGI_FORMAT_NV12, false, true)?;
        let plane = |format: DXGI_FORMAT| {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                },
            };
            let mut view = None;
            // SAFETY: The format selects one plane of the live NV12 texture.
            unsafe { device.CreateShaderResourceView(&texture, Some(&desc), Some(&mut view))? };
            view.ok_or(GpuError::DeviceLost)
        };
        let target = |format: DXGI_FORMAT| {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
            };
            let mut view = None;
            // SAFETY: As above.
            unsafe { device.CreateRenderTargetView(&texture, Some(&desc), Some(&mut view))? };
            view.ok_or(GpuError::DeviceLost)
        };
        Ok(Self {
            planes: [plane(DXGI_FORMAT_R8_UNORM)?, plane(DXGI_FORMAT_R8G8_UNORM)?],
            targets: [target(DXGI_FORMAT_R8_UNORM)?, target(DXGI_FORMAT_R8G8_UNORM)?],
            mgr: mgr.clone(),
            texture,
            width,
            height,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The GPU holding this picture.
    pub fn gpu(&self) -> &D3d11DeviceManager {
        &self.mgr
    }

    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Whether `mgr` can use this picture. Textures cannot be used on another device.
    pub fn is_on(&self, mgr: &D3d11DeviceManager) -> bool {
        self.mgr.device() == mgr.device()
    }

    /// Copy the top left part of a larger NV12 texture on the same device, such as a decoder's.
    pub fn copy_from(&self, src: &ID3D11Texture2D, subresource: u32) {
        let area = D3D11_BOX { left: 0, top: 0, front: 0, right: self.width, bottom: self.height, back: 1 };
        // SAFETY: Both textures are live. D3D ignores a copy that does not fit.
        unsafe {
            self.mgr.context().CopySubresourceRegion(&self.texture, 0, 0, 0, 0, src, subresource, Some(&area));
        }
    }

    /// Bring the picture into main memory, for codecs that run there. `f` gets the luma rows
    /// followed by the chroma rows, and the bytes per row.
    pub fn read_back<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> Result<R, GpuError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut staging = None;
        // SAFETY: The staging texture has the same size and format. Mapped NV12 is `RowPitch` bytes
        // for each of `height * 3 / 2` rows until Unmap.
        unsafe {
            self.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            self.mgr.device().CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.ok_or(GpuError::DeviceLost)?;
            self.mgr.context().CopyResource(&staging, &self.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.mgr.context().Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let pitch = map.RowPitch as usize;
            let data = std::slice::from_raw_parts(map.pData.cast::<u8>(), pitch * self.height as usize * 3 / 2);
            let result = f(data, pitch);
            self.mgr.context().Unmap(&staging, 0);
            Ok(result)
        }
    }
}

/// Reuses pictures once nobody holds them any more.
#[derive(Default)]
pub struct Nv12Pool {
    pictures: Vec<Arc<Nv12Picture>>,
}

impl Nv12Pool {
    const KEEP: usize = 8;

    pub fn take(&mut self, mgr: &D3d11DeviceManager, width: u32, height: u32) -> Result<Arc<Nv12Picture>, GpuError> {
        self.pictures.retain(|p| p.width == width && p.height == height && p.is_on(mgr));
        if let Some(p) = self.pictures.iter().find(|p| Arc::strong_count(p) == 1) {
            return Ok(Arc::clone(p));
        }
        let fresh = Arc::new(Nv12Picture::new(mgr, width, height)?);
        if self.pictures.len() < Self::KEEP {
            self.pictures.push(Arc::clone(&fresh));
        }
        Ok(fresh)
    }
}

/// Runs the conversion shaders on one device.
pub struct VideoConverter {
    mgr: D3d11DeviceManager,
    vs: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    to_bgra: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    params: ID3D11Buffer,
}

impl VideoConverter {
    pub fn new(mgr: D3d11DeviceManager) -> Result<Self, GpuError> {
        let device = mgr.device();
        let (vs, _) = create_vertex_shader(device, HLSL_PRESENT_VS)?;
        // The compiler is always asked for `main`.
        let desktop = |entry: &str| create_pixel_shader(device, &DESKTOP_HLSL.replace(&format!("{entry}("), "main("));
        let (luma, chroma) = (desktop("luma")?, desktop("chroma")?);
        let to_bgra = create_pixel_shader(device, NV12_TO_BGRA_PS)?;
        let (mut sampler, mut raster, mut params) = (None, None, None);
        // SAFETY: Fully initialised descriptors and valid out pointers.
        unsafe {
            let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: clamp,
                AddressV: clamp,
                AddressW: clamp,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            device.CreateSamplerState(&desc, Some(&mut sampler))?;
            let desc =
                D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, ..Default::default() };
            device.CreateRasterizerState(&desc, Some(&mut raster))?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<DesktopParams>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&desc, None, Some(&mut params))?;
        }
        Ok(Self {
            vs,
            luma,
            chroma,
            to_bgra,
            sampler: sampler.ok_or(GpuError::DeviceLost)?,
            raster: raster.ok_or(GpuError::DeviceLost)?,
            params: params.ok_or(GpuError::DeviceLost)?,
            mgr,
        })
    }

    /// Scale and convert a captured desktop into `out`. `rotation` is the `DXGI_MODE_ROTATION` of
    /// the output: Windows delivers the desktop as the panel scans it, not as the user sees it.
    /// Half-float sources are tone mapped.
    pub fn desktop_to_nv12(&self, src: &ID3D11Texture2D, rotation: u32, out: &Nv12Picture) -> Result<(), GpuError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut view = None;
        // SAFETY: `src` is a live texture on this device.
        unsafe {
            src.GetDesc(&mut desc);
            self.mgr.device().CreateShaderResourceView(src, None, Some(&mut view))?;
        }
        let (w, h) = upright_size(desc.Width, desc.Height, rotation);
        let params = DesktopParams {
            step: [w as f32 / out.width as f32, h as f32 / out.height as f32],
            size: [w as f32, h as f32],
            rotation,
            hdr: u32::from(desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT),
            pad: [0; 2],
        };
        let ctx = self.mgr.context();
        let _guard = ContextGuard::new(ctx);
        // SAFETY: The source data matches the buffer size.
        unsafe {
            ctx.UpdateSubresource(&self.params, 0, None, (&raw const params).cast(), 0, 0);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
        }
        let source = [view, None];
        self.draw(&self.luma, &source, &out.targets[0], out.width, out.height);
        self.draw(&self.chroma, &source, &out.targets[1], out.width / 2, out.height / 2);
        Ok(())
    }

    /// Convert `src` into a BGRA render target of the same size.
    pub fn nv12_to_bgra(&self, src: &Nv12Picture, target: &ID3D11RenderTargetView) {
        let _guard = ContextGuard::new(self.mgr.context());
        let planes = src.planes.clone().map(Some);
        self.draw(&self.to_bgra, &planes, target, src.width, src.height);
    }

    fn draw(
        &self,
        shader: &ID3D11PixelShader,
        sources: &[Option<ID3D11ShaderResourceView>; 2],
        target: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
    ) {
        let ctx = self.mgr.context();
        let viewport = D3D11_VIEWPORT { Width: width as f32, Height: height as f32, MaxDepth: 1.0, ..Default::default() };
        // SAFETY: Live objects of one device. Sources and target are unbound again, because a
        // texture still bound for writing cannot be read afterwards.
        unsafe {
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetDepthStencilState(None, 0);
            ctx.RSSetState(&self.raster);
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(shader, None);
            ctx.PSSetShaderResources(0, Some(sources));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None, None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }
}

/// Size as the user sees it, for a `DXGI_MODE_ROTATION` (2 and 4 are quarter turns).
pub fn upright_size(width: u32, height: u32, rotation: u32) -> (u32, u32) {
    if matches!(rotation, 2 | 4) {
        (height, width)
    } else {
        (width, height)
    }
}

impl D3d11DeviceManager {
    /// Create a BGRA8 texture holding `pixels`.
    pub fn upload_bgra(&self, width: u32, height: u32, pixels: &[u8]) -> Result<ID3D11Texture2D, GpuError> {
        if pixels.len() < width as usize * height as usize * 4 {
            return Err(GpuError::DeviceLost);
        }
        let tex = self.create_default_texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, false, false)?;
        // SAFETY: `pixels` holds `height` rows of `width * 4` bytes, checked above.
        unsafe { self.context().UpdateSubresource(&tex, 0, None, pixels.as_ptr().cast(), width * 4, 0) };
        Ok(tex)
    }
    /// Wait until the GPU has finished everything submitted so far. For measurements.
    pub fn finish(&self) {
        let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        let mut query = None;
        // SAFETY: Event queries return a BOOL. GetData reports S_FALSE, which is not an error, until done.
        unsafe {
            if self.device().CreateQuery(&desc, Some(&mut query)).is_err() {
                return;
            }
            let Some(query) = query else { return };
            self.context().End(&query);
            self.context().Flush();
            let mut done = 0i32;
            while done == 0 {
                let size = std::mem::size_of::<i32>() as u32;
                if self.context().GetData(&query, Some((&raw mut done).cast()), size, 0).is_err() {
                    return;
                }
                std::hint::spin_loop();
            }
        }
    }
}
