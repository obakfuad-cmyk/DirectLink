//! The Windows side of hosting: capture, encoding, sound, pointer shape and input.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub use directlink_win_audio::AudioThread as SoundCapture;
use directlink_win_capture::{enumerate_dxgi_monitors, CapturedBgraFrame, DesktopFrame, HybridDesktopCapturer};
use directlink_win_codec::{picture_to_bgra, EncodedDctFrame, MfHardwareEncoder, RealtimeDctCodec};
pub use directlink_win_input::WindowsInputInjector as InputInjector;
use directlink_proto::MonitorDescriptor;
use tokio::sync::mpsc;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS,
    IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
    IDC_SIZEWE, IDC_UPARROW, IDC_WAIT,
};

use super::{EncodedPacket, StreamControl, TARGET_FPS};

/// System cursors whose shape is mirrored to the client. The index is sent over the wire.
pub const CURSOR_SHAPES: [windows::core::PCWSTR; 14] = [
    IDC_ARROW,
    IDC_IBEAM,
    IDC_WAIT,
    IDC_CROSS,
    IDC_UPARROW,
    IDC_SIZENWSE,
    IDC_SIZENESW,
    IDC_SIZEWE,
    IDC_SIZENS,
    IDC_SIZEALL,
    IDC_NO,
    IDC_HAND,
    IDC_APPSTARTING,
    IDC_HELP,
];

/// The screens of this PC, or `None` if they could not be listed.
pub fn monitors() -> Option<Vec<MonitorDescriptor>> {
    enumerate_dxgi_monitors().ok()
}

/// Passes on everything this PC plays as numbered, encoded packets.
pub fn start_sound_capture(on_packet: impl FnMut(u32, Vec<u8>) + Send + 'static) -> Option<SoundCapture> {
    directlink_win_audio::start_loopback_capture(on_packet).ok()
}

/// Index in `CURSOR_SHAPES` of the pointer on screen, and whether it is visible.
pub fn cursor_shape() -> Option<(u8, bool)> {
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is set. System cursors are shared and must not be freed.
    unsafe {
        GetCursorInfo(&mut info).ok()?;
        let index = CURSOR_SHAPES
            .iter()
            .position(|&id| LoadCursorW(None, id).is_ok_and(|c| c == info.hCursor));
        // An application's own cursor is shown as an arrow.
        Some((index.unwrap_or(0) as u8, info.flags == CURSOR_SHOWING))
    }
}

/// Turns sleeping displays on and keeps them on. Windows draws nothing while they are off, so an
/// unattended PC would otherwise show a frozen picture.
struct KeepAwake;

impl KeepAwake {
    fn new() -> Self {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
        };
        // Only input turns a display back on, so move the pointer one step and back.
        let step = |dx| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
        };
        // SAFETY: Plain calls with valid, correctly sized arguments.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            SendInput(&[step(1), step(-1)], std::mem::size_of::<INPUT>() as i32);
        }
        Self
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
        // SAFETY: Clears this thread's request.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

pub fn capture_loop(control: &StreamControl, out: &mpsc::Sender<EncodedPacket>, synthetic: bool) {
    // SAFETY: Balanced with timeEndPeriod below.
    unsafe {
        let _ = windows::Win32::Media::timeBeginPeriod(1);
    }
    let interval = Duration::from_micros(1_000_000 / u64::from(TARGET_FPS));
    let _awake = (!synthetic).then(KeepAwake::new);
    let mut capturer =
        (!synthetic).then(|| HybridDesktopCapturer::new(control.monitor.load(Ordering::Relaxed)));
    let mut encoder = Encoder::new(!synthetic);
    let mut last: Option<DesktopFrame> = None;
    let mut number = 0u64;

    while !control.stop.load(Ordering::Relaxed) && !out.is_closed() {
        let started = Instant::now();
        // When the network is behind, wait before capturing so that the next frame is fresh. A
        // frame dropped after encoding would break every frame that follows it.
        if control.paused.load(Ordering::Relaxed) || out.capacity() == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let (max_w, max_h) =
            (control.max_w.load(Ordering::Relaxed), control.max_h.load(Ordering::Relaxed));
        let mut keyframe = control.keyframe.swap(false, Ordering::AcqRel);
        let fresh = match &mut capturer {
            Some(cap) => {
                let wanted = control.monitor.load(Ordering::Relaxed);
                if cap.monitor_id() != wanted {
                    cap.set_monitor(wanted);
                    last = None;
                    keyframe = true;
                }
                cap.acquire_frame(16, max_w, max_h, encoder.gpu_input)
            }
            None => {
                number += 1;
                Some(DesktopFrame::Cpu(CapturedBgraFrame::synthetic_test_pattern(640, 360, number)))
            }
        };
        let capture_ms = started.elapsed().as_secs_f32() * 1000.0;
        let is_new = fresh.is_some();
        if let Some(f) = fresh {
            let old = last.replace(f);
            if let (Some(cap), Some(DesktopFrame::Cpu(old))) = (&mut capturer, old) {
                cap.recycle(old.bgra);
            }
        }

        let encode_started = Instant::now();
        let quality = control.quality.load(Ordering::Relaxed);
        let encoded = match &last {
            Some(f) if is_new || keyframe => {
                encoder.encode(f, control.bitrate.load(Ordering::Relaxed), quality, keyframe)
            }
            None if keyframe => {
                control.keyframe.store(true, Ordering::Release); // nothing captured yet
                None
            }
            _ => encoder.poll(quality),
        };
        if let Some(frame) = encoded {
            let packet = EncodedPacket {
                frame,
                codec: encoder.label(),
                capture_ms,
                encode_ms: encode_started.elapsed().as_secs_f32() * 1000.0,
            };
            if out.blocking_send(packet).is_err() {
                break;
            }
        }
        if let Some(rest) = interval.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    // SAFETY: Matches timeBeginPeriod above.
    unsafe {
        let _ = windows::Win32::Media::timeEndPeriod(1);
    }
}

/// GPU encoder with the software codec as fallback.
struct Encoder {
    hw: Option<MfHardwareEncoder>,
    hw_failures: u8,
    /// Take pictures straight from video memory. Cleared when the GPU showing the desktop cannot encode.
    gpu_input: bool,
    sw: RealtimeDctCodec,
    /// The next software frame starts a new chain.
    sw_restart: bool,
}

impl Encoder {
    /// After this many failures the software codec is used for the rest of the session.
    const MAX_FAILURES: u8 = 3;

    fn new(allow_hw: bool) -> Self {
        Self {
            hw: None,
            hw_failures: if allow_hw { 0 } else { Self::MAX_FAILURES },
            gpu_input: allow_hw,
            sw: RealtimeDctCodec::new(),
            sw_restart: true,
        }
    }

    fn encode(
        &mut self,
        frame: &DesktopFrame,
        bitrate: u32,
        quality: u8,
        keyframe: bool,
    ) -> Option<EncodedDctFrame> {
        let picture = match frame {
            DesktopFrame::Cpu(f) => return self.encode_bgra(f.width, f.height, &f.bgra, bitrate, quality, keyframe),
            DesktopFrame::Gpu(p) => p,
        };
        if self.gpu_input {
            // Another monitor can mean another GPU, and then a new encoder.
            let fresh = !self.hw.as_ref().is_some_and(|hw| hw.accepts(picture));
            if fresh {
                self.hw = None;
                self.hw = MfHardwareEncoder::new_on(picture.gpu(), picture.width(), picture.height(), TARGET_FPS, bitrate).ok();
            }
            if let Some(hw) = &mut self.hw {
                if !fresh {
                    hw.set_bitrate_bps(bitrate);
                }
                if let Ok(out) = hw.encode_picture(picture, keyframe || fresh, quality) {
                    self.sw_restart = true;
                    return out;
                }
            }
            self.hw = None;
            self.gpu_input = false;
        }
        let mut bgra = Vec::new();
        if !picture_to_bgra(picture, &mut bgra) {
            return None;
        }
        self.encode_bgra(picture.width(), picture.height(), &bgra, bitrate, quality, keyframe)
    }

    /// Encode a picture from main memory.
    fn encode_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        bitrate: u32,
        quality: u8,
        keyframe: bool,
    ) -> Option<EncodedDctFrame> {
        while self.hw_failures < Self::MAX_FAILURES {
            let fresh = self.hw.is_none();
            if fresh {
                self.hw = MfHardwareEncoder::new(width, height, TARGET_FPS, bitrate).ok();
            }
            if let Some(hw) = &mut self.hw {
                if !fresh {
                    hw.set_bitrate_bps(bitrate);
                }
                if let Ok(out) = hw.encode_bgra(width, height, bgra, keyframe || fresh, quality) {
                    self.sw_restart = true;
                    return out;
                }
            }
            self.hw = None;
            self.hw_failures += 1;
        }
        let key = keyframe || std::mem::take(&mut self.sw_restart);
        self.sw.encode_bgra(width, height, bgra, key, quality)
    }

    /// A frame the GPU finished late.
    fn poll(&mut self, quality: u8) -> Option<EncodedDctFrame> {
        self.hw.as_mut()?.poll_output(quality).ok().flatten()
    }

    fn label(&self) -> String {
        self.hw.as_ref().map_or_else(|| "Software".into(), |h| h.encoder_label().to_owned())
    }
}
