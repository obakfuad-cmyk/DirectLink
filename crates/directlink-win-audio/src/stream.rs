//! Live system-audio capture (WASAPI loopback) and playback.
//!
//! Each side runs one thread that reopens the default device whenever it changes or fails, so
//! plugging in headphones mid-session does not end the sound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::codec::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_5MS, SAMPLE_RATE};
use crate::error::AudioError;
use crate::jitter::AdaptiveAudioJitterBuffer;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// 100 ns units.
const BUFFER_DURATION: i64 = 200_000;
/// Audio held back at the client to ride out network jitter.
const TARGET_LATENCY_FRAMES: usize = SAMPLE_RATE as usize * 30 / 1000;
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// Quieter than this is treated as silence and not sent.
const SILENCE_PEAK: f32 = 1e-4;

/// Stops its thread when dropped.
pub struct AudioThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioThread {
    fn spawn(
        name: &str,
        mut session: impl FnMut(&AtomicBool) -> Result<(), AudioError> + Send + 'static,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
            // SAFETY: COM is initialized once for this thread, which makes all the COM calls.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            while !flag.load(Ordering::Relaxed) {
                // Ok means the default device changed: reopen at once. An error (for example no
                // device at all) is retried more slowly.
                if session(&flag).is_err() {
                    for _ in 0..20 {
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Capture what this PC is playing. `on_packet` gets each encoded 5 ms packet with its sequence
/// number. Silence is skipped; the sequence number still advances only for sent packets.
pub fn start_loopback_capture(
    mut on_packet: impl FnMut(u32, Vec<u8>) + Send + 'static,
) -> std::io::Result<AudioThread> {
    let mut seq = 0u32;
    AudioThread::spawn("dl-audio-capture", move |stop| {
        let (client, device_id) = open_default_render(AUDCLNT_STREAMFLAGS_LOOPBACK)?;
        let mut codec = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS)?;
        let frame_len = FRAME_SAMPLES_5MS * CHANNELS;
        let mut pending: Vec<f32> = Vec::with_capacity(frame_len * 8);
        let mut silent_frames = 0u32;
        // SAFETY: `client` is initialized for shared loopback capture in 32-bit float stereo, so
        // each packet holds `frames * CHANNELS` floats until ReleaseBuffer.
        unsafe {
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            let mut checked = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                while capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let len = frames as usize * CHANNELS;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        pending.resize(pending.len() + len, 0.0);
                    } else {
                        pending.extend_from_slice(std::slice::from_raw_parts(data.cast(), len));
                    }
                    capture.ReleaseBuffer(frames)?;
                }
                let whole = pending.len() / frame_len * frame_len;
                for frame in pending[..whole].chunks_exact(frame_len) {
                    let silent = frame.iter().all(|s| s.abs() < SILENCE_PEAK);
                    silent_frames = if silent { silent_frames + 1 } else { 0 };
                    // Send a little silence first so that the tail of a sound is not cut off.
                    if silent_frames <= 10 {
                        on_packet(seq, codec.encode(frame)?);
                        seq = seq.wrapping_add(1);
                    }
                }
                pending.drain(..whole);
                if checked.elapsed() > DEVICE_CHECK {
                    checked = Instant::now();
                    if default_render_id()? != device_id {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            let _ = client.Stop();
        }
        Ok(())
    })
}

/// Plays received packets through the default output device.
pub struct AudioPlayer {
    buffer: Arc<Mutex<AdaptiveAudioJitterBuffer>>,
    decoder: LowDelayAudioCodec,
    next_seq: Option<u32>,
    muted: Arc<AtomicBool>,
    _thread: AudioThread,
}

impl AudioPlayer {
    pub fn start() -> Result<Self, AudioError> {
        let buffer = Arc::new(Mutex::new(AdaptiveAudioJitterBuffer::new(
            TARGET_LATENCY_FRAMES,
            CHANNELS,
        )));
        let muted = Arc::new(AtomicBool::new(false));
        let (source, mute) = (Arc::clone(&buffer), Arc::clone(&muted));
        let thread = AudioThread::spawn("dl-audio-playback", move |stop| {
            let (client, device_id) = open_default_render(0)?;
            // SAFETY: `client` is initialized for shared playback in 32-bit float stereo, so
            // GetBuffer(n) returns room for `n * CHANNELS` floats until ReleaseBuffer(n).
            unsafe {
                let render: IAudioRenderClient = client.GetService()?;
                let capacity = client.GetBufferSize()?;
                client.Start()?;
                let mut checked = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let free = capacity.saturating_sub(client.GetCurrentPadding()?);
                    if free > 0 {
                        let data = render.GetBuffer(free)?;
                        let out =
                            std::slice::from_raw_parts_mut(data.cast::<f32>(), free as usize * CHANNELS);
                        match source.lock() {
                            Ok(mut b) => {
                                b.pull_interleaved(out);
                            }
                            Err(_) => out.fill(0.0),
                        }
                        if mute.load(Ordering::Relaxed) {
                            out.fill(0.0);
                        }
                        render.ReleaseBuffer(free, 0)?;
                    }
                    if checked.elapsed() > DEVICE_CHECK {
                        checked = Instant::now();
                        if default_render_id()? != device_id {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(3));
                }
                let _ = client.Stop();
            }
            Ok(())
        })
        .map_err(|_| AudioError::InvalidFormat)?;
        Ok(Self {
            buffer,
            decoder: LowDelayAudioCodec::new(FRAME_SAMPLES_5MS)?,
            next_seq: None,
            muted,
            _thread: thread,
        })
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Queue a received packet. Short gaps are concealed, late packets are dropped.
    pub fn push(&mut self, seq: u32, packet: &[u8]) {
        let gap = self.next_seq.map_or(0, |n| seq.wrapping_sub(n) as i32);
        if gap < 0 && gap > -1000 {
            return;
        }
        let Ok(pcm) = self.decoder.decode(packet) else {
            return;
        };
        if let Ok(mut b) = self.buffer.lock() {
            if (1..=3).contains(&gap) {
                for _ in 0..gap {
                    b.push_interleaved(&self.decoder.conceal_loss());
                }
            }
            b.push_interleaved(&pcm);
        }
        self.next_seq = Some(seq.wrapping_add(1));
    }
}

fn open_default_render(extra_flags: u32) -> Result<(IAudioClient, String), AudioError> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 4,
        nBlockAlign: CHANNELS as u16 * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // SAFETY: COM is initialized on this thread and `format` outlives the call. AUTOCONVERTPCM
    // makes Windows resample to our format, whatever the device uses.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            extra_flags
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_DURATION,
            0,
            &format,
            None,
        )?;
        Ok((client, default_render_id()?))
    }
}

fn default_render_id() -> Result<String, AudioError> {
    // SAFETY: COM is initialized on this thread. The id string is freed after being copied.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let id = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)?
            .GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(text)
    }
}
