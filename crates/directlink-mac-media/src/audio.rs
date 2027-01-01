//! Plays received sound through the Mac's output device.
//!
//! The system's "default output" unit converts to the device's sample rate and follows the user
//! when they switch to headphones, so there is nothing to reopen.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use directlink_media::{
    AdaptiveAudioJitterBuffer, AudioError, LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_5MS, SAMPLE_RATE,
};
use objc2_audio_toolbox::{
    kAudioUnitManufacturer_Apple, kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat,
    kAudioUnitScope_Input, kAudioUnitSubType_DefaultOutput, kAudioUnitType_Output,
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext,
    AudioComponentInstanceDispose, AudioComponentInstanceNew, AudioOutputUnitStart,
    AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRenderActionFlags,
    AudioUnitSetProperty, AudioUnitUninitialize,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};

/// Audio held back to ride out network jitter, as on Windows.
const TARGET_LATENCY_FRAMES: usize = SAMPLE_RATE as usize * 30 / 1000;

struct Source {
    buffer: Mutex<AdaptiveAudioJitterBuffer>,
    muted: AtomicBool,
}

pub struct AudioPlayer {
    unit: AudioUnit,
    /// The unit holds a pointer to this, so it is dropped after the unit, see `Drop`.
    source: Box<Source>,
    decoder: LowDelayAudioCodec,
    next_seq: Option<u32>,
}

// SAFETY: Audio units may be used from any thread. `Source` is shared through its own locks.
unsafe impl Send for AudioPlayer {}

impl AudioPlayer {
    pub fn start() -> Result<Self, AudioError> {
        let source = Box::new(Source {
            buffer: Mutex::new(AdaptiveAudioJitterBuffer::new(TARGET_LATENCY_FRAMES, CHANNELS)),
            muted: AtomicBool::new(false),
        });
        let mut description = AudioComponentDescription {
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_DefaultOutput,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        };
        let mut unit: AudioUnit = null_mut();
        // SAFETY: `description` and `unit` are valid for the calls.
        unsafe {
            let component = AudioComponentFindNext(null_mut(), NonNull::from(&mut description));
            if component.is_null() || AudioComponentInstanceNew(component, NonNull::from(&mut unit)) != 0 {
                return Err(AudioError::InvalidFormat);
            }
        }
        // From here on, dropping the player cleans up.
        let player =
            Self { unit, source, decoder: LowDelayAudioCodec::new(FRAME_SAMPLES_5MS)?, next_seq: None };
        let frame_bytes = (CHANNELS * size_of::<f32>()) as u32;
        let format = AudioStreamBasicDescription {
            mSampleRate: f64::from(SAMPLE_RATE),
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: frame_bytes,
            mFramesPerPacket: 1,
            mBytesPerFrame: frame_bytes,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let callback = AURenderCallbackStruct {
            inputProc: Some(render),
            inputProcRefCon: (&raw const *player.source).cast_mut().cast(),
        };
        // SAFETY: Each property is given its documented type and size. `source` outlives the unit.
        let ok = unsafe {
            let set = |id, data: *const c_void, size| {
                AudioUnitSetProperty(unit, id, kAudioUnitScope_Input, 0, data, size as u32) == 0
            };
            set(kAudioUnitProperty_StreamFormat, (&raw const format).cast(), size_of_val(&format))
                && set(kAudioUnitProperty_SetRenderCallback, (&raw const callback).cast(), size_of_val(&callback))
                && AudioUnitInitialize(unit) == 0
                && AudioOutputUnitStart(unit) == 0
        };
        if ok { Ok(player) } else { Err(AudioError::InvalidFormat) }
    }

    pub fn set_muted(&self, muted: bool) {
        self.source.muted.store(muted, Ordering::Relaxed);
    }

    /// Queue a received packet. Short gaps are concealed, late packets are dropped.
    pub fn push(&mut self, seq: u32, packet: &[u8]) {
        let gap = self.next_seq.map_or(0, |n| seq.wrapping_sub(n) as i32);
        if gap < 0 && gap > -1000 {
            return;
        }
        let concealed: Vec<Vec<f32>> = if (1..=3).contains(&gap) {
            (0..gap).map(|_| self.decoder.conceal_loss()).collect()
        } else {
            Vec::new()
        };
        let Ok(pcm) = self.decoder.decode(packet) else { return };
        if let Ok(mut b) = self.source.buffer.lock() {
            for frame in &concealed {
                b.push_interleaved(frame);
            }
            b.push_interleaved(&pcm);
        }
        self.next_seq = Some(seq.wrapping_add(1));
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        // SAFETY: Ends the callbacks before `source` is freed. The unit is not used afterwards.
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

/// Called by the system whenever it needs more sound.
unsafe extern "C-unwind" fn render(
    source: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _time: NonNull<AudioTimeStamp>,
    _bus: u32,
    _frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `source` is the box in `AudioPlayer`. With interleaved floats there is one buffer,
    // whose size the system states in bytes.
    unsafe {
        let source = source.cast::<Source>().as_ref();
        let Some(list) = data.as_mut() else { return 0 };
        let buffer = &mut list.mBuffers[0];
        if buffer.mData.is_null() {
            return 0;
        }
        let out = std::slice::from_raw_parts_mut(
            buffer.mData.cast::<f32>(),
            buffer.mDataByteSize as usize / size_of::<f32>(),
        );
        match source.buffer.lock() {
            Ok(mut b) => {
                b.pull_interleaved(out);
            }
            Err(_) => out.fill(0.0),
        }
        if source.muted.load(Ordering::Relaxed) {
            out.fill(0.0);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Plays at zero volume, so nothing is heard. Passes without a sound device.
    #[test]
    fn the_device_takes_what_is_queued() {
        let Ok(mut player) = AudioPlayer::start() else { return };
        player.set_muted(true);
        let mut encoder = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS).expect("encoder");
        let packet = encoder.encode(&[0.1; FRAME_SAMPLES_5MS * CHANNELS]).expect("packet");
        for seq in 0..10 {
            player.push(seq, &packet);
        }
        let queued = || player.source.buffer.lock().expect("buffer").buffered_frames();
        for _ in 0..100 {
            if queued() < 5 * FRAME_SAMPLES_5MS {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("still {} frames queued", queued());
    }
}
