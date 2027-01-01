use windows::core::PCSTR;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11ComputeShader, ID3D11Device, ID3D11PixelShader, ID3D11VertexShader,
};

use crate::error::GpuError;

/// HLSL CS 5.0: BT.709 `BGRA8/RGBA8 -> NV12` (Luma Y + 2x2 subsampled interleaved UV planes).
pub const HLSL_BGRA_TO_NV12_CS: &str = r#"
Texture2D<float4> SrcTex : register(t0);
RWTexture2D<unorm float> OutY : register(u0);
RWTexture2D<unorm float2> OutUV : register(u1);

cbuffer Params : register(b0) {
    uint SrcWidth;
    uint SrcHeight;
    uint Pad0;
    uint Pad1;
};

float3 RgbToYuv709(float3 rgb) {
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float u = (rgb.b - y) * 0.5389 + 0.5;
    float v = (rgb.r - y) * 0.6350 + 0.5;
    return float3(saturate(y), saturate(u), saturate(v));
}

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    uint2 base = dtid.xy * 2;
    if (base.x >= SrcWidth || base.y >= SrcHeight) return;

    float2 uvAcc = float2(0.0, 0.0);
    [unroll]
    for (uint dy = 0; dy < 2; ++dy) {
        [unroll]
        for (uint dx = 0; dx < 2; ++dx) {
            uint2 p = uint2(min(base.x + dx, SrcWidth - 1), min(base.y + dy, SrcHeight - 1));
            float3 yuv = RgbToYuv709(SrcTex.Load(int3(p, 0)).rgb);
            OutY[p] = yuv.x;
            uvAcc += yuv.yz;
        }
    }
    OutUV[dtid.xy] = uvAcc * 0.25;
}
"#;

/// HLSL CS 5.0: `RGBA16F scRGB HDR -> NV12 SDR` using ACES Filmic Tone-Mapping + sRGB gamma.
pub const HLSL_HDR_ACES_TO_NV12_CS: &str = r#"
Texture2D<float4> SrcTex : register(t0);
RWTexture2D<unorm float> OutY : register(u0);
RWTexture2D<unorm float2> OutUV : register(u1);

cbuffer Params : register(b0) {
    uint SrcWidth;
    uint SrcHeight;
    float Exposure;
    uint Pad1;
};

float3 AcesFilm(float3 x) {
    x = max(x, 0.0) * Exposure;
    float a = 2.51;
    float b = 0.03;
    float c = 2.43;
    float d = 0.59;
    float e = 0.14;
    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
}

float3 LinearToSrgb(float3 c) {
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(max(c, 0.0), 1.0 / 2.4) - 0.055;
    return lerp(lo, hi, step(0.0031308, c));
}

float3 RgbToYuv709(float3 rgb) {
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float u = (rgb.b - y) * 0.5389 + 0.5;
    float v = (rgb.r - y) * 0.6350 + 0.5;
    return float3(saturate(y), saturate(u), saturate(v));
}

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    uint2 base = dtid.xy * 2;
    if (base.x >= SrcWidth || base.y >= SrcHeight) return;

    float2 uvAcc = float2(0.0, 0.0);
    [unroll]
    for (uint dy = 0; dy < 2; ++dy) {
        [unroll]
        for (uint dx = 0; dx < 2; ++dx) {
            uint2 p = uint2(min(base.x + dx, SrcWidth - 1), min(base.y + dy, SrcHeight - 1));
            float3 sdr = LinearToSrgb(AcesFilm(SrcTex.Load(int3(p, 0)).rgb));
            float3 yuv = RgbToYuv709(sdr);
            OutY[p] = yuv.x;
            uvAcc += yuv.yz;
        }
    }
    OutUV[dtid.xy] = uvAcc * 0.25;
}
"#;

/// HLSL CS 5.0: `BGRA8/RGBA8 -> YUV444` full-chroma Workstation Text Mode.
pub const HLSL_BGRA_TO_YUV444_CS: &str = r#"
Texture2D<float4> SrcTex : register(t0);
RWTexture2D<unorm float4> OutYuv444 : register(u0);

cbuffer Params : register(b0) {
    uint SrcWidth;
    uint SrcHeight;
    uint Pad0;
    uint Pad1;
};

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= SrcWidth || dtid.y >= SrcHeight) return;
    float3 rgb = SrcTex.Load(int3(dtid.xy, 0)).rgb;
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float u = (rgb.b - y) * 0.5389 + 0.5;
    float v = (rgb.r - y) * 0.6350 + 0.5;
    OutYuv444[dtid.xy] = float4(saturate(y), saturate(u), saturate(v), 1.0);
}
"#;

/// HLSL VS 5.0: Fullscreen triangle for zero-buffer flip-model presentation.
pub const HLSL_PRESENT_VS: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut main(uint id : SV_VertexID) {
    VSOut o;
    float2 p = float2((id == 2) ? 3.0 : -1.0, (id == 1) ? 3.0 : -1.0);
    o.pos = float4(p, 0.0, 1.0);
    o.uv = float2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return o;
}
"#;

/// HLSL PS 5.0: FidelityFX-style Contrast Adaptive Sharpening (CAS) pass.
pub const HLSL_CAS_PRESENT_PS: &str = r#"
Texture2D<float4> FrameTex : register(t0);
SamplerState LinearClamp : register(s0);

cbuffer CasParams : register(b0) {
    float2 TexelSize;
    float Sharpness;
    float Pad;
};

struct PSIn {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

float4 main(PSIn i) : SV_Target {
    float3 c = FrameTex.SampleLevel(LinearClamp, i.uv, 0).rgb;
    float3 n = FrameTex.SampleLevel(LinearClamp, i.uv + float2(0.0, -TexelSize.y), 0).rgb;
    float3 s = FrameTex.SampleLevel(LinearClamp, i.uv + float2(0.0,  TexelSize.y), 0).rgb;
    float3 e = FrameTex.SampleLevel(LinearClamp, i.uv + float2( TexelSize.x, 0.0), 0).rgb;
    float3 w = FrameTex.SampleLevel(LinearClamp, i.uv + float2(-TexelSize.x, 0.0), 0).rgb;

    float3 mn = min(c, min(min(n, s), min(e, w)));
    float3 mx = max(c, max(max(n, s), max(e, w)));
    float3 amp = saturate(min(mn, 1.0 - mx) / max(mx, 0.0001));
    float3 weight = -sqrt(amp) * lerp(0.125, 0.2, saturate(Sharpness));
    float3 sharpened = (c + weight * (n + s + e + w)) / (1.0 + 4.0 * weight);
    return float4(saturate(sharpened), 1.0);
}
"#;

/// Compile HLSL source into a D3D11 bytecode blob.
pub fn compile_hlsl(source: &str, entry_point: &str, target: &str) -> Result<ID3DBlob, GpuError> {
    let entry_c = format!("{entry_point}\0");
    let target_c = format!("{target}\0");
    let mut code = None;
    let mut errors = None;

    // SAFETY: Source buffer and null-terminated entry/target strings remain valid for the duration of D3DCompile.
    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry_c.as_ptr()),
            PCSTR(target_c.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };

    if hr.is_err() {
        let msg = errors
            .map(|blob| {
                // SAFETY: D3DCompile guarantees error blobs contain null-terminated or sized ANSI diagnostic text.
                let slice = unsafe {
                    std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
                };
                String::from_utf8_lossy(slice).trim().to_owned()
            })
            .unwrap_or_else(|| format!("D3DCompile failed: {:?}", hr));
        return Err(GpuError::ShaderCompile(msg));
    }

    code.ok_or_else(|| GpuError::ShaderCompile("missing bytecode blob".into()))
}

/// Create a compiled `ID3D11ComputeShader` from HLSL source (`cs_5_0`).
pub fn create_compute_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<ID3D11ComputeShader, GpuError> {
    let blob = compile_hlsl(source, "main", "cs_5_0")?;
    // SAFETY: Bytecode blob pointer and size are provided directly by D3DCompile.
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let mut cs = None;
    // SAFETY: `bytecode` is valid compiled CS 5.0 DXBC bytecode.
    unsafe {
        device.CreateComputeShader(bytecode, None, Some(&mut cs))?;
    }
    cs.ok_or(GpuError::DeviceLost)
}

/// Create a compiled `ID3D11VertexShader` from HLSL source (`vs_5_0`).
pub fn create_vertex_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<(ID3D11VertexShader, ID3DBlob), GpuError> {
    let blob = compile_hlsl(source, "main", "vs_5_0")?;
    // SAFETY: Bytecode blob pointer and size are provided directly by D3DCompile.
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let mut vs = None;
    // SAFETY: `bytecode` is valid compiled VS 5.0 DXBC bytecode.
    unsafe {
        device.CreateVertexShader(bytecode, None, Some(&mut vs))?;
    }
    Ok((vs.ok_or(GpuError::DeviceLost)?, blob))
}

/// Create a compiled `ID3D11PixelShader` from HLSL source (`ps_5_0`).
pub fn create_pixel_shader(
    device: &ID3D11Device,
    source: &str,
) -> Result<ID3D11PixelShader, GpuError> {
    let blob = compile_hlsl(source, "main", "ps_5_0")?;
    // SAFETY: Bytecode blob pointer and size are provided directly by D3DCompile.
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let mut ps = None;
    // SAFETY: `bytecode` is valid compiled PS 5.0 DXBC bytecode.
    unsafe {
        device.CreatePixelShader(bytecode, None, Some(&mut ps))?;
    }
    ps.ok_or(GpuError::DeviceLost)
}
