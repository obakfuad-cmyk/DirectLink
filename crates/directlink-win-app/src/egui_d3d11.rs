//! Complete zero-overhead native Direct3D 11 renderer for `egui 0.29`.
//!
//! Renders `egui` directly onto DirectLink's `FlipModelPresenter` swapchain backbuffer
//! (zero OpenGL, zero WebView/browser RAM overhead) with premultiplied alpha blending,
//! scissor clipping, dynamic vertex/index buffers, and incremental font atlas patching.

use std::collections::HashMap;

use directlink_win_gpu::{create_pixel_shader, create_vertex_shader, GpuError};
use windows::core::PCSTR;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_INDEX_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};

pub const HLSL_EGUI_VS: &str = r#"
cbuffer ScreenSize : register(b0) {
    float2 ScreenDim;
    float2 Pad;
};
struct VSIn {
    float2 pos : POSITION;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};
VSOut main(VSIn i) {
    VSOut o;
    o.pos = float4(2.0 * i.pos.x / ScreenDim.x - 1.0, 1.0 - 2.0 * i.pos.y / ScreenDim.y, 0.0, 1.0);
    o.uv = i.uv;
    // egui emits sRGB-premultiplied RGBA8; keep linear blending consistent.
    o.col = i.col;
    return o;
}
"#;

pub const HLSL_EGUI_PS: &str = r#"
Texture2D<float4> FontTex : register(t0);
SamplerState FontSamp : register(s0);
struct PSIn {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
    float4 col : COLOR0;
};
float4 main(PSIn i) : SV_Target {
    float4 c = i.col * FontTex.Sample(FontSamp, i.uv);
    // Noise below one colour step hides the bands in faint gradients.
    float noise = frac(52.9829189 * frac(dot(i.pos.xy, float2(0.06711056, 0.00583715)))) - 0.5;
    return float4(c.rgb + noise / 255.0 * (c.a > 0.0), c.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct ScreenConstants {
    width: f32,
    height: f32,
    pad0: f32,
    pad1: f32,
}

struct GpuTexture {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rgba_cpu: Vec<u8>,
    width: u32,
    height: u32,
}

/// Complete native Direct3D 11 renderer for `egui::ClippedPrimitive` meshes & textures.
pub struct EguiD3d11Renderer {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    blend_state: ID3D11BlendState,
    raster_state: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
    vb: Option<(ID3D11Buffer, usize)>,
    ib: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<egui::TextureId, GpuTexture>,
}

impl EguiD3d11Renderer {
    pub fn new(device: &ID3D11Device) -> Result<Self, GpuError> {
        let (vs, vs_blob) = create_vertex_shader(device, HLSL_EGUI_VS)?;
        let ps = create_pixel_shader(device, HLSL_EGUI_PS)?;

        // SAFETY: Bytecode blob returned directly by D3DCompile.
        let vs_bytes = unsafe {
            std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            )
        };

        let layout_desc = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(b"POSITION\0".as_ptr()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(b"TEXCOORD\0".as_ptr()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(b"COLOR\0".as_ptr()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];

        let mut input_layout = None;
        let mut blend_state = None;
        let mut raster_state = None;
        let mut sampler = None;
        let mut cbuffer = None;

        // SAFETY: All descriptors are stack-initialized and match `egui::epaint::Vertex` (20 bytes).
        unsafe {
            device.CreateInputLayout(&layout_desc, vs_bytes, Some(&mut input_layout))?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device.CreateBlendState(&blend_desc, Some(&mut blend_state))?;

            let raster_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            device.CreateRasterizerState(&raster_desc, Some(&mut raster_state))?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ScreenConstants>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))?;
        }

        Ok(Self {
            vs,
            ps,
            input_layout: input_layout.ok_or(GpuError::DeviceLost)?,
            blend_state: blend_state.ok_or(GpuError::DeviceLost)?,
            raster_state: raster_state.ok_or(GpuError::DeviceLost)?,
            sampler: sampler.ok_or(GpuError::DeviceLost)?,
            cbuffer: cbuffer.ok_or(GpuError::DeviceLost)?,
            vb: None,
            ib: None,
            textures: HashMap::new(),
        })
    }

    pub fn update_textures(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        delta: &egui::TexturesDelta,
    ) -> Result<(), GpuError> {
        for (id, image_delta) in &delta.set {
            let (tw, th, rgba) = image_data_to_rgba(&image_delta.image);
            if let Some([px, py]) = image_delta.pos {
                if let Some(existing) = self.textures.get_mut(id) {
                    for row in 0..th as usize {
                        let dst_y = py + row;
                        if dst_y >= existing.height as usize {
                            break;
                        }
                        let dst_x = px;
                        let copy_w = (tw as usize).min(existing.width as usize - dst_x);
                        let src_off = row * (tw as usize) * 4;
                        let dst_off = (dst_y * existing.width as usize + dst_x) * 4;
                        existing.rgba_cpu[dst_off..dst_off + copy_w * 4]
                            .copy_from_slice(&rgba[src_off..src_off + copy_w * 4]);
                    }
                    // SAFETY: Updating entire managed texture with coherent CPU backing store.
                    unsafe {
                        ctx.UpdateSubresource(
                            &existing.tex,
                            0,
                            None,
                            existing.rgba_cpu.as_ptr().cast(),
                            existing.width * 4,
                            0,
                        );
                    }
                    continue;
                }
            }

            let desc = D3D11_TEXTURE2D_DESC {
                Width: tw.max(1),
                Height: th.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: rgba.as_ptr().cast(),
                SysMemPitch: tw * 4,
                ..Default::default()
            };
            let mut tex = None;
            let mut srv = None;
            // SAFETY: Valid D3D11 texture descriptor and RGBA8 pixel buffer.
            unsafe {
                device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
                let t = tex.ok_or(GpuError::DeviceLost)?;
                device.CreateShaderResourceView(&t, None, Some(&mut srv))?;
                self.textures.insert(
                    *id,
                    GpuTexture {
                        tex: t,
                        srv: srv.ok_or(GpuError::DeviceLost)?,
                        rgba_cpu: rgba,
                        width: tw,
                        height: th,
                    },
                );
            }
        }

        for id in &delta.free {
            self.textures.remove(id);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        screen_w_px: u32,
        screen_h_px: u32,
        pixels_per_point: f32,
        primitives: &[egui::ClippedPrimitive],
        textures_delta: &egui::TexturesDelta,
    ) -> Result<(), GpuError> {
        self.update_textures(device, ctx, textures_delta)?;

        let ppp = pixels_per_point.max(0.5);
        let screen_pts_w = screen_w_px as f32 / ppp;
        let screen_pts_h = screen_h_px as f32 / ppp;

        let mut total_verts = 0usize;
        let mut total_indices = 0usize;
        for prim in primitives {
            if let egui::epaint::Primitive::Mesh(ref mesh) = prim.primitive {
                total_verts += mesh.vertices.len();
                total_indices += mesh.indices.len();
            }
        }
        if total_verts == 0 || total_indices == 0 {
            return Ok(());
        }

        self.ensure_buffers(device, total_verts, total_indices)?;

        let Some((ref vb, _)) = self.vb else {
            return Ok(());
        };
        let Some((ref ib, _)) = self.ib else {
            return Ok(());
        };

        let mut mapped_cb = D3D11_MAPPED_SUBRESOURCE::default();
        let mut mapped_vb = D3D11_MAPPED_SUBRESOURCE::default();
        let mut mapped_ib = D3D11_MAPPED_SUBRESOURCE::default();

        // SAFETY: Map dynamic CB, VB, IB with WRITE_DISCARD and copy tessellated egui meshes.
        unsafe {
            ctx.Map(&self.cbuffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_cb))?;
            let sc = ScreenConstants {
                width: screen_pts_w.max(1.0),
                height: screen_pts_h.max(1.0),
                pad0: 0.0,
                pad1: 0.0,
            };
            std::ptr::copy_nonoverlapping(
                (&sc as *const ScreenConstants).cast::<u8>(),
                mapped_cb.pData.cast::<u8>(),
                std::mem::size_of::<ScreenConstants>(),
            );
            ctx.Unmap(&self.cbuffer, 0);

            ctx.Map(vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_vb))?;
            ctx.Map(ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_ib))?;

            let mut v_dst = mapped_vb.pData.cast::<egui::epaint::Vertex>();
            let mut i_dst = mapped_ib.pData.cast::<u32>();

            for prim in primitives {
                if let egui::epaint::Primitive::Mesh(ref mesh) = prim.primitive {
                    std::ptr::copy_nonoverlapping(mesh.vertices.as_ptr(), v_dst, mesh.vertices.len());
                    std::ptr::copy_nonoverlapping(mesh.indices.as_ptr(), i_dst, mesh.indices.len());
                    v_dst = v_dst.add(mesh.vertices.len());
                    i_dst = i_dst.add(mesh.indices.len());
                }
            }
            ctx.Unmap(vb, 0);
            ctx.Unmap(ib, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: screen_w_px as f32,
                Height: screen_h_px as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.raster_state);
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);
            ctx.IASetInputLayout(&self.input_layout);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let stride = std::mem::size_of::<egui::epaint::Vertex>() as u32;
            let offset = 0u32;
            ctx.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
            ctx.IASetIndexBuffer(ib, DXGI_FORMAT_R32_UINT, 0);
            ctx.VSSetShader(&self.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

            let mut v_base = 0i32;
            let mut i_base = 0u32;
            for prim in primitives {
                if let egui::epaint::Primitive::Mesh(ref mesh) = prim.primitive {
                    let clip = prim.clip_rect;
                    let rect = RECT {
                        left: (clip.min.x * ppp).max(0.0) as i32,
                        top: (clip.min.y * ppp).max(0.0) as i32,
                        right: (clip.max.x * ppp).min(screen_w_px as f32) as i32,
                        bottom: (clip.max.y * ppp).min(screen_h_px as f32) as i32,
                    };
                    if rect.right > rect.left && rect.bottom > rect.top {
                        ctx.RSSetScissorRects(Some(&[rect]));
                        if let Some(tex) = self.textures.get(&mesh.texture_id) {
                            ctx.PSSetShaderResources(0, Some(&[Some(tex.srv.clone())]));
                            ctx.DrawIndexed(mesh.indices.len() as u32, i_base, v_base);
                        }
                    }
                    v_base += mesh.vertices.len() as i32;
                    i_base += mesh.indices.len() as u32;
                }
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }

    fn ensure_buffers(
        &mut self,
        device: &ID3D11Device,
        verts: usize,
        indices: usize,
    ) -> Result<(), GpuError> {
        let need_vb = self.vb.as_ref().is_none_or(|(_, cap)| *cap < verts);
        if need_vb {
            let cap = verts.next_power_of_two().max(4096);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (cap * std::mem::size_of::<egui::epaint::Vertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buf = None;
            // SAFETY: Valid dynamic vertex buffer descriptor.
            unsafe {
                device.CreateBuffer(&desc, None, Some(&mut buf))?;
            }
            self.vb = Some((buf.ok_or(GpuError::DeviceLost)?, cap));
        }

        let need_ib = self.ib.as_ref().is_none_or(|(_, cap)| *cap < indices);
        if need_ib {
            let cap = indices.next_power_of_two().max(8192);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (cap * std::mem::size_of::<u32>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buf = None;
            // SAFETY: Valid dynamic index buffer descriptor.
            unsafe {
                device.CreateBuffer(&desc, None, Some(&mut buf))?;
            }
            self.ib = Some((buf.ok_or(GpuError::DeviceLost)?, cap));
        }
        Ok(())
    }
}

fn image_data_to_rgba(image: &egui::ImageData) -> (u32, u32, Vec<u8>) {
    match image {
        egui::ImageData::Color(c) => {
            let mut out = Vec::with_capacity(c.pixels.len() * 4);
            for p in &c.pixels {
                out.extend_from_slice(&[p.r(), p.g(), p.b(), p.a()]);
            }
            (c.width() as u32, c.height() as u32, out)
        }
        egui::ImageData::Font(f) => {
            let mut out = Vec::with_capacity(f.pixels.len() * 4);
            for p in f.srgba_pixels(None) {
                out.extend_from_slice(&[p.r(), p.g(), p.b(), p.a()]);
            }
            (f.width() as u32, f.height() as u32, out)
        }
    }
}
