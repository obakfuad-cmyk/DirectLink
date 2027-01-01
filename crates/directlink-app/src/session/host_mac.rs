//! The Mac side of hosting: capture and encoding. The rest is in `directlink-mac-host`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub use directlink_mac_host::{
    cursor_shape, monitors, start_sound_capture, MacInputInjector as InputInjector, SoundCapture,
};
use directlink_mac_host::capture::Picture;
use directlink_mac_host::{display, displays, KeepAwake, ScreenCapture};
use directlink_mac_media::encoder::VideoToolboxEncoder;
use directlink_mac_media::DLHW_CODEC_H264;
use directlink_media::EncodedDctFrame;
use tokio::sync::mpsc;

use super::{EncodedPacket, StreamControl, TARGET_FPS};

/// How long to wait before trying again when a display cannot be captured.
const RETRY: Duration = Duration::from_secs(1);

pub fn capture_loop(control: &StreamControl, out: &mpsc::Sender<EncodedPacket>, synthetic: bool) {
    let interval = Duration::from_micros(1_000_000 / u64::from(TARGET_FPS));
    let _awake = (!synthetic).then(KeepAwake::new);
    let mut screen = Screen::default();
    let mut encoder: Option<VideoToolboxEncoder> = None;
    let mut last: Option<Picture> = None;
    let mut number = 0;

    while !control.stop.load(Ordering::Relaxed) && !out.is_closed() {
        // When the network is behind, wait before taking a picture so that the next one is fresh.
        // One dropped after encoding would break every one that follows it.
        if control.paused.load(Ordering::Relaxed) || out.capacity() == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let started = Instant::now();
        let bitrate = control.bitrate.load(Ordering::Relaxed).min(i32::MAX as u32) as i32;
        let mut keyframe = control.keyframe.swap(false, Ordering::AcqRel);
        let encode_started;
        let encoded = if synthetic {
            number += 1;
            let size = (640, 360);
            encode_started = Instant::now();
            encode(&mut encoder, size, bitrate, keyframe, |e, key| e.encode_bgra(&test_picture(size, number), key))
        } else {
            // Starting again would overrule the person at the Mac. Returning ends the session.
            if screen.capture.as_ref().is_some_and(ScreenCapture::was_stopped_by_user) {
                return;
            }
            let max = (control.max_w.load(Ordering::Relaxed), control.max_h.load(Ordering::Relaxed));
            if screen.select(control.monitor.load(Ordering::Relaxed), max) {
                last = None;
                keyframe = true;
            }
            // Short, so that requests for a complete picture are answered while the screen is still.
            let fresh = screen.next(interval);
            let is_new = fresh.is_some();
            last = fresh.or(last);
            encode_started = Instant::now();
            match &last {
                Some(p) if is_new || keyframe => {
                    encode(&mut encoder, p.size(), bitrate, keyframe, |e, key| e.encode_buffer(p.buffer(), key))
                }
                _ => {
                    if keyframe {
                        control.keyframe.store(true, Ordering::Release); // nothing captured yet
                    }
                    continue;
                }
            }
        };
        let Some(frame) = encoded else {
            // What was not sent is missing from the next picture, so that one has to be complete.
            control.keyframe.store(true, Ordering::Release);
            std::thread::sleep(interval);
            continue;
        };
        let packet = EncodedPacket {
            frame,
            codec: "VideoToolbox H.264".into(),
            capture_ms: encode_started.duration_since(started).as_secs_f32() * 1000.0,
            encode_ms: encode_started.elapsed().as_secs_f32() * 1000.0,
        };
        if out.blocking_send(packet).is_err() {
            break;
        }
        if let Some(rest) = interval.checked_sub(started.elapsed()).filter(|_| synthetic) {
            std::thread::sleep(rest);
        }
    }
}

/// Encode with an encoder of the right size, making one if needed.
fn encode(
    encoder: &mut Option<VideoToolboxEncoder>,
    (width, height): (u32, u32),
    bitrate: i32,
    keyframe: bool,
    run: impl FnOnce(&mut VideoToolboxEncoder, bool) -> Option<Vec<u8>>,
) -> Option<EncodedDctFrame> {
    let fresh = encoder.as_ref().is_none_or(|e| e.size() != (width, height));
    if fresh {
        *encoder = VideoToolboxEncoder::new(DLHW_CODEC_H264, width, height, bitrate);
    }
    let e = encoder.as_mut()?;
    e.set_bitrate(bitrate);
    let is_keyframe = keyframe || fresh;
    let Some(bytes) = run(e, is_keyframe) else {
        *encoder = None;
        return None;
    };
    Some(EncodedDctFrame { width, height, is_keyframe, changed_tiles: 0, bytes })
}

/// The display being captured.
#[derive(Default)]
struct Screen {
    capture: Option<ScreenCapture>,
    wanted: Option<(u32, (u32, u32))>,
    checked: Option<Instant>,
    request: (u8, (u32, u32)),
}

impl Screen {
    /// Returns true if pictures come from a new capture from here on.
    fn select(&mut self, monitor: u8, max: (u32, u32)) -> bool {
        // Displays can be unplugged or change their resolution, which takes a moment to look up.
        let stopped = self.capture.as_ref().is_none_or(ScreenCapture::has_stopped);
        let due = self.checked.is_none_or(|t| t.elapsed() > RETRY);
        if !due && self.request == (monitor, max) {
            return false;
        }
        self.request = (monitor, max);
        self.checked = Some(Instant::now());
        let list = displays();
        let wanted = list.get(usize::from(monitor)).or(list.first()).map(|d| (d.id, display::fit(d.pixels, max)));
        if wanted == self.wanted && !stopped {
            return false;
        }
        self.capture = None; // ends the old one first
        self.capture = wanted.and_then(|(id, size)| ScreenCapture::start(id, size, TARGET_FPS));
        self.wanted = wanted;
        self.capture.is_some()
    }

    fn next(&self, timeout: Duration) -> Option<Picture> {
        match &self.capture {
            Some(c) => c.next(timeout),
            None => {
                std::thread::sleep(timeout);
                None
            }
        }
    }
}

/// BGRA stripes that move a little with each picture. For tests.
fn test_picture((w, h): (u32, u32), number: u32) -> Vec<u8> {
    (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| [(x + number * 2) as u8, (y / 2) as u8, if x < w / 2 { 200 } else { 40 }, 255]))
        .collect()
}
