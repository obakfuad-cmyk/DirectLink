//! Draws the remote picture and egui with Metal.
//!
//! Pictures from VideoToolbox are used where they are in video memory, without a copy. Colours are
//! handled as sRGB values throughout, as in the Windows renderer.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use directlink_app::platform::GpuPicture;
use directlink_app::session::{DecodedFrame, Pixels};
use egui::epaint::{Primitive, Vertex};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
};
use objc2_foundation::NSString;
use objc2_metal::*;

type Object<T> = Retained<ProtocolObject<T>>;
pub type Texture = ProtocolObject<dyn MTLTexture>;

const PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
/// Pictures the GPU may still be reading, at most one for each image on its way to the screen.
const IN_FLIGHT: usize = 4;

const SHADERS: &str = r#"
#include <metal_stdlib>
using namespace metal;

constexpr sampler Linear(filter::linear, address::clamp_to_edge);

struct Corner { float4 position [[position]]; float2 uv; float4 color; };
struct UiVertex { packed_float2 position; packed_float2 uv; packed_uchar4 color; };

vertex Corner ui_vertex(uint id [[vertex_id]], const device UiVertex* vertices [[buffer(0)]],
                        constant float2& screen [[buffer(1)]]) {
    UiVertex v = vertices[id];
    Corner o;
    o.position = float4(2.0 * v.position.x / screen.x - 1.0, 1.0 - 2.0 * v.position.y / screen.y, 0.0, 1.0);
    o.uv = v.uv;
    o.color = float4(uchar4(v.color)) / 255.0;
    return o;
}

fragment float4 ui_fragment(Corner i [[stage_in]], texture2d<float> image [[texture(0)]]) {
    float4 c = i.color * image.sample(Linear, i.uv);
    // Noise below one colour step hides the bands in faint gradients.
    float noise = fract(52.9829189 * fract(dot(i.position.xy, float2(0.06711056, 0.00583715)))) - 0.5;
    return float4(c.rgb + (c.a > 0.0 ? noise / 255.0 : 0.0), c.a);
}

struct VideoParams { float2 used; float2 texel; float sharpness; uint nv12; };

vertex Corner video_vertex(uint id [[vertex_id]]) {
    float2 p = float2(id == 2 ? 3.0 : -1.0, id == 1 ? 3.0 : -1.0);
    Corner o;
    o.position = float4(p, 0.0, 1.0);
    o.uv = float2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    o.color = float4(1.0);
    return o;
}

struct Source {
    texture2d<float> a;
    texture2d<float> b;
    constant VideoParams& p;

    float3 at(float2 uv) const {
        // Padding beyond the picture must not bleed in.
        uv = clamp(uv, p.texel * 0.5, 1.0 - p.texel * 0.5) * p.used;
        if (!p.nv12) return a.sample(Linear, uv, level(0)).rgb;
        // BT.709, limited range.
        float y = (a.sample(Linear, uv, level(0)).r * 255.0 - 16.0) / 219.0;
        float2 c = (b.sample(Linear, uv, level(0)).rg * 255.0 - 128.0) / 224.0;
        return saturate(float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x));
    }
};

fragment float4 video_fragment(Corner i [[stage_in]], texture2d<float> a [[texture(0)]],
                               texture2d<float> b [[texture(1)]], constant VideoParams& p [[buffer(0)]]) {
    Source src = { a, b, p };
    float3 c = src.at(i.uv);
    if (p.sharpness <= 0.0) return float4(c, 1.0);
    // Contrast adaptive sharpening, as on Windows.
    float3 n = src.at(i.uv + float2(0.0, -p.texel.y));
    float3 s = src.at(i.uv + float2(0.0, p.texel.y));
    float3 e = src.at(i.uv + float2(p.texel.x, 0.0));
    float3 w = src.at(i.uv + float2(-p.texel.x, 0.0));
    float3 low = min(c, min(min(n, s), min(e, w)));
    float3 high = max(c, max(max(n, s), max(e, w)));
    float3 amount = saturate(min(low, 1.0 - high) / max(high, 0.0001));
    float3 weight = -sqrt(amount) * mix(0.125, 0.2, saturate(p.sharpness));
    return float4(saturate((c + weight * (n + s + e + w)) / (1.0 + 4.0 * weight)), 1.0);
}
"#;

#[repr(C)]
struct VideoParams {
    used: [f32; 2],
    texel: [f32; 2],
    sharpness: f32,
    nv12: u32,
}

/// The remote picture as textures.
struct Picture {
    seq: u64,
    size: (u32, u32),
    used: [f32; 2],
    planes: [Object<dyn MTLTexture>; 2],
    nv12: bool,
    /// Keeps a VideoToolbox picture from being reused while it is drawn.
    _source: Option<([CFRetained<CVMetalTexture>; 2], Arc<GpuPicture>)>,
}

pub struct Renderer {
    device: Object<dyn MTLDevice>,
    queue: Object<dyn MTLCommandQueue>,
    ui_pipeline: Object<dyn MTLRenderPipelineState>,
    video_pipeline: Object<dyn MTLRenderPipelineState>,
    cache: CFRetained<CVMetalTextureCache>,
    textures: HashMap<egui::TextureId, Object<dyn MTLTexture>>,
    /// Newest last.
    pictures: VecDeque<Picture>,
}

/// One frame to draw.
pub struct Scene<'a> {
    pub clear: [f32; 4],
    pub picture: Option<&'a DecodedFrame>,
    pub primitives: &'a [egui::ClippedPrimitive],
    pub textures: &'a egui::TexturesDelta,
    pub scale: f32,
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("This Mac has no graphics device that Metal can use.")?;
        let queue = device.newCommandQueue().ok_or("The graphics device did not respond.")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(|e| e.localizedDescription().to_string())?;
        let pipeline = |vertex: &str, fragment: &str, blend: bool| {
            let function = |name: &str| library.newFunctionWithName(&NSString::from_str(name));
            let d = MTLRenderPipelineDescriptor::new();
            d.setVertexFunction(function(vertex).as_deref());
            d.setFragmentFunction(function(fragment).as_deref());
            // SAFETY: Index 0 always exists.
            let target = unsafe { d.colorAttachments().objectAtIndexedSubscript(0) };
            target.setPixelFormat(PIXEL_FORMAT);
            if blend {
                // Colours come premultiplied.
                target.setBlendingEnabled(true);
                target.setSourceRGBBlendFactor(MTLBlendFactor::One);
                target.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                target.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                target.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            }
            device.newRenderPipelineStateWithDescriptor_error(&d).map_err(|e| e.localizedDescription().to_string())
        };
        let ui_pipeline = pipeline("ui_vertex", "ui_fragment", true)?;
        let video_pipeline = pipeline("video_vertex", "video_fragment", false)?;
        let mut cache = std::ptr::null_mut();
        // SAFETY: On success, the cache is ours to release.
        let cache = unsafe {
            let status = CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache));
            NonNull::new(cache).filter(|_| status == 0).map(|c| CFRetained::from_raw(c))
        }
        .ok_or("The graphics device cannot show video.")?;
        Ok(Self { device, queue, ui_pipeline, video_pipeline, cache, textures: HashMap::new(), pictures: VecDeque::new() })
    }

    pub fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    /// Record the drawing of `scene`. The caller shows the target and commits.
    pub fn draw(&mut self, target: &Texture, scene: &Scene) -> Option<Object<dyn MTLCommandBuffer>> {
        self.update_textures(scene.textures);
        match scene.picture {
            Some(f) if self.pictures.back().is_none_or(|p| p.seq != f.seq) => {
                if let Some(p) = self.import(f) {
                    self.pictures.push_back(p);
                    while self.pictures.len() > IN_FLIGHT {
                        self.pictures.pop_front();
                    }
                }
            }
            Some(_) => {}
            None => self.pictures.clear(), // command buffers keep the textures they use
        }

        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: Index 0 always exists.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::Store);
        let [red, green, blue, alpha] = scene.clear.map(f64::from);
        attachment.setClearColor(MTLClearColor { red, green, blue, alpha });
        let commands = self.queue.commandBuffer()?;
        let encoder = commands.renderCommandEncoderWithDescriptor(&pass)?;
        let size = (target.width() as u32, target.height() as u32);
        if let (Some(_), Some(picture)) = (scene.picture, self.pictures.back()) {
            self.draw_picture(&encoder, size, picture);
        }
        self.draw_ui(&encoder, size, scene);
        encoder.endEncoding();
        Some(commands)
    }

    fn draw_picture(&self, encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>, size: (u32, u32), picture: &Picture) {
        let (x, y, w, h) = fit(size, picture.size);
        // Sharpen only when the picture is scaled. At 1:1 it would distort text.
        let sharpness = if (w - picture.size.0 as f32).abs() < 1.5 { 0.0 } else { 0.2 };
        let params = VideoParams {
            used: picture.used,
            texel: [1.0 / picture.size.0 as f32, 1.0 / picture.size.1 as f32],
            sharpness,
            nv12: u32::from(picture.nv12),
        };
        encoder.setViewport(MTLViewport {
            originX: f64::from(x),
            originY: f64::from(y),
            width: f64::from(w),
            height: f64::from(h),
            znear: 0.0,
            zfar: 1.0,
        });
        encoder.setRenderPipelineState(&self.video_pipeline);
        // SAFETY: `params` has the layout the shader expects, and both textures exist. The three
        // corners are made from their numbers.
        unsafe {
            encoder.setFragmentBytes_length_atIndex(NonNull::from(&params).cast(), size_of_val(&params), 0);
            encoder.setFragmentTexture_atIndex(Some(&picture.planes[0]), 0);
            encoder.setFragmentTexture_atIndex(Some(&picture.planes[1]), 1);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
    }

    fn draw_ui(&self, encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>, (w, h): (u32, u32), scene: &Scene) {
        let meshes = || {
            scene.primitives.iter().filter_map(|p| match &p.primitive {
                Primitive::Mesh(m) if !m.indices.is_empty() => Some((p.clip_rect, m)),
                _ => None,
            })
        };
        let vertices: Vec<Vertex> = meshes().flat_map(|(_, m)| m.vertices.iter().copied()).collect();
        let indices: Vec<u32> = meshes().flat_map(|(_, m)| m.indices.iter().copied()).collect();
        let (Some(vertex_buffer), Some(index_buffer)) = (self.buffer(&vertices), self.buffer(&indices)) else {
            return;
        };
        let screen = [w as f32 / scene.scale, h as f32 / scene.scale];
        encoder.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(w),
            height: f64::from(h),
            znear: 0.0,
            zfar: 1.0,
        });
        encoder.setRenderPipelineState(&self.ui_pipeline);
        // SAFETY: `screen` is the shader's float2.
        unsafe {
            encoder.setVertexBytes_length_atIndex(NonNull::from(&screen).cast(), size_of_val(&screen), 1);
        }
        let (mut first_vertex, mut first_index) = (0, 0);
        for (clip, mesh) in meshes() {
            let x = |v: f32| (v * scene.scale).round().clamp(0.0, w as f32) as usize;
            let y = |v: f32| (v * scene.scale).round().clamp(0.0, h as f32) as usize;
            let (left, top, right, bottom) = (x(clip.min.x), y(clip.min.y), x(clip.max.x), y(clip.max.y));
            if let Some(texture) = self.textures.get(&mesh.texture_id).filter(|_| right > left && bottom > top) {
                encoder.setScissorRect(MTLScissorRect { x: left, y: top, width: right - left, height: bottom - top });
                // SAFETY: The offsets and counts stay within the buffers built above, and egui's
                // indices within their mesh.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&vertex_buffer), first_vertex * size_of::<Vertex>(), 0);
                    encoder.setFragmentTexture_atIndex(Some(texture), 0);
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                        MTLPrimitiveType::Triangle,
                        mesh.indices.len(),
                        MTLIndexType::UInt32,
                        &index_buffer,
                        first_index * size_of::<u32>(),
                    );
                }
            }
            first_vertex += mesh.vertices.len();
            first_index += mesh.indices.len();
        }
    }

    fn buffer<T: Copy>(&self, data: &[T]) -> Option<Object<dyn MTLBuffer>> {
        if data.is_empty() {
            return None;
        }
        let bytes = NonNull::from(data).cast::<c_void>();
        // SAFETY: Metal copies exactly the bytes of `data`.
        unsafe {
            self.device.newBufferWithBytes_length_options(bytes, size_of_val(data), MTLResourceOptions::StorageModeShared)
        }
    }

    fn new_texture(&self, format: MTLPixelFormat, w: usize, h: usize) -> Option<Object<dyn MTLTexture>> {
        // SAFETY: A plain 2D texture.
        let d = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w.max(1), h.max(1), false)
        };
        d.setStorageMode(MTLStorageMode::Shared);
        d.setUsage(MTLTextureUsage::ShaderRead);
        self.device.newTextureWithDescriptor(&d)
    }

    fn import(&self, frame: &DecodedFrame) -> Option<Picture> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        match &frame.pixels {
            Pixels::Gpu(source) => {
                let buffer = source.buffer();
                let (full_w, full_h) = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
                let plane = |n: usize, format, w, h| {
                    let mut out = std::ptr::null_mut();
                    // SAFETY: The decoder makes NV12 buffers: one byte per pixel in the first plane
                    // and two per four pixels in the second. On success, the result is ours.
                    unsafe {
                        let status = CVMetalTextureCache::create_texture_from_image(
                            None, &self.cache, buffer, None, format, w, h, n, NonNull::from(&mut out),
                        );
                        NonNull::new(out).filter(|_| status == 0).map(|t| CFRetained::from_raw(t))
                    }
                };
                let luma = plane(0, MTLPixelFormat::R8Unorm, full_w, full_h)?;
                let chroma = plane(1, MTLPixelFormat::RG8Unorm, full_w.div_ceil(2), full_h.div_ceil(2))?;
                Some(Picture {
                    seq: frame.seq,
                    size: (frame.width, frame.height),
                    used: [w as f32 / full_w as f32, h as f32 / full_h as f32],
                    planes: [CVMetalTextureGetTexture(&luma)?, CVMetalTextureGetTexture(&chroma)?],
                    nv12: true,
                    _source: Some(([luma, chroma], Arc::clone(source))),
                })
            }
            Pixels::Bgra(pixels) => {
                if pixels.len() < w * h * 4 || w == 0 || h == 0 {
                    return None;
                }
                let texture = self.new_texture(MTLPixelFormat::BGRA8Unorm, w, h)?;
                write_pixels(&texture, [0, 0], [w, h], pixels);
                Some(Picture {
                    seq: frame.seq,
                    size: (frame.width, frame.height),
                    used: [1.0, 1.0],
                    planes: [texture.clone(), texture],
                    nv12: false,
                    _source: None,
                })
            }
        }
    }

    fn update_textures(&mut self, delta: &egui::TexturesDelta) {
        for (id, image) in &delta.set {
            let size = image.image.size();
            let pixels: Vec<egui::Color32> = match &image.image {
                egui::ImageData::Color(c) => c.pixels.clone(),
                egui::ImageData::Font(f) => f.srgba_pixels(None).collect(),
            };
            let bytes: Vec<u8> = pixels.iter().flat_map(|c| c.to_array()).collect();
            match (image.pos, self.textures.get(id)) {
                // Only parts that nothing uses yet are added to a font's texture.
                (Some(at), Some(texture)) => write_pixels(texture, at, size, &bytes),
                _ => {
                    if let Some(t) = self.new_texture(MTLPixelFormat::RGBA8Unorm, size[0], size[1]) {
                        write_pixels(&t, [0, 0], size, &bytes);
                        self.textures.insert(*id, t);
                    }
                }
            }
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Draw into memory and return the BGRA pixels. For tests.
    pub fn draw_to_memory(&mut self, w: u32, h: u32, scene: &Scene) -> Option<Vec<u8>> {
        let (w, h) = (w as usize, h as usize);
        // SAFETY: A plain 2D texture.
        let d = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(PIXEL_FORMAT, w, h, false)
        };
        d.setStorageMode(MTLStorageMode::Shared);
        d.setUsage(MTLTextureUsage::RenderTarget);
        let target = self.device.newTextureWithDescriptor(&d)?;
        let commands = self.draw(&target, scene)?;
        commands.commit();
        commands.waitUntilCompleted();
        let mut out = vec![0u8; w * h * 4];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize { width: w, height: h, depth: 1 },
        };
        // SAFETY: `out` has room for the whole texture, and the GPU is done with it.
        unsafe {
            target.getBytes_bytesPerRow_fromRegion_mipmapLevel(NonNull::new(out.as_mut_ptr())?.cast(), w * 4, region, 0);
        }
        Some(out)
    }
}

fn write_pixels(texture: &Texture, at: [usize; 2], size: [usize; 2], bytes: &[u8]) {
    let fits = at[0] + size[0] <= texture.width() && at[1] + size[1] <= texture.height();
    if !fits || size.contains(&0) || bytes.len() < size[0] * size[1] * 4 {
        return;
    }
    let region = MTLRegion {
        origin: MTLOrigin { x: at[0], y: at[1], z: 0 },
        size: MTLSize { width: size[0], height: size[1], depth: 1 },
    };
    // SAFETY: The region is inside the texture, and `bytes` covers it with 4 bytes per pixel.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, NonNull::from(bytes).cast(), size[0] * 4);
    }
}

/// Where a picture goes on a window, centered and in proportion: x, y, width, height. In whole
/// pixels, so that a picture of the same size is shown exactly.
pub fn fit((window_w, window_h): (u32, u32), (w, h): (u32, u32)) -> (f32, f32, f32, f32) {
    let (ww, wh, w, h) = (window_w as f32, window_h as f32, w.max(1) as f32, h.max(1) as f32);
    let k = (ww / w).min(wh / h);
    let (sw, sh) = ((w * k).round().max(1.0), (h * k).round().max(1.0));
    (((ww - sw) / 2.0).floor().max(0.0), ((wh - sh) / 2.0).floor().max(0.0), sw, sh)
}
