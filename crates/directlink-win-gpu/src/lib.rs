//! DirectLink Windows D3D11 device manager, HLSL CS 5.0 preprocessor (BT.709 NV12,
//! HDR ACES tone-mapping, YUV444), Flip-Model CAS swapchain presenter, and cursor shape cache.

pub mod device;
pub mod error;
pub mod preprocessor;
pub mod presenter;
pub mod shaders;
pub mod video;

pub use device::{D3d11DeviceManager, TextureRingPool};
pub use error::GpuError;
pub use preprocessor::D3d11GpuPreprocessor;
pub use presenter::{
    compute_aspect_viewport, draw_frame_cas_with_reset, FlipModelPresenter, HardwareCursorCache,
};
pub use shaders::{
    compile_hlsl, create_compute_shader, create_pixel_shader, create_vertex_shader,
    HLSL_BGRA_TO_NV12_CS, HLSL_BGRA_TO_YUV444_CS, HLSL_CAS_PRESENT_PS, HLSL_HDR_ACES_TO_NV12_CS,
    HLSL_PRESENT_VS,
};
pub use video::{upright_size, Nv12Picture, Nv12Pool, VideoConverter};

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_BIND_SHADER_RESOURCE,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8_UNORM,
        DXGI_SAMPLE_DESC,
    };

    #[test]
    fn cas_presenter_resets_egui_scissor_and_renders_full_frame() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BUFFER_DESC,
            D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
            D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC,
            D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC,
        };

        let mgr = D3d11DeviceManager::new(true).expect("D3D11 device");
        let (w, h) = (64u32, 36u32);
        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut rt_tex = None;
        let mut rtv = None;
        // Solid bright cyan (B=255, G=220, R=20, A=255)
        let mut src_px: Vec<u8> = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            src_px.extend_from_slice(&[255u8, 220, 20, 255]);
        }
        let src_desc = D3D11_TEXTURE2D_DESC {
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..rt_desc
        };
        let src_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: src_px.as_ptr().cast(),
            SysMemPitch: w * 4,
            ..Default::default()
        };
        let mut src_tex = None;
        let mut staging = None;
        let st_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };
        unsafe {
            mgr.device()
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
                .expect("rt tex");
            let rt_tex_ref = rt_tex.as_ref().unwrap();
            mgr.device()
                .CreateRenderTargetView(rt_tex_ref, None, Some(&mut rtv))
                .expect("rtv");
            mgr.device()
                .CreateTexture2D(&src_desc, Some(&src_init), Some(&mut src_tex))
                .expect("src tex");
            mgr.device()
                .CreateTexture2D(&st_desc, None, Some(&mut staging))
                .expect("staging");
        }
        let rt_tex = rt_tex.unwrap();
        let rtv = rtv.unwrap();
        let src_tex = src_tex.unwrap();
        let staging = staging.unwrap();

        let (vs, _) = create_vertex_shader(mgr.device(), HLSL_PRESENT_VS).expect("vs");
        let ps = create_pixel_shader(mgr.device(), HLSL_CAS_PRESENT_PS).expect("ps");
        let mut sampler = None;
        let mut bad_scissor_rs = None;
        let mut good_rs = None;
        let mut cbuffer = None;
        unsafe {
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            mgr.device().CreateSamplerState(&sd, Some(&mut sampler)).expect("sampler");
            let bad_rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            mgr.device()
                .CreateRasterizerState(&bad_rd, Some(&mut bad_scissor_rs))
                .expect("bad rs");
            let good_rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: false.into(),
                DepthClipEnable: false.into(),
                ..Default::default()
            };
            mgr.device()
                .CreateRasterizerState(&good_rd, Some(&mut good_rs))
                .expect("good rs");
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            mgr.device().CreateBuffer(&cb_desc, None, Some(&mut cbuffer)).expect("cb");

            // Simulate leftover egui scissor rect (1x1 at top-left)!
            mgr.context().RSSetState(bad_scissor_rs.as_ref().unwrap());
            mgr.context().RSSetScissorRects(Some(&[RECT {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            }]));
        }

        let rect = draw_frame_cas_with_reset(
            mgr.device(),
            mgr.context(),
            &rtv,
            w,
            h,
            &src_tex,
            &vs,
            &ps,
            sampler.as_ref().unwrap(),
            good_rs.as_ref().unwrap(),
            cbuffer.as_ref().unwrap(),
            0.5,
        )
        .expect("draw_frame_cas_with_reset");
        assert!((rect.2 - w as f32).abs() < 1.0 && (rect.3 - h as f32).abs() < 1.0);

        unsafe {
            mgr.context().CopyResource(&staging, &rt_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            mgr.context()
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map");
            let row = std::slice::from_raw_parts(
                mapped.pData.cast::<u8>().add((h as usize / 2) * mapped.RowPitch as usize),
                (w * 4) as usize,
            );
            let cx = (w as usize / 2) * 4;
            let (b, g, r, a) = (row[cx], row[cx + 1], row[cx + 2], row[cx + 3]);
            let (b0, g0, r0, a0) = (row[0], row[1], row[2], row[3]);
            mgr.context().Unmap(&staging, 0);
            assert!(
                b > 200 && g > 180 && r < 60,
                "expected cyan video pixel at center after egui scissor reset, got center BGRA=({b},{g},{r},{a}) corner BGRA=({b0},{g0},{r0},{a0}) pitch={}",
                mapped.RowPitch
            );
        }
    }

    #[test]
    fn compile_all_hlsl_shaders_and_verify_bgra_to_nv12_and_hdr_aces_on_d3d11() {
        let mgr = D3d11DeviceManager::new(true).expect("create D3D11 device (HW or WARP)");

        // Compile all 5 production HLSL shaders.
        assert!(create_vertex_shader(mgr.device(), HLSL_PRESENT_VS).is_ok());
        assert!(create_pixel_shader(mgr.device(), HLSL_CAS_PRESENT_PS).is_ok());
        assert!(create_compute_shader(mgr.device(), HLSL_BGRA_TO_YUV444_CS).is_ok());

        let (w, h) = (16u32, 16u32);
        let mut pre = D3d11GpuPreprocessor::new(mgr.clone(), w, h, 2).expect("preprocessor");

        // Create a solid white BGRA8 input texture -> BT.709 Y plane must be ~255.
        let white_bgra = vec![255u8; (w * h * 4) as usize];
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: white_bgra.as_ptr().cast(),
            SysMemPitch: w * 4,
            ..Default::default()
        };
        let mut src_tex = None;
        unsafe {
            mgr.device()
                .CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex))
                .expect("create src tex");
        }
        let src_tex = src_tex.expect("src_tex");

        let slot = pre.dispatch_to_nv12(&src_tex, false, 1.0).expect("dispatch nv12");

        // Verify YUV444 dispatch also succeeds cleanly.
        let _yuv444_slot = pre.dispatch_to_yuv444(&src_tex).expect("dispatch yuv444");

        // Test-only staging readback to verify HLSL output correctness.
        let stage_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        unsafe {
            mgr.device()
                .CreateTexture2D(&stage_desc, None, Some(&mut staging))
                .expect("staging");
        }
        let staging = staging.expect("staging");
        let y_tex = pre.out_y_texture(slot).expect("y_tex");
        unsafe {
            mgr.context().CopyResource(&staging, y_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            mgr.context()
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map");
            let first_y = *mapped.pData.cast::<u8>();
            mgr.context().Unmap(&staging, 0);
            assert!(first_y >= 250, "expected white luma ~255, got {first_y}");
        }

        // Verify HDR ACES tone-mapping compute shader on RGBA16F texture (bright HDR 4.0 -> valid SDR).
        let hdr_one_half: u16 = 0x4400; // IEEE-754 f16 representation of 4.0
        let hdr_pixels: Vec<u16> = vec![hdr_one_half; (w * h * 4) as usize];
        let hdr_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            ..src_desc
        };
        let hdr_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: hdr_pixels.as_ptr().cast(),
            SysMemPitch: w * 8,
            ..Default::default()
        };
        let mut hdr_tex = None;
        unsafe {
            mgr.device()
                .CreateTexture2D(&hdr_desc, Some(&hdr_init), Some(&mut hdr_tex))
                .expect("hdr tex");
        }
        let hdr_slot = pre
            .dispatch_to_nv12(&hdr_tex.expect("hdr_tex"), true, 1.0)
            .expect("hdr aces dispatch");
        unsafe {
            mgr.context()
                .CopyResource(&staging, pre.out_y_texture(hdr_slot).expect("hdr y"));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            mgr.context()
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map hdr");
            let hdr_y = *mapped.pData.cast::<u8>();
            mgr.context().Unmap(&staging, 0);
            assert!(hdr_y > 200, "expected tone-mapped bright HDR luma > 200, got {hdr_y}");
        }
    }

    #[test]
    fn hardware_cursor_cache_deduplicates_by_blake3() {
        let pixels = vec![0xFFu8; 4 * 4 * 4];
        let hash = HardwareCursorCache::shape_hash(&pixels);
        let mut cache = HardwareCursorCache::new();
        let h1 = cache.insert_bgra(hash, 4, 4, 0, 0, &pixels).expect("insert cursor");
        let h2 = cache.insert_bgra(hash, 4, 4, 0, 0, &pixels).expect("cached cursor");
        assert_eq!(h1, h2);
        assert_eq!(cache.len(), 1);
    }
}
