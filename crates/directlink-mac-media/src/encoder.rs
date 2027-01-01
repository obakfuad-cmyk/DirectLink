//! Hardware encoding to the `DLHW` format.

use std::ptr::{null, null_mut, NonNull};
use std::sync::{Arc, Mutex};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_High_AutoLevel, VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
};

use crate::decoder::{DLHW_CODEC_HEVC, MAGIC_DLHW};

const CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
const CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");

type Output = Mutex<Option<CFRetained<CMSampleBuffer>>>;

pub struct VideoToolboxEncoder {
    session: CFRetained<VTCompressionSession>,
    output: Arc<Output>,
    codec: u8,
    width: u32,
    height: u32,
    frame: i64,
    bits_per_second: i32,
}

// SAFETY: A session may be used from any thread, as long as it is one at a time.
unsafe impl Send for VideoToolboxEncoder {}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        // SAFETY: No callback runs after this returns, so `output` can go.
        unsafe { self.session.invalidate() };
    }
}

impl VideoToolboxEncoder {
    pub fn new(codec: u8, width: u32, height: u32, bits_per_second: i32) -> Option<Self> {
        let output: Arc<Output> = Arc::default();
        let kind = if codec == DLHW_CODEC_HEVC { CODEC_TYPE_HEVC } else { CODEC_TYPE_H264 };
        let mut session = null_mut();
        // SAFETY: `output` lives as long as the session, see `Drop`. The properties have values of
        // their documented types.
        unsafe {
            let status = VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kind,
                None,
                None,
                None,
                Some(on_frame),
                Arc::as_ptr(&output).cast_mut().cast(),
                NonNull::from(&mut session),
            );
            if status != 0 {
                return None;
            }
            let session = CFRetained::from_raw(NonNull::new(session)?);
            let set = |key: &CFString, value: &CFType| {
                let _ = VTSessionSetProperty(&session, key, Some(value));
            };
            set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true).as_ref());
            set(kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false).as_ref());
            set(kVTCompressionPropertyKey_AverageBitRate, CFNumber::new_i32(bits_per_second).as_ref());
            set(kVTCompressionPropertyKey_ExpectedFrameRate, CFNumber::new_i32(60).as_ref());
            // Complete pictures are large. They are sent only when a viewer needs one.
            set(kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(i32::MAX).as_ref());
            set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref());
            set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2.as_ref());
            set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref());
            if codec != DLHW_CODEC_HEVC {
                set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel.as_ref());
            }
            Some(Self { session, output, codec, width, height, frame: 0, bits_per_second })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_bitrate(&mut self, bits_per_second: i32) {
        if bits_per_second != self.bits_per_second {
            self.bits_per_second = bits_per_second;
            let value = CFNumber::new_i32(bits_per_second);
            // SAFETY: The property takes a number.
            unsafe {
                let _ = VTSessionSetProperty(&self.session, kVTCompressionPropertyKey_AverageBitRate, Some(value.as_ref()));
            }
        }
    }

    /// Encode one picture, including the `DLHW` header.
    pub fn encode_bgra(&mut self, bgra: &[u8], keyframe: bool) -> Option<Vec<u8>> {
        let image = nv12_buffer(bgra, self.width as usize, self.height as usize)?;
        self.encode_buffer(&image, keyframe)
    }

    /// The same for an NV12 picture of this encoder's size in video memory. The first picture has
    /// to be a keyframe.
    pub fn encode_buffer(&mut self, image: &CVPixelBuffer, keyframe: bool) -> Option<Vec<u8>> {
        if (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image)) != (self.width as usize, self.height as usize) {
            return None;
        }
        // SAFETY: The option has the documented type. The frame is complete, and its callback has
        // run, once `complete_frames` returns.
        let sample = unsafe {
            let options = CFDictionary::<CFString, CFType>::from_slices(
                &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                &[CFBoolean::new(keyframe).as_ref()],
            );
            let time = CMTime::new(self.frame, 60);
            self.frame += 1;
            let status = self.session.encode_frame(
                image,
                time,
                CMTime::new(1, 60),
                Some(options.as_opaque()),
                null_mut(),
                null_mut(),
            );
            if status != 0 || self.session.complete_frames(time) != 0 {
                return None;
            }
            self.output.lock().unwrap_or_else(|e| e.into_inner()).take()?
        };
        let mut out = MAGIC_DLHW.to_vec();
        out.extend([self.codec, u8::from(keyframe)]);
        out.extend((self.width as u16).to_le_bytes());
        out.extend((self.height as u16).to_le_bytes());
        out.extend([0, 0]);
        // SAFETY: The sample is complete. The copy is exactly as long as the data.
        unsafe {
            if keyframe {
                append_parameters(&mut out, self.codec, &*sample.format_description()?)?;
            }
            let block = sample.data_buffer()?;
            let mut data = vec![0u8; block.data_length()];
            if block.copy_data_bytes(0, data.len(), NonNull::new(data.as_mut_ptr())?.cast()) != 0 {
                return None;
            }
            let mut rest = data.as_slice();
            while let Some((length, tail)) = rest.split_first_chunk::<4>() {
                let (unit, tail) = tail.split_at_checked(u32::from_be_bytes(*length) as usize)?;
                out.extend([0, 0, 0, 1]);
                out.extend_from_slice(unit);
                rest = tail;
            }
        }
        Some(out)
    }
}

unsafe extern "C-unwind" fn on_frame(
    output: *mut std::ffi::c_void,
    _frame: *mut std::ffi::c_void,
    status: i32,
    _info: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if let (0, Some(sample)) = (status, NonNull::new(sample)) {
        // SAFETY: `output` belongs to the encoder, which outlives its session. The sample is only
        // lent to the callback, so it is retained here.
        unsafe {
            let output = &*output.cast::<Output>();
            *output.lock().unwrap_or_else(|e| e.into_inner()) = Some(CFRetained::retain(sample));
        }
    }
}

/// # Safety
/// `format` must describe video of the given codec.
unsafe fn append_parameters(out: &mut Vec<u8>, codec: u8, format: &CMFormatDescription) -> Option<()> {
    let (mut index, mut count) = (0, 1);
    while index < count {
        let (mut data, mut size) = (null(), 0);
        // SAFETY: The system fills in a pointer into `format`, valid as long as that is.
        unsafe {
            let status = if codec == DLHW_CODEC_HEVC {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, index, &mut data, &mut size, &mut count, null_mut())
            } else {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, &mut data, &mut size, &mut count, null_mut())
            };
            if status != 0 || data.is_null() {
                return None;
            }
            let unit = std::slice::from_raw_parts(data, size);
            let changed = (codec != DLHW_CODEC_HEVC).then(|| crate::sps::without_reordering(unit)).flatten();
            out.extend([0, 0, 0, 1]);
            out.extend_from_slice(changed.as_deref().unwrap_or(unit));
        }
        index += 1;
    }
    Some(())
}

fn nv12_buffer(bgra: &[u8], w: usize, h: usize) -> Option<CFRetained<CVPixelBuffer>> {
    if bgra.len() != w * h * 4 || w % 2 != 0 || h % 2 != 0 {
        return None;
    }
    let mut buffer = null_mut();
    // SAFETY: The buffer is created with this size and format, locked while it is written, and each
    // write stays within its planes.
    unsafe {
        let empty = CFDictionary::<CFString, CFType>::empty();
        let attributes = CFDictionary::<CFString, CFType>::from_slices(
            &[kCVPixelBufferIOSurfacePropertiesKey],
            &[empty.as_ref()],
        );
        let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        if CVPixelBufferCreate(None, w, h, format, Some(attributes.as_opaque()), NonNull::from(&mut buffer)) != 0 {
            return None;
        }
        let buffer = CFRetained::from_raw(NonNull::new(buffer)?);
        let flags = CVPixelBufferLockFlags(0);
        if CVPixelBufferLockBaseAddress(&buffer, flags) != 0 {
            return None;
        }
        let plane = |n| {
            (CVPixelBufferGetBaseAddressOfPlane(&buffer, n).cast::<u8>(), CVPixelBufferGetBytesPerRowOfPlane(&buffer, n))
        };
        let ((luma, luma_row), (chroma, chroma_row)) = (plane(0), plane(1));
        let yuv = |x: usize, y: usize| {
            let p = &bgra[(y * w + x) * 4..];
            let (b, g, r) = (f32::from(p[0]), f32::from(p[1]), f32::from(p[2]));
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (l, (b - l) / 1.8556, (r - l) / 1.5748)
        };
        for y in 0..h {
            for x in 0..w {
                *luma.add(y * luma_row + x) = (16.0 + yuv(x, y).0 * 219.0 / 255.0).round() as u8;
            }
        }
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let four = [yuv(x, y), yuv(x + 1, y), yuv(x, y + 1), yuv(x + 1, y + 1)];
                let (u, v) = four.iter().fold((0.0, 0.0), |s, p| (s.0 + p.1 / 4.0, s.1 + p.2 / 4.0));
                let out = chroma.add(y / 2 * chroma_row + x);
                *out = (128.0 + u * 224.0 / 255.0).round() as u8;
                *out.add(1) = (128.0 + v * 224.0 / 255.0).round() as u8;
            }
        }
        CVPixelBufferUnlockBaseAddress(&buffer, flags);
        Some(buffer)
    }
}
