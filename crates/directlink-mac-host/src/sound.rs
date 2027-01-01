//! Captures what the Mac plays, except for DirectLink's own sound.

use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use directlink_media::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_5MS, SAMPLE_RATE};
use objc2_core_audio_types::{kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_screen_capture_kit::{SCStreamConfiguration, SCStreamOutputType};

use crate::capture::Stream;

/// Silent packets sent before pausing, so that the last sound fades out at the other end.
const SILENT_PACKETS: u32 = 40;

/// How often to try again while sound cannot be captured.
const RETRY: Duration = Duration::from_secs(2);

/// Running capture. Stops when dropped.
pub struct SoundCapture {
    _stop: Sender<()>,
}

/// Passes on everything the Mac plays as numbered, encoded packets. Returns at once; sound begins
/// when the system is ready and the permission is there.
pub fn start_sound_capture(on_packet: impl FnMut(u32, Vec<u8>) + Send + 'static) -> Option<SoundCapture> {
    let packetizer = Arc::new(Mutex::new(Packetizer::new(on_packet)?));
    let (stop, stopped) = channel::<()>();
    std::thread::Builder::new()
        .name("dl-sound-capture".into())
        .spawn(move || {
            let mut stream: Option<Stream> = None;
            loop {
                if stream.as_ref().is_some_and(Stream::was_stopped_by_user) {
                    return;
                }
                if stream.as_ref().is_none_or(Stream::has_stopped) {
                    stream = start_stream(Arc::clone(&packetizer));
                }
                // Ends when the other side of the channel is dropped.
                if !matches!(stopped.recv_timeout(RETRY), Err(RecvTimeoutError::Timeout)) {
                    return;
                }
            }
        })
        .ok()?;
    Some(SoundCapture { _stop: stop })
}

fn start_stream<F: FnMut(u32, Vec<u8>) + Send + 'static>(packetizer: Arc<Mutex<Packetizer<F>>>) -> Option<Stream> {
    let display = crate::displays().first()?.id;
    let configure = |c: &SCStreamConfiguration| {
        // SAFETY: Plain setters with documented values. The picture is not used, so it is tiny.
        unsafe {
            c.setCapturesAudio(true);
            c.setExcludesCurrentProcessAudio(true);
            c.setSampleRate(SAMPLE_RATE as isize);
            c.setChannelCount(CHANNELS as isize);
            c.setWidth(2);
            c.setHeight(2);
            c.setMinimumFrameInterval(CMTime::new(10, 1));
        }
    };
    let handler = move |sample: &CMSampleBuffer| {
        if let (Some(pcm), Ok(mut p)) = (interleaved(sample), packetizer.lock()) {
            p.push(&pcm);
        }
    };
    Stream::start(display, SCStreamOutputType::Audio, configure, Box::new(handler))
}

/// The samples of a buffer, left and right in turn.
fn interleaved(sample: &CMSampleBuffer) -> Option<Vec<f32>> {
    // SAFETY: The sample is complete when it is delivered. The copy is as long as the data.
    let (data, planar) = unsafe {
        let format = sample.format_description()?;
        let format = CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref()?;
        let usable = format.mFormatFlags & kAudioFormatFlagIsFloat != 0
            && format.mBitsPerChannel == 32
            && format.mChannelsPerFrame as usize == CHANNELS
            && format.mSampleRate == f64::from(SAMPLE_RATE);
        if !usable {
            return None;
        }
        let block = sample.data_buffer()?;
        let mut data = vec![0f32; block.data_length() / size_of::<f32>()];
        let bytes = std::ptr::NonNull::new(data.as_mut_ptr())?.cast();
        if block.copy_data_bytes(0, data.len() * size_of::<f32>(), bytes) != 0 {
            return None;
        }
        (data, format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0)
    };
    Some(if planar { interleave(&data) } else { data })
}

/// From all of the left channel followed by all of the right one.
fn interleave(planar: &[f32]) -> Vec<f32> {
    let (left, right) = planar.split_at(planar.len() / CHANNELS);
    left.iter().zip(right).flat_map(|(l, r)| [*l, *r]).collect()
}

/// Cuts the sound into packets of 5 ms.
struct Packetizer<F> {
    codec: LowDelayAudioCodec,
    waiting: Vec<f32>,
    silent: u32,
    seq: u32,
    on_packet: F,
}

impl<F: FnMut(u32, Vec<u8>)> Packetizer<F> {
    fn new(on_packet: F) -> Option<Self> {
        let codec = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS).ok()?;
        Some(Self { codec, waiting: Vec::new(), silent: SILENT_PACKETS, seq: 0, on_packet })
    }

    fn push(&mut self, pcm: &[f32]) {
        self.waiting.extend_from_slice(pcm);
        let size = FRAME_SAMPLES_5MS * CHANNELS;
        let whole = self.waiting.len() / size * size;
        for frame in self.waiting[..whole].chunks_exact(size) {
            self.silent = if frame.iter().all(|s| *s == 0.0) { self.silent.saturating_add(1) } else { 0 };
            if self.silent > SILENT_PACKETS {
                continue;
            }
            if let Ok(packet) = self.codec.encode(frame) {
                (self.on_packet)(self.seq, packet);
                self.seq = self.seq.wrapping_add(1);
            }
        }
        self.waiting.drain(..whole);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_is_cut_into_packets_and_silence_is_not_sent() {
        let sent = std::cell::RefCell::new(Vec::new());
        let mut p = Packetizer::new(|seq, _| sent.borrow_mut().push(seq)).expect("codec");
        p.push(&vec![0.0; FRAME_SAMPLES_5MS * CHANNELS * 10]);
        assert!(sent.borrow().is_empty(), "silence at the start");
        for _ in 0..3 {
            p.push(&vec![0.1; FRAME_SAMPLES_5MS * CHANNELS * 3 / 2]);
        }
        assert_eq!(*sent.borrow(), [0, 1, 2, 3]);
        p.push(&vec![0.0; FRAME_SAMPLES_5MS * CHANNELS * 100]);
        assert!((44..=46).contains(&sent.borrow().len()), "{}", sent.borrow().len());
    }

    #[test]
    fn channels_are_interleaved() {
        assert_eq!(interleave(&[1.0, 2.0, 3.0, 4.0]), [1.0, 3.0, 2.0, 4.0]);
    }
}
