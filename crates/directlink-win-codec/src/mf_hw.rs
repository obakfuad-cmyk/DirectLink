//! Real Windows Media Foundation Hardware Video Encoder & Decoder (`DLHW`).
//!
//! Automatically activates the best available GPU hardware encoder on Windows:
//! **NVIDIA NVENC**, **Intel Quick Sync (QSV)**, or **AMD AMF** (H.264 first for
//! universal hardware decode with zero Store extensions, falling back to HEVC).
//!
//! Wire format (`DLHW`, 12-byte header + Annex-B bitstream):
//! - `[0..4]`: `b"DLHW"`
//! - `[4]`:    `codec_id` (`1 = H.264`, `2 = HEVC`)
//! - `[5]`:    `flags` (`bit 0 = is_keyframe`)
//! - `[6..8]`: `width: u16 LE`
//! - `[8..10]`:`height: u16 LE`
//! - `[10]`:   `quality_hint: u8` (`1..=99`)
//! - `[11]`:   `reserved: u8` (`0`)
//! - `[12..]`: raw Annex-B NAL units

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use directlink_win_gpu::{D3d11DeviceManager, Nv12Picture, Nv12Pool};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFShutdown, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFSTARTUP_LITE, MFT_CATEGORY_VIDEO_DECODER,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows_core::{Interface, GUID, VARIANT};

use directlink_media::{EncodedDctFrame, RealtimeDctCodec};
use crate::error::CodecError;
use crate::negotiate::classify_encoder_vendor;

pub const MAGIC_DLHW: &[u8; 4] = b"DLHW";
pub const DLHW_CODEC_H264: u8 = 1;
pub const DLHW_CODEC_HEVC: u8 = 2;

/// Longest wait for the encoder to accept a frame. Exceeding it means the encoder has hung.
const INPUT_TIMEOUT: Duration = Duration::from_millis(500);
/// Wait for a frame's own output before returning. Anything later is returned by `poll_output`.
const OUTPUT_WAIT: Duration = Duration::from_millis(30);
/// Keyframes are sent on request (loss, connect, settings change), so periodic ones only add
/// bitrate spikes. This is a backstop.
const KEYFRAME_INTERVAL_SECS: u32 = 30;

/// Hash of every byte, for detecting an unchanged screen.
fn frame_hash(data: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let word = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let mut lanes = [1u64, 2, 3, 4];
    let chunks = data.chunks_exact(32);
    let tail = chunks.remainder();
    for c in chunks {
        for (i, lane) in lanes.iter_mut().enumerate() {
            *lane = (*lane ^ word(&c[i * 8..i * 8 + 8])).wrapping_mul(K).rotate_left(29);
        }
    }
    let seed = tail.iter().fold(data.len() as u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(K));
    lanes.iter().fold(seed, |h, &l| (h ^ l).wrapping_mul(K).rotate_left(31))
}

/// Fast multi-core BT.709 `BGRA8 -> NV12` conversion (even dimensions).
pub fn bgra_to_nv12(width: u32, height: u32, bgra: &[u8], out: &mut Vec<u8>) {
    let w = (width as usize) & !1;
    let h = (height as usize) & !1;
    let y_size = w * h;
    let uv_size = y_size / 2;
    out.resize(y_size + uv_size, 0);
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return;
    }

    let (y_plane, uv_plane) = out.split_at_mut(y_size);
    let pairs = h / 2;

    let convert_pair_range = |y_slice: &mut [u8], uv_slice: &mut [u8], p_start: usize, p_count: usize| {
        for lp in 0..p_count {
            let py = p_start + lp;
            let sy0 = py * 2;
            let sy1 = sy0 + 1;
            let srow0 = &bgra[sy0 * (width as usize) * 4..];
            let srow1 = &bgra[sy1 * (width as usize) * 4..];
            let (yrow0, yrest) = y_slice[lp * 2 * w..lp * 2 * w + 2 * w].split_at_mut(w);
            let yrow1 = &mut yrest[..w];
            let uvrow = &mut uv_slice[lp * w..lp * w + w];

            for x2 in 0..(w / 2) {
                let bx = x2 * 2;
                let p00 = bx * 4;
                let p01 = p00 + 4;

                let b00 = srow0[p00] as i32;
                let g00 = srow0[p00 + 1] as i32;
                let r00 = srow0[p00 + 2] as i32;

                let b01 = srow0[p01] as i32;
                let g01 = srow0[p01 + 1] as i32;
                let r01 = srow0[p01 + 2] as i32;

                let b10 = srow1[p00] as i32;
                let g10 = srow1[p00 + 1] as i32;
                let r10 = srow1[p00 + 2] as i32;

                let b11 = srow1[p01] as i32;
                let g11 = srow1[p01 + 1] as i32;
                let r11 = srow1[p01 + 2] as i32;

                // BT.709 limited-range Y [16..235]
                yrow0[bx] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
                yrow0[bx + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
                yrow1[bx] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
                yrow1[bx + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

                // Averaged 2x2 chroma (BT.709 limited-range UV [16..240])
                let r = (r00 + r01 + r10 + r11) >> 2;
                let g = (g00 + g01 + g10 + g11) >> 2;
                let b = (b00 + b01 + b10 + b11) >> 2;
                let u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                uvrow[bx] = u;
                uvrow[bx + 1] = v;
            }
        }
    };

    if w >= 960 && pairs >= 240 {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        let chunk_pairs = pairs.div_ceil(workers);
        let y_chunks: Vec<&mut [u8]> = y_plane.chunks_mut(chunk_pairs * 2 * w).collect();
        let uv_chunks: Vec<&mut [u8]> = uv_plane.chunks_mut(chunk_pairs * w).collect();
        std::thread::scope(|s| {
            let mut p_start = 0usize;
            for (yc, uvc) in y_chunks.into_iter().zip(uv_chunks.into_iter()) {
                let p_count = (uvc.len() / w).min(pairs - p_start);
                let ps = p_start;
                p_start += p_count;
                s.spawn(move || convert_pair_range(yc, uvc, ps, p_count));
            }
        });
    } else {
        convert_pair_range(y_plane, uv_plane, 0, pairs);
    }
}

/// Fast multi-core BT.709 `NV12 -> BGRA8` conversion supporting padded stride & cropped output.
pub fn nv12_to_bgra(
    width: u32,
    height: u32,
    nv12: &[u8],
    stride: usize,
    uv_offset_rows: usize,
    out: &mut Vec<u8>,
) {
    let w = width as usize;
    let h = height as usize;
    out.resize(w * h * 4, 255);
    if w < 2 || h < 2 || stride < w {
        return;
    }
    let uv_base = uv_offset_rows * stride;
    if nv12.len() < uv_base + (h / 2) * stride {
        return;
    }

    let convert_rows = |dst: &mut [u8], y_start: usize, y_count: usize| {
        for ly in 0..y_count {
            let y = y_start + ly;
            let y_row = &nv12[y * stride..];
            let uv_row = &nv12[uv_base + (y / 2) * stride..];
            let drow = &mut dst[ly * w * 4..(ly + 1) * w * 4];
            for x in 0..w {
                let luma = (y_row[x] as i32 - 16).max(0);
                let uvx = x & !1;
                let u = uv_row[uvx] as i32 - 128;
                let v = uv_row[uvx + 1] as i32 - 128;

                // BT.709 limited-range -> full-range RGB
                let c = 298 * luma;
                let r = ((c + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                let g = ((c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                let b = ((c + 541 * u + 128) >> 8).clamp(0, 255) as u8;

                let di = x * 4;
                drow[di] = b;
                drow[di + 1] = g;
                drow[di + 2] = r;
                drow[di + 3] = 255;
            }
        }
    };

    if w >= 960 && h >= 480 {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        let chunk_rows = h.div_ceil(workers);
        let chunks: Vec<&mut [u8]> = out.chunks_mut(chunk_rows * w * 4).collect();
        std::thread::scope(|s| {
            let mut y_start = 0usize;
            for ch in chunks {
                let count = (ch.len() / (w * 4)).min(h - y_start);
                let ys = y_start;
                y_start += count;
                s.spawn(move || convert_rows(ch, ys, count));
            }
        });
    } else {
        convert_rows(out, 0, h);
    }
}

/// Convert a picture in video memory for code that needs it in main memory.
pub fn picture_to_bgra(picture: &Nv12Picture, out: &mut Vec<u8>) -> bool {
    let (w, h) = (picture.width(), picture.height());
    picture.read_back(|data, pitch| nv12_to_bgra(w, h, data, pitch, h as usize, out)).is_ok()
}

/// Let a transform work on `gpu`. The returned manager must live as long as the transform.
fn attach_gpu(mft: &IMFTransform, gpu: &D3d11DeviceManager) -> windows_core::Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut manager = None;
    // SAFETY: Valid out pointers; the transform takes its own reference to the manager.
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.ok_or_else(windows_core::Error::empty)?;
        manager.ResetDevice(gpu.device(), token)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        Ok(manager)
    }
}

/// Pack `u32` pair into MF 64-bit attribute (`(hi << 32) | lo`).
#[inline]
fn pack_size(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Heuristic Annex-B keyframe scanner for H.264 (SPS 7 / IDR 5) and HEVC (IDR 19/20, VPS 32).
fn is_annexb_keyframe(data: &[u8], codec_id: u8) -> bool {
    // Parameter sets and IDR slices come first; the rest of the frame is slice data.
    let data = &data[..data.len().min(2048)];
    let mut i = 0usize;
    while i + 4 < data.len() {
        let sc_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 5 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let hdr = data[i + sc_len];
        if codec_id == DLHW_CODEC_H264 {
            let nal = hdr & 0x1F;
            if nal == 5 || nal == 7 {
                return true;
            }
        } else {
            let nal = (hdr >> 1) & 0x3F;
            if nal == 19 || nal == 20 || nal == 32 {
                return true;
            }
        }
        i += sc_len + 1;
    }
    false
}

/// Real Windows Media Foundation Hardware Video Encoder (NVENC / Intel QSV / AMD AMF).
pub struct MfHardwareEncoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    gpu: Option<D3d11DeviceManager>,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    /// Pictures the encoder may still be reading.
    in_flight: VecDeque<Arc<Nv12Picture>>,
    is_async: bool,
    codec_id: u8,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    sample_time: i64,
    vendor_label: String,
    nv12_buf: Vec<u8>,
    last_hash: u64,
    has_encoded: bool,
    /// NeedInput events received and not yet used. Encoders may ask for several frames ahead.
    input_credits: u32,
    /// Encoded frames not yet returned, in order. Dropping one would corrupt those after it.
    ready: VecDeque<EncodedDctFrame>,
}

// SAFETY: `MfHardwareEncoder` owns its COM interfaces exclusively on one capture thread (`&mut self`).
unsafe impl Send for MfHardwareEncoder {}

impl MfHardwareEncoder {
    /// Activate the best available GPU hardware encoder (`H.264` first for universal HW decode,
    /// then `HEVC`). Returns `Err` if no hardware MFT can be activated on this machine.
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self, CodecError> {
        Self::create(width, height, fps, bitrate_bps, None)
    }

    /// Like `new`, for pictures in the memory of `gpu`. Fails if that GPU has no encoder.
    pub fn new_on(
        gpu: &D3d11DeviceManager,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self, CodecError> {
        Self::create(width, height, fps, bitrate_bps, Some(gpu))
    }

    fn create(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gpu: Option<&D3d11DeviceManager>,
    ) -> Result<Self, CodecError> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let fps = fps.clamp(15, 240);
        let bps = bitrate_bps.clamp(4_000_000, 250_000_000);

        // SAFETY: Balanced COM + MF initialization.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
                .map_err(|e| CodecError::Backend(format!("MFStartup failed: {e}")))?;
        }

        let candidates = [
            (MFVideoFormat_H264, DLHW_CODEC_H264, "H.264"),
            (MFVideoFormat_HEVC, DLHW_CODEC_HEVC, "HEVC"),
        ];

        let mut last_err = "no hardware video encoder MFT found".to_owned();
        for (subtype, codec_id, codec_name) in candidates {
            match Self::try_activate(subtype, codec_id, codec_name, w, h, fps, bps, gpu) {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = e,
            }
        }

        // SAFETY: Balance MFStartup on error.
        unsafe {
            let _ = MFShutdown();
        }
        Err(CodecError::Backend(last_err))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_activate(
        subtype: GUID,
        codec_id: u8,
        codec_name: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gpu: Option<&D3d11DeviceManager>,
    ) -> Result<Self, String> {
        // SAFETY: Enumerate hardware encoder MFTs and clean up COM activations properly.
        let candidates = unsafe {
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
            let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&out_info),
                &mut activate,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx failed: {e}"))?;

            if activate.is_null() || count == 0 {
                if !activate.is_null() {
                    CoTaskMemFree(Some(activate.cast()));
                }
                return Err(format!("no hardware {codec_name} encoder"));
            }

            let slice = std::slice::from_raw_parts_mut(activate, count as usize);
            let mut found: Vec<(IMFTransform, String)> = Vec::new();
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    {
                        let mut fname = format!("{codec_name} HW");
                        let mut len = 0u32;
                        let mut buf = [0u16; 256];
                        if act
                            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len))
                            .is_ok()
                        {
                            let end = (len as usize).min(buf.len());
                            if end > 0 {
                                fname = String::from_utf16_lossy(&buf[..end]);
                            }
                        }
                        if let Ok(transform) = act.ActivateObject::<IMFTransform>() {
                            found.push((transform, fname));
                        }
                    }
                }
            }
            CoTaskMemFree(Some(activate.cast()));
            found
        };

        // With several GPUs, only the encoder of the one holding the pictures will accept it.
        let mut last_err = format!("failed to activate {codec_name} HW MFT");
        for (mft, friendly) in candidates {
            match Self::configure(mft, &friendly, subtype, codec_id, codec_name, width, height, fps, bitrate_bps, gpu) {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure(
        mft: IMFTransform,
        friendly: &str,
        subtype: GUID,
        codec_id: u8,
        codec_name: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gpu: Option<&D3d11DeviceManager>,
    ) -> Result<Self, String> {
        let vendor = classify_encoder_vendor(friendly);
        let vendor_label = format!("{vendor} {codec_name}");

        // Unlock Async MFT if required (standard for NVENC, Intel QSV, and AMD AMF).
        // SAFETY: Valid IMFTransform COM interface.
        let (is_async, event_gen) = unsafe {
            let mut async_flag = false;
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                    async_flag = true;
                }
            }
            let eg = if async_flag {
                mft.cast::<IMFMediaEventGenerator>().ok()
            } else {
                None
            };
            (async_flag, eg)
        };

        let dxgi_mgr = match gpu {
            Some(g) => Some(attach_gpu(&mft, g).map_err(|e| format!("{vendor_label} cannot use this GPU: {e}"))?),
            // Some drivers want a device even for frames from main memory.
            None => D3d11DeviceManager::new(false).ok().and_then(|g| attach_gpu(&mft, &g).ok()),
        };
        // Configure low-latency + high quality via ICodecAPI (best-effort per vendor driver).
        let codec_api = mft.cast::<ICodecAPI>().ok();
        if let Some(ref api) = codec_api {
            unsafe {
                let ll = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &ll);
                let br = VARIANT::from(bitrate_bps);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
                // B-frames need future frames, which costs latency.
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                let mode = VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
                if api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &mode).is_err() {
                    let cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                    let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr);
                }
                let gop = VARIANT::from(fps.saturating_mul(KEYFRAME_INTERVAL_SECS));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
            }
        }

        // Set output type FIRST (required by MF video encoders).
        unsafe {
            let out_type = MFCreateMediaType().map_err(|e| e.to_string())?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(|e| e.to_string())?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(width, height)).map_err(|e| e.to_string())?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_size(fps, 1)).map_err(|e| e.to_string())?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps).map_err(|e| e.to_string())?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| e.to_string())?;
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("SetOutputType({vendor_label}) failed: {e}"))?;

            // Set NV12 input type.
            let in_type = MFCreateMediaType().map_err(|e| e.to_string())?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(width, height)).map_err(|e| e.to_string())?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_size(fps, 1)).map_err(|e| e.to_string())?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| e.to_string())?;
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("SetInputType(NV12, {vendor_label}) failed: {e}"))?;

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            mft,
            event_gen,
            codec_api,
            gpu: gpu.cloned(),
            _dxgi_mgr: dxgi_mgr,
            in_flight: VecDeque::new(),
            is_async,
            codec_id,
            width,
            height,
            fps,
            bitrate_bps,
            sample_time: 0,
            vendor_label,
            nv12_buf: Vec::new(),
            last_hash: 0,
            has_encoded: false,
            input_credits: 0,
            ready: VecDeque::new(),
        })
    }

    pub fn encoder_label(&self) -> &str {
        &self.vendor_label
    }

    pub fn codec_id(&self) -> u8 {
        self.codec_id
    }

    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        let clamped = bitrate_bps.clamp(4_000_000, 250_000_000);
        if clamped.abs_diff(self.bitrate_bps) < 2_000_000 {
            return;
        }
        self.bitrate_bps = clamped;
        if let Some(ref api) = self.codec_api {
            // SAFETY: Live dynamic bitrate update via ICodecAPI.
            unsafe {
                let br = VARIANT::from(clamped);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br);
            }
        }
    }

    /// Encode one BGRA8 frame into a `DLHW` Annex-B packet.
    /// Returns `Ok(None)` when frame is identical to the previous frame and `!force_keyframe`.
    pub fn encode_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        force_keyframe: bool,
        quality_hint: u8,
    ) -> Result<Option<EncodedDctFrame>, CodecError> {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        if w != self.width || h != self.height {
            *self = Self::create(w, h, self.fps, self.bitrate_bps, self.gpu.as_ref())?;
        }

        // Fast frame-level static skip so idle desktops consume 0% GPU/bandwidth.
        let hash = frame_hash(bgra);
        if self.has_encoded && !force_keyframe && hash == self.last_hash {
            return self.poll_output(quality_hint);
        }
        self.last_hash = hash;
        bgra_to_nv12(w, h, bgra, &mut self.nv12_buf);
        let dur = self.frame_duration();
        let sample = self.create_input_sample(dur)?;
        self.submit(&sample, None, force_keyframe, quality_hint)
    }

    /// Encode a picture in video memory. It must be on the GPU given to `new_on`.
    pub fn encode_picture(
        &mut self,
        picture: &Arc<Nv12Picture>,
        force_keyframe: bool,
        quality_hint: u8,
    ) -> Result<Option<EncodedDctFrame>, CodecError> {
        let gpu = self.gpu.clone().filter(|g| picture.is_on(g));
        let gpu = gpu.ok_or_else(|| CodecError::Backend("picture is on another GPU".into()))?;
        if (picture.width(), picture.height()) != (self.width, self.height) {
            let (w, h) = (picture.width(), picture.height());
            *self = Self::create(w, h, self.fps, self.bitrate_bps, Some(&gpu))?;
        }
        // A later frame from main memory must not be taken for a repeat.
        self.last_hash = 0;
        let dur = self.frame_duration();
        // SAFETY: Wraps the live texture. The buffer and the sample hold references to it.
        let sample = unsafe {
            let wrap = || -> windows_core::Result<IMFSample> {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, picture.texture(), 0, false)?;
                buf.SetCurrentLength(buf.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(self.sample_time)?;
                sample.SetSampleDuration(dur)?;
                Ok(sample)
            };
            wrap().map_err(|e| CodecError::Backend(format!("GPU input sample: {e}")))?
        };
        self.sample_time = self.sample_time.saturating_add(dur);
        self.submit(&sample, Some(picture), force_keyframe, quality_hint)
    }

    /// Whether this encoder can take `picture` directly.
    pub fn accepts(&self, picture: &Nv12Picture) -> bool {
        self.gpu.as_ref().is_some_and(|g| picture.is_on(g))
    }

    fn frame_duration(&self) -> i64 {
        10_000_000 / i64::from(self.fps.max(1))
    }

    fn submit(
        &mut self,
        sample: &IMFSample,
        picture: Option<&Arc<Nv12Picture>>,
        force_keyframe: bool,
        quality_hint: u8,
    ) -> Result<Option<EncodedDctFrame>, CodecError> {
        if force_keyframe {
            if let Some(ref api) = self.codec_api {
                // SAFETY: Request IDR keyframe via ICodecAPI.
                unsafe {
                    let v = VARIANT::from(1u32);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
                }
            }
        }

        if self.is_async {
            let deadline = Instant::now() + INPUT_TIMEOUT;
            while self.input_credits == 0 {
                if !self.pump_event(quality_hint)? {
                    if Instant::now() >= deadline {
                        return Err(CodecError::Backend("HW encoder stopped accepting frames".into()));
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            self.input_credits -= 1;
        }
        // SAFETY: Valid IMFSample; an async MFT has asked for input at this point.
        unsafe {
            self.mft
                .ProcessInput(0, sample, 0)
                .map_err(|e| CodecError::Backend(format!("HW ProcessInput failed: {e}")))?;
        }
        self.in_flight.extend(picture.cloned());
        self.has_encoded = true;
        if !self.is_async {
            while let Some(frame) = self.pull_one_output(quality_hint)? {
                self.ready.push_back(frame);
            }
            return Ok(self.ready.pop_front());
        }
        let deadline = Instant::now() + OUTPUT_WAIT;
        while self.ready.is_empty() && Instant::now() < deadline {
            if !self.pump_event(quality_hint)? {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        Ok(self.ready.pop_front())
    }

    /// Return a frame that finished after its `encode_bgra` call had returned, if there is one.
    pub fn poll_output(&mut self, quality_hint: u8) -> Result<Option<EncodedDctFrame>, CodecError> {
        while self.is_async && self.pump_event(quality_hint)? {}
        Ok(self.ready.pop_front())
    }
    fn create_input_sample(&mut self, dur: i64) -> Result<IMFSample, CodecError> {
        let data = &self.nv12_buf;
        // SAFETY: Allocates MF memory buffer, copies NV12 pixels, unlocks, attaches to IMFSample.
        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(data.len() as u32)
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            buf.Lock(&mut ptr, Some(&mut max_len), None)
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            if (max_len as usize) < data.len() {
                let _ = buf.Unlock();
                return Err(CodecError::Backend("MF buffer too small".into()));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(data.len() as u32);

            let sample = MFCreateSample().map_err(|e| CodecError::Backend(e.to_string()))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            let _ = sample.SetSampleTime(self.sample_time);
            let _ = sample.SetSampleDuration(dur);
            self.sample_time = self.sample_time.saturating_add(dur);
            Ok(sample)
        }
    }

    /// Handle one pending encoder event without blocking. Returns whether there was one.
    fn pump_event(&mut self, quality_hint: u8) -> Result<bool, CodecError> {
        let Some(events) = &self.event_gen else {
            return Err(CodecError::Backend("async encoder has no event queue".into()));
        };
        let backend = |e: windows_core::Error| CodecError::Backend(format!("HW encoder event: {e}"));
        // SAFETY: Non-blocking read from the live event queue.
        let kind = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            // SAFETY: `ev` is a valid event.
            Ok(ev) => unsafe { ev.GetType() }.map_err(backend)?,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(backend(e)),
        };
        if kind == METransformNeedInput.0 as u32 {
            self.input_credits += 1;
        } else if kind == METransformHaveOutput.0 as u32 {
            if let Some(frame) = self.pull_one_output(quality_hint)? {
                self.ready.push_back(frame);
            }
        }
        Ok(true)
    }
    fn pull_one_output(&mut self, quality_hint: u8) -> Result<Option<EncodedDctFrame>, CodecError> {
        // SAFETY: Standard MFT ProcessOutput call checking stream info for sample allocation.
        unsafe {
            let info: MFT_OUTPUT_STREAM_INFO = self
                .mft
                .GetOutputStreamInfo(0)
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            let mft_provides = (info.dwFlags & 0x100) != 0; // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES
            let out_sample = if mft_provides {
                None
            } else {
                let s = MFCreateSample().map_err(|e| CodecError::Backend(e.to_string()))?;
                let sz = info.cbSize.max(self.width * self.height);
                let b = MFCreateMemoryBuffer(sz).map_err(|e| CodecError::Backend(e.to_string()))?;
                s.AddBuffer(&b).map_err(|e| CodecError::Backend(e.to_string()))?;
                Some(s)
            };

            let mut odb = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let hr = self.mft.ProcessOutput(0, &mut odb, &mut status);
            let taken_sample = ManuallyDrop::take(&mut odb[0].pSample);
            let _ = ManuallyDrop::take(&mut odb[0].pEvents);

            match hr {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(CodecError::Backend(format!("HW ProcessOutput failed: {e}"))),
            }

            let Some(sample) = taken_sample else {
                return Ok(None);
            };
            let buf = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut cur_len))
                .map_err(|e| CodecError::Backend(e.to_string()))?;
            let raw = std::slice::from_raw_parts(ptr, cur_len as usize);

            let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let is_kf = clean || is_annexb_keyframe(raw, self.codec_id);

            let mut bytes = Vec::with_capacity(12 + raw.len());
            bytes.extend_from_slice(MAGIC_DLHW);
            bytes.push(self.codec_id);
            bytes.push(if is_kf { 1 } else { 0 });
            bytes.extend_from_slice(&(self.width as u16).to_le_bytes());
            bytes.extend_from_slice(&(self.height as u16).to_le_bytes());
            bytes.push(quality_hint.clamp(1, 99));
            bytes.push(0);
            bytes.extend_from_slice(raw);
            let _ = buf.Unlock();
            self.in_flight.pop_front();

            Ok(Some(EncodedDctFrame {
                width: self.width,
                height: self.height,
                is_keyframe: is_kf,
                changed_tiles: 0,
                bytes,
            }))
        }
    }
}

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        // SAFETY: Notify EOS and balance MFStartup cleanly.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = MFShutdown();
        }
    }
}

/// Windows Media Foundation H.264 / HEVC Hardware-Accelerated Decoder (`DLHW`).
pub struct MfHardwareDecoder {
    mft: IMFTransform,
    codec_id: u8,
    width: u32,
    height: u32,
    stride: usize,
    sample_time: i64,
    bgra_out: Vec<u8>,
    gpu: Option<(D3d11DeviceManager, IMFDXGIDeviceManager)>,
    pool: Nv12Pool,
    /// Newest picture, when it was decoded into video memory.
    picture: Option<Arc<Nv12Picture>>,
}

// SAFETY: Exclusively owned on a single decode thread (`&mut self`).
unsafe impl Send for MfHardwareDecoder {}

impl MfHardwareDecoder {
    /// With `gpu`, decode on that GPU and keep the pictures there. Fails if it cannot.
    pub fn new(codec_id: u8, gpu: Option<&D3d11DeviceManager>) -> Result<Self, CodecError> {
        let subtype = if codec_id == DLHW_CODEC_HEVC {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        };

        // SAFETY: Balanced COM + MF initialization + decoder MFT activation.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
                .map_err(|e| CodecError::Backend(format!("MFStartup failed: {e}")))?;

            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            // This decoder is driven synchronously, so async (hardware) MFTs would not work.
            let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
            let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            let hr = MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&in_info),
                None,
                &mut activate,
                &mut count,
            );
            let mut mft_opt: Option<IMFTransform> = None;
            if hr.is_ok() && !activate.is_null() {
                let slice = std::slice::from_raw_parts_mut(activate, count as usize);
                for slot in slice.iter_mut() {
                    if let Some(act) = slot.take() {
                        if mft_opt.is_none() {
                            mft_opt = act.ActivateObject::<IMFTransform>().ok();
                        }
                    }
                }
                CoTaskMemFree(Some(activate.cast()));
            }
            let mft = mft_opt.ok_or_else(|| {
                let _ = MFShutdown();
                CodecError::Backend("no MF video decoder available".into())
            })?;

            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
            }

            let gpu = match gpu.map(|g| attach_gpu(&mft, g).map(|m| (g.clone(), m))).transpose() {
                Ok(g) => g,
                Err(e) => {
                    drop(mft);
                    let _ = MFShutdown();
                    return Err(CodecError::Backend(format!("no decoding on this GPU: {e}")));
                }
            };

            let in_type = MFCreateMediaType().map_err(|e| CodecError::Backend(e.to_string()))?;
            let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &subtype);
            let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::Backend(format!("Decoder SetInputType failed: {e}")))?;

            let mut dec = Self {
                mft,
                codec_id,
                width: 0,
                height: 0,
                stride: 0,
                sample_time: 0,
                bgra_out: Vec::new(),
                gpu,
                pool: Nv12Pool::default(),
                picture: None,
            };
            let _ = dec.negotiate_nv12_output();
            let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(dec)
        }
    }

    fn negotiate_nv12_output(&mut self) -> Result<(), CodecError> {
        // SAFETY: Iterate available output types on stream 0 until NV12 is found.
        unsafe {
            for idx in 0..32u32 {
                let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) else {
                    break;
                };
                if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    if self.mft.SetOutputType(0, &mt, 0).is_ok() {
                        if let Ok(sz) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                            self.width = (sz >> 32) as u32;
                            self.height = (sz & 0xFFFF_FFFF) as u32;
                        }
                        let st = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(self.width) as i32;
                        self.stride = st.unsigned_abs().max(self.width) as usize;
                        return Ok(());
                    }
                }
            }
        }
        Err(CodecError::Backend("decoder did not expose NV12 output".into()))
    }

    pub fn decode_annexb(&mut self, hint_w: u32, hint_h: u32, annexb: &[u8]) -> Option<DecodedPicture<'_>> {
        self.picture = None;
        if self.width == 0 {
            self.width = hint_w;
            self.height = hint_h;
            self.stride = hint_w as usize;
        }
        // SAFETY: Feed Annex-B sample and drain output, handling STREAM_CHANGE automatically.
        unsafe {
            let buf = MFCreateMemoryBuffer(annexb.len() as u32).ok()?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).ok()?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(annexb.len() as u32);

            let sample = MFCreateSample().ok()?;
            sample.AddBuffer(&buf).ok()?;
            let _ = sample.SetSampleTime(self.sample_time);
            self.sample_time = self.sample_time.saturating_add(166_667);

            let mut got = false;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return None;
                }
                // Full: make room, then the frame is accepted. Skipping it would break the chain.
                while self.drain_one(hint_w, hint_h) {
                    got = true;
                }
                self.mft.ProcessInput(0, &sample, 0).ok()?;
            }
            // Normally exactly one. If more are waiting, only the newest is worth showing.
            while self.drain_one(hint_w, hint_h) {
                got = true;
            }
            if !got {
                return None;
            }
            Some(match self.picture.take() {
                Some(p) => DecodedPicture::Gpu(p),
                None => DecodedPicture::Bgra { width: hint_w, height: hint_h, pixels: &self.bgra_out },
            })
        }
    }

    /// Convert the next decoded picture into `bgra_out`, cropped to `w` x `h`. Decoders pad to
    /// whole macroblocks (1080 rows become 1088), and that padding must not reach the screen.
    fn drain_one(&mut self, w: u32, h: u32) -> bool {
        self.try_drain_one(w, h).unwrap_or(false)
    }

    fn try_drain_one(&mut self, w: u32, h: u32) -> Option<bool> {
        for _ in 0..4 {
            // SAFETY: Standard ProcessOutput protocol; the output sample is released on drop.
            unsafe {
                let info = self.mft.GetOutputStreamInfo(0).ok()?;
                let out_sample = if (info.dwFlags & 0x100) != 0 {
                    None // the decoder provides samples
                } else {
                    let s = MFCreateSample().ok()?;
                    let b = MFCreateMemoryBuffer(info.cbSize.max(w * h * 2)).ok()?;
                    s.AddBuffer(&b).ok()?;
                    Some(s)
                };
                let mut odb = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(out_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let hr = self.mft.ProcessOutput(0, &mut odb, &mut status);
                let taken = ManuallyDrop::take(&mut odb[0].pSample);
                let _ = ManuallyDrop::take(&mut odb[0].pEvents);
                match hr {
                    Ok(()) => {
                        if w > self.width || h > self.height {
                            return None; // smaller than the header claims
                        }
                        let taken = taken?;
                        if let Some((gpu, _)) = &self.gpu {
                            // Copied, because the decoder needs its few surfaces back.
                            if let Ok(b) = taken.GetBufferByIndex(0).and_then(|b| b.cast::<IMFDXGIBuffer>()) {
                                let mut raw = std::ptr::null_mut();
                                b.GetResource(&ID3D11Texture2D::IID, &mut raw).ok()?;
                                let decoded = ID3D11Texture2D::from_raw(raw);
                                let out = self.pool.take(gpu, w, h).ok()?;
                                out.copy_from(&decoded, b.GetSubresourceIndex().ok()?);
                                self.picture = Some(out);
                                return Some(true);
                            }
                        }
                        self.picture = None;
                        let b = taken.ConvertToContiguousBuffer().ok()?;
                        let mut p: *mut u8 = std::ptr::null_mut();
                        let mut len = 0u32;
                        b.Lock(&mut p, None, Some(&mut len)).ok()?;
                        let data = std::slice::from_raw_parts(p, len as usize);
                        let stride = self.stride.max(w as usize);
                        let uv_rows = (data.len() / stride * 2 / 3).max(h as usize);
                        nv12_to_bgra(w, h, data, stride, uv_rows, &mut self.bgra_out);
                        let _ = b.Unlock();
                        return Some(true);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.negotiate_nv12_output().ok()?;
                    }
                    Err(_) => return Some(false),
                }
            }
        }
        None
    }
    pub fn codec_id(&self) -> u8 {
        self.codec_id
    }
}

impl Drop for MfHardwareDecoder {
    fn drop(&mut self) {
        // SAFETY: Balance MFStartup.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = MFShutdown();
        }
    }
}

/// A decoded picture, in video memory if the GPU decoded it.
pub enum DecodedPicture<'a> {
    Bgra { width: u32, height: u32, pixels: &'a [u8] },
    Gpu(Arc<Nv12Picture>),
}

/// Unified auto-dispatching decoder accepting Hardware `DLHW` (H.264/HEVC),
/// Software `DLV2` (multi-core DCT), and legacy `DLTL` tile frames transparently.
pub struct UnifiedVideoDecoder {
    hw: Option<MfHardwareDecoder>,
    dct: RealtimeDctCodec,
    gpu: Option<D3d11DeviceManager>,
    /// Frames in a row that gave no picture on the GPU.
    gpu_misses: u32,
    readback: Vec<u8>,
}

impl Default for UnifiedVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl UnifiedVideoDecoder {
    pub fn new() -> Self {
        Self {
            hw: None,
            dct: RealtimeDctCodec::new(),
            gpu: None,
            gpu_misses: 0,
            readback: Vec::new(),
        }
    }

    /// Decode on `gpu` as long as that works, and on the CPU otherwise.
    pub fn with_gpu(gpu: Option<D3d11DeviceManager>) -> Self {
        Self { gpu: gpu.filter(|g| !g.is_warp()), ..Self::new() }
    }

    pub fn decode(&mut self, data: &[u8]) -> Option<DecodedPicture<'_>> {
        if data.len() < 12 || &data[..4] != MAGIC_DLHW {
            let (width, height, pixels) = self.dct.decode_bgra(data)?;
            return Some(DecodedPicture::Bgra { width, height, pixels });
        }
        let codec_id = data[4];
        let width = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let height = u32::from(u16::from_le_bytes([data[8], data[9]]));
        // The next keyframe starts afresh on the CPU.
        if self.gpu.is_some() && self.gpu_misses >= 8 {
            self.gpu = None;
            self.hw = None;
        }
        if self.hw.as_ref().is_none_or(|d| d.codec_id() != codec_id) {
            self.hw = None;
            if self.gpu.is_some() {
                self.hw = MfHardwareDecoder::new(codec_id, self.gpu.as_ref()).ok();
            }
            if self.hw.is_none() {
                self.gpu = None;
                self.hw = MfHardwareDecoder::new(codec_id, None).ok();
            }
        }
        let picture = self.hw.as_mut()?.decode_annexb(width, height, &data[12..]);
        self.gpu_misses = if picture.is_some() { 0 } else { self.gpu_misses + 1 };
        picture
    }

    /// Like `decode`, always in main memory.
    pub fn decode_bgra(&mut self, data: &[u8]) -> Option<(u32, u32, &[u8])> {
        let mut out = std::mem::take(&mut self.readback);
        let size = match self.decode(data)? {
            DecodedPicture::Bgra { width, height, pixels } => {
                out.clear();
                out.extend_from_slice(pixels);
                (width, height)
            }
            DecodedPicture::Gpu(p) => {
                if !picture_to_bgra(&p, &mut out) {
                    return None;
                }
                (p.width(), p.height())
            }
        };
        self.readback = out;
        Some((size.0, size.1, &self.readback))
    }
}