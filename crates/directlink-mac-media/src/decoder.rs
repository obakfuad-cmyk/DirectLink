//! Hardware video decoding with VideoToolbox, and software video through `directlink-media`.

use std::ffi::c_void;
use std::ptr::{null, null_mut, NonNull};
use std::sync::{Arc, Mutex};

use directlink_media::RealtimeDctCodec;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVImageBuffer,
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_video_toolbox::{
    kVTDecompressionPropertyKey_RealTime, VTDecodeFrameFlags, VTDecodeInfoFlags,
    VTDecompressionOutputCallbackRecord, VTDecompressionSession, VTSessionSetProperty,
};

/// First bytes of a hardware-encoded frame. The 12-byte header is described in
/// `directlink-win-codec/src/mf_hw.rs`.
pub const MAGIC_DLHW: &[u8; 4] = b"DLHW";
pub const DLHW_CODEC_H264: u8 = 1;
pub const DLHW_CODEC_HEVC: u8 = 2;
const DLHW_HEADER: usize = 12;

/// Stands for the Mac's GPU. VideoToolbox picks the decoder itself, and its pictures can be shown
/// by any Metal device.
#[derive(Debug, Clone, Copy)]
pub struct Gpu;

/// A decoded NV12 picture (BT.709, limited range) in video memory.
#[derive(Debug)]
pub struct GpuPicture {
    buffer: CFRetained<CVPixelBuffer>,
    width: u32,
    height: u32,
}

// SAFETY: Reference counting of pixel buffers is thread-safe, and nobody writes to the picture once
// the decoder has handed it over.
unsafe impl Send for GpuPicture {}
// SAFETY: As above.
unsafe impl Sync for GpuPicture {}

impl GpuPicture {
    /// Size to show. The buffer can be larger because of padding.
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.buffer
    }

    /// Copy into main memory as BGRA. Slow; for tests and tools.
    pub fn to_bgra(&self) -> Option<Vec<u8>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = Vec::with_capacity(w * h * 4);
        // SAFETY: The buffer is locked while it is read, and holds two planes of at least this size
        // (checked in `VideoToolboxDecoder::decode`).
        unsafe {
            if CVPixelBufferLockBaseAddress(&self.buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return None;
            }
            let plane = |n| {
                let base = CVPixelBufferGetBaseAddressOfPlane(&self.buffer, n).cast::<u8>().cast_const();
                (base, CVPixelBufferGetBytesPerRowOfPlane(&self.buffer, n))
            };
            let ((luma, luma_row), (chroma, chroma_row)) = (plane(0), plane(1));
            if !luma.is_null() && !chroma.is_null() {
                for y in 0..h {
                    for x in 0..w {
                        let l = (f32::from(*luma.add(y * luma_row + x)) - 16.0) / 219.0;
                        let c = chroma.add(y / 2 * chroma_row + x / 2 * 2);
                        let (u, v) = (f32::from(*c) - 128.0, f32::from(*c.add(1)) - 128.0);
                        let (u, v) = (u / 224.0, v / 224.0);
                        let rgb = [l + 1.8556 * u, l - 0.1873 * u - 0.4681 * v, l + 1.5748 * v];
                        out.extend(rgb.map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8));
                        out.push(255);
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&self.buffer, CVPixelBufferLockFlags::ReadOnly);
        }
        (!out.is_empty()).then_some(out)
    }
}

pub enum DecodedPicture<'a> {
    Bgra { width: u32, height: u32, pixels: &'a [u8] },
    Gpu(Arc<GpuPicture>),
}

/// Decodes every frame format a host can send.
pub struct UnifiedVideoDecoder {
    hw: VideoToolboxDecoder,
    dct: RealtimeDctCodec,
}

impl UnifiedVideoDecoder {
    /// VideoToolbox decodes on the GPU whenever there is one, so nothing depends on the argument.
    pub fn with_gpu(_gpu: Option<Gpu>) -> Self {
        Self { hw: VideoToolboxDecoder::default(), dct: RealtimeDctCodec::new() }
    }

    pub fn decode(&mut self, data: &[u8]) -> Option<DecodedPicture<'_>> {
        if data.len() < DLHW_HEADER || &data[..4] != MAGIC_DLHW {
            let (width, height, pixels) = self.dct.decode_bgra(data)?;
            return Some(DecodedPicture::Bgra { width, height, pixels });
        }
        let width = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let height = u32::from(u16::from_le_bytes([data[8], data[9]]));
        let buffer = self.hw.decode(data[4], &data[DLHW_HEADER..])?;
        let fits = CVPixelBufferGetWidth(&buffer) >= width as usize
            && CVPixelBufferGetHeight(&buffer) >= height as usize;
        (fits && width > 0 && height > 0)
            .then(|| DecodedPicture::Gpu(Arc::new(GpuPicture { buffer, width, height })))
    }
}

/// Where the decoder's callback leaves the picture.
type Output = Mutex<Option<CFRetained<CVPixelBuffer>>>;

struct Session {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    /// The session holds a pointer to this, so it must be dropped after the session has ended.
    output: Box<Output>,
}

// SAFETY: A session may be used from any thread, as long as it is one at a time.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: No callback runs after this returns, so `output` can go.
        unsafe { self.session.invalidate() };
    }
}

#[derive(Default)]
struct VideoToolboxDecoder {
    session: Option<Session>,
    codec: u8,
    /// Parameter sets that `session` was made for.
    parameters: Vec<Vec<u8>>,
}

impl VideoToolboxDecoder {
    fn decode(&mut self, codec: u8, annexb: &[u8]) -> Option<CFRetained<CVPixelBuffer>> {
        let mut parameters: Vec<Vec<u8>> = Vec::new();
        // VideoToolbox wants each unit to follow its length instead of a start code.
        let mut units = Vec::with_capacity(annexb.len() + 16);
        for nal in nal_units(annexb) {
            match nal_kind(codec, nal[0])? {
                NalKind::Parameters => parameters.push(nal.to_vec()),
                NalKind::Delimiter => {}
                NalKind::Picture => {
                    units.extend((nal.len() as u32).to_be_bytes());
                    units.extend_from_slice(nal);
                }
            }
        }
        let changed = codec != self.codec || (!parameters.is_empty() && parameters != self.parameters);
        if changed || (self.session.is_none() && !parameters.is_empty()) {
            self.session = None;
            self.codec = codec;
            self.parameters = parameters;
            self.session = Session::new(codec, &self.parameters);
        }
        if units.is_empty() {
            return None;
        }
        let picture = self.session.as_ref()?.decode(&units);
        if picture.is_err() {
            // For example after sleep. The next keyframe brings the parameters for a new session.
            self.session = None;
        }
        picture.ok().flatten()
    }
}

impl Session {
    fn new(codec: u8, parameters: &[Vec<u8>]) -> Option<Self> {
        let format = format_description(codec, parameters)?;
        let output: Box<Output> = Box::default();
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(on_picture),
            decompressionOutputRefCon: (&raw const *output).cast_mut().cast(),
        };
        let number = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        let empty = CFDictionary::<CFString, CFType>::empty();
        let yes = CFBoolean::new(true);
        let mut session = null_mut();
        // SAFETY: The keys are constants of the system, each paired with a value of its documented
        // type. `output` outlives the session, see `Drop`.
        unsafe {
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferMetalCompatibilityKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                ],
                &[number.as_ref(), yes.as_ref(), empty.as_ref()],
            );
            let status = VTDecompressionSession::create(
                None,
                &format,
                None,
                Some(attributes.as_opaque()),
                &callback,
                NonNull::from(&mut session),
            );
            if status != 0 {
                return None;
            }
            let session = CFRetained::from_raw(NonNull::new(session)?);
            let _ = VTSessionSetProperty(&session, kVTDecompressionPropertyKey_RealTime, Some(yes.as_ref()));
            Some(Self { session, format, output })
        }
    }

    /// Decode one frame. `Ok(None)` means that it was damaged, `Err` that the session is unusable.
    fn decode(&self, units: &[u8]) -> Result<Option<CFRetained<CVPixelBuffer>>, i32> {
        let sample = sample_buffer(&self.format, units).ok_or(-1)?;
        *self.output.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // SAFETY: Without the asynchronous flag, the callback has run when this returns.
        let status = unsafe {
            self.session.decode_frame(&sample, VTDecodeFrameFlags(0), null_mut(), null_mut())
        };
        if status != 0 {
            return Err(status);
        }
        Ok(self.output.lock().unwrap_or_else(|e| e.into_inner()).take())
    }
}

unsafe extern "C-unwind" fn on_picture(
    output: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _time: CMTime,
    _duration: CMTime,
) {
    if let (0, Some(image)) = (status, NonNull::new(image)) {
        // SAFETY: `output` is the box in `Session`, which outlives the session. The image is only
        // lent to the callback, so it is retained here. An image buffer from a decoder is a pixel
        // buffer.
        unsafe {
            let output = &*output.cast::<Output>();
            *output.lock().unwrap_or_else(|e| e.into_inner()) = Some(CFRetained::retain(image));
        }
    }
}

fn format_description(codec: u8, parameters: &[Vec<u8>]) -> Option<CFRetained<CMFormatDescription>> {
    let mut pointers: Vec<NonNull<u8>> =
        parameters.iter().map(|p| NonNull::new(p.as_ptr().cast_mut())).collect::<Option<_>>()?;
    let mut sizes: Vec<usize> = parameters.iter().map(Vec::len).collect();
    if pointers.len() < 2 {
        return None;
    }
    let mut out = null();
    // SAFETY: Both arrays have `len` entries that describe live byte slices.
    unsafe {
        let (p, s) = (NonNull::from(&mut pointers[0]), NonNull::from(&mut sizes[0]));
        let (len, out) = (parameters.len(), NonNull::from(&mut out));
        let status = if codec == DLHW_CODEC_HEVC {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(None, len, p, s, 4, None, out)
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(None, len, p, s, 4, out)
        };
        if status != 0 {
            return None;
        }
    }
    // SAFETY: On success, the description is ours to release.
    NonNull::new(out.cast_mut()).map(|p| unsafe { CFRetained::from_raw(p) })
}

fn sample_buffer(format: &CMFormatDescription, units: &[u8]) -> Option<CFRetained<CMSampleBuffer>> {
    let (mut block, mut sample) = (null_mut(), null_mut());
    let size = units.len();
    // SAFETY: A null memory block makes the system allocate `size` bytes, which are then filled
    // from `units`. What the create functions return is ours to release.
    unsafe {
        let flags = 1; // kCMBlockBufferAssureMemoryNowFlag
        let status = CMBlockBuffer::create_with_memory_block(
            None, null_mut(), size, None, null(), 0, size, flags, NonNull::from(&mut block),
        );
        if status != 0 {
            return None;
        }
        let block = CFRetained::from_raw(NonNull::new(block)?);
        let source = NonNull::new(units.as_ptr().cast_mut().cast())?;
        if CMBlockBuffer::replace_data_bytes(source, &block, 0, size) != 0 {
            return None;
        }
        let status = CMSampleBuffer::create_ready(
            None, Some(&block), Some(format), 1, 0, null(), 1, &size, NonNull::from(&mut sample),
        );
        if status != 0 {
            return None;
        }
        Some(CFRetained::from_raw(NonNull::new(sample)?))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NalKind {
    Parameters,
    Delimiter,
    Picture,
}

/// What a unit holds, from its first byte. `None` for an unknown codec.
fn nal_kind(codec: u8, first: u8) -> Option<NalKind> {
    Some(match codec {
        DLHW_CODEC_H264 => match first & 0x1F {
            7 | 8 => NalKind::Parameters,
            9..=12 => NalKind::Delimiter,
            _ => NalKind::Picture,
        },
        DLHW_CODEC_HEVC => match (first >> 1) & 0x3F {
            32..=34 => NalKind::Parameters,
            35..=38 => NalKind::Delimiter,
            _ => NalKind::Picture,
        },
        _ => return None,
    })
}

/// Split an Annex B stream at its start codes. The units are never empty.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = find_start(data).map(|i| &data[i + 3..]);
    std::iter::from_fn(move || {
        let current = rest?;
        let end = find_start(current);
        rest = end.map(|i| &current[i + 3..]);
        let mut unit = &current[..end.unwrap_or(current.len())];
        // Zeros before the next start code are padding. A unit never ends in one.
        while let [head @ .., 0] = unit {
            unit = head;
        }
        Some(unit)
    })
    .filter(|u| !u.is_empty())
}

fn find_start(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 2 < data.len() {
        // The third byte decides how far to skip.
        match data[i + 2] {
            0 => i += 1,
            1 if data[i] == 0 && data[i + 1] == 0 => return Some(i),
            _ => i += 3,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::VideoToolboxEncoder;

    /// A moving gradient with a bright square.
    fn picture(w: usize, h: usize, t: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let square = (x + w - t * 8 % w) % w < 64 && (100..164).contains(&y);
                let px = [(x * 200 / w) as u8, (y * 180 / h + 30) as u8, 60, 255];
                out.extend(if square { [40, 90, 230, 255] } else { px });
            }
        }
        out
    }

    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let sum: f64 = a.iter().zip(b).map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2)).sum();
        10.0 * (255.0f64.powi(2) / (sum / a.len() as f64).max(1e-6)).log10()
    }

    #[test]
    fn every_hardware_frame_comes_out_at_once_and_looks_right() {
        for codec in [DLHW_CODEC_H264, DLHW_CODEC_HEVC] {
            let mut decoder = UnifiedVideoDecoder::with_gpu(Some(Gpu));
            // 1080 is padded to 1088 in the stream. The size then changes, as with another monitor.
            for (w, h) in [(1920u32, 1080u32), (1280, 720)] {
                let mut encoder = VideoToolboxEncoder::new(codec, w, h, 30_000_000).expect("encoder");
                for t in 0..5 {
                    let source = picture(w as usize, h as usize, t);
                    let data = encoder.encode_bgra(&source, t == 0).expect("encoded");
                    let Some(DecodedPicture::Gpu(p)) = decoder.decode(&data) else {
                        panic!("codec {codec}: no picture for frame {t}");
                    };
                    assert_eq!((p.width(), p.height()), (w, h));
                    let quality = psnr(&source, &p.to_bgra().expect("pixels"));
                    assert!(quality > 30.0, "codec {codec}, frame {t}: {quality:.1} dB");
                }
            }
        }
    }

    #[test]
    fn damaged_or_foreign_data_gives_no_picture() {
        let mut decoder = UnifiedVideoDecoder::with_gpu(None);
        let mut encoder = VideoToolboxEncoder::new(DLHW_CODEC_H264, 640, 480, 5_000_000).expect("encoder");
        let source = picture(640, 480, 0);
        let good = encoder.encode_bgra(&source, true).expect("encoded");
        assert!(decoder.decode(&[]).is_none());
        assert!(decoder.decode(&good[..DLHW_HEADER]).is_none());
        let mut unknown = good.clone();
        unknown[4] = 9;
        assert!(decoder.decode(&unknown).is_none());
        let mut larger = good.clone();
        larger[6..8].copy_from_slice(&4000u16.to_le_bytes()); // claims more than there is
        assert!(decoder.decode(&larger).is_none());
        for cut in (20..good.len()).step_by(good.len() / 9) {
            let _ = decoder.decode(&good[..cut]);
        }
        assert!(decoder.decode(&good).is_some(), "recovers with the next keyframe");
    }

    #[test]
    fn annex_b_is_split_at_start_codes() {
        let data = [0, 0, 0, 1, 7, 1, 0, 0, 1, 8, 0, 0, 3, 1, 0, 0, 0, 1, 5];
        let units: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(units, [&[7, 1][..], &[8, 0, 0, 3, 1], &[5]]);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
    }
}
