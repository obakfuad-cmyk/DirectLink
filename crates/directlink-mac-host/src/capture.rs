//! Captures a display with ScreenCaptureKit, straight into video memory.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{kCGColorSpaceSRGB, CGDirectDisplayID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType,
};

/// `SCStreamErrorUserStopped`: someone chose "Stop Sharing" in the menu bar.
const USER_STOPPED: isize = -3817;
const RUNNING: u8 = 0;
const STOPPED: u8 = 1;
const STOPPED_BY_USER: u8 = 2;
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// A picture in video memory.
#[derive(Clone)]
pub struct Picture(CFRetained<CVPixelBuffer>);

// SAFETY: The buffer is only read after the system hands it over, and its reference count is atomic.
unsafe impl Send for Picture {}
// SAFETY: As above.
unsafe impl Sync for Picture {}

impl Picture {
    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.0
    }

    pub fn size(&self) -> (u32, u32) {
        (CVPixelBufferGetWidth(&self.0) as u32, CVPixelBufferGetHeight(&self.0) as u32)
    }
}

pub(crate) type Handler = Box<dyn Fn(&CMSampleBuffer) + Send + Sync>;

pub(crate) struct ReceiverState {
    handler: Handler,
    stopped: Arc<AtomicU8>,
}

define_class!(
    // SAFETY: NSObject has no rules for subclasses, and the class has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "DirectLinkStreamReceiver"]
    #[ivars = ReceiverState]
    pub(crate) struct Receiver;

    // SAFETY: NSObjectProtocol has no rules of its own.
    unsafe impl NSObjectProtocol for Receiver {}

    // SAFETY: The signature is the documented one.
    unsafe impl SCStreamOutput for Receiver {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, _kind: SCStreamOutputType) {
            (self.ivars().handler)(sample);
        }
    }

    // SAFETY: The signature is the documented one.
    unsafe impl SCStreamDelegate for Receiver {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            let why = if error.code() == USER_STOPPED { STOPPED_BY_USER } else { STOPPED };
            self.ivars().stopped.store(why, Ordering::Release);
        }
    }
);

/// A running ScreenCaptureKit stream. Stops when dropped.
pub(crate) struct Stream {
    stream: Retained<SCStream>,
    _receiver: Retained<Receiver>,
    stopped: Arc<AtomicU8>,
}

// SAFETY: ScreenCaptureKit objects may be used from any thread.
unsafe impl Send for Stream {}

impl Stream {
    /// Blocks until the stream runs. `None` without permission or if the display is gone.
    pub(crate) fn start(
        display: CGDirectDisplayID,
        kind: SCStreamOutputType,
        configure: impl FnOnce(&SCStreamConfiguration),
        handler: Handler,
    ) -> Option<Self> {
        // Without this check macOS would put a question on screen each time.
        if !crate::permissions::can_record_screen() {
            return None;
        }
        let display = find_display(display)?;
        let stopped = Arc::new(AtomicU8::new(RUNNING));
        let state = ReceiverState { handler, stopped: Arc::clone(&stopped) };
        // SAFETY: Documented initializers and setters, with live objects. The queue and the
        // receiver are retained by the stream, and the receiver by this struct as well.
        unsafe {
            let receiver: Retained<Receiver> = msg_send![super(Receiver::alloc().set_ivars(state)), init];
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            );
            let configuration = SCStreamConfiguration::new();
            configure(&configuration);
            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &configuration,
                Some(ProtocolObject::from_ref(&*receiver)),
            );
            let queue = DispatchQueue::new("DirectLink capture", DispatchQueueAttr::SERIAL);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*receiver), kind, Some(&queue))
                .ok()?;
            let (tx, rx) = channel();
            let started = RcBlock::new(move |error: *mut NSError| {
                let _ = tx.send(error.is_null());
            });
            // Made first, so that the stream is stopped even if the answer comes too late.
            let this = Self { stream, _receiver: receiver, stopped };
            this.stream.startCaptureWithCompletionHandler(Some(&started));
            rx.recv_timeout(START_TIMEOUT).unwrap_or(false).then_some(this)
        }
    }

    pub(crate) fn has_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) != RUNNING
    }

    pub(crate) fn was_stopped_by_user(&self) -> bool {
        self.stopped.load(Ordering::Acquire) == STOPPED_BY_USER
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: Stopping twice, or a stream that never ran, only gives an error.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

struct Found(Option<Retained<SCDisplay>>);
// SAFETY: An immutable description that is handed from the system's thread to ours.
unsafe impl Send for Found {}

fn find_display(id: CGDirectDisplayID) -> Option<Retained<SCDisplay>> {
    let (tx, rx) = channel();
    let found = RcBlock::new(move |content: *mut SCShareableContent, _error: *mut NSError| {
        // SAFETY: The system passes a live object or null.
        let display = unsafe {
            content.as_ref().and_then(|c| c.displays().iter().find(|d| d.displayID() == id))
        };
        let _ = tx.send(Found(display));
    });
    // SAFETY: The block matches the documented signature.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&found) };
    rx.recv_timeout(START_TIMEOUT).ok()?.0
}

#[derive(Default)]
struct Latest {
    picture: Mutex<Option<Picture>>,
    arrived: Condvar,
}

/// Captures one display. Only the newest picture is kept.
pub struct ScreenCapture {
    stream: Stream,
    latest: Arc<Latest>,
}

impl ScreenCapture {
    /// Pictures of the given size, without the pointer, which the viewer draws itself.
    pub fn start(display: CGDirectDisplayID, (width, height): (u32, u32), fps: u32) -> Option<Self> {
        let latest = Arc::new(Latest::default());
        let target = Arc::clone(&latest);
        let configure = |c: &SCStreamConfiguration| {
            // SAFETY: Plain setters with documented values.
            unsafe {
                c.setWidth(width as usize);
                c.setHeight(height as usize);
                c.setMinimumFrameInterval(CMTime::new(1, fps as i32));
                c.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
                c.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
                c.setColorSpaceName(kCGColorSpaceSRGB);
                c.setShowsCursor(false);
                // One being captured, one waiting, one being encoded and the last one, kept for
                // when a viewer asks for a complete picture.
                c.setQueueDepth(5);
            }
        };
        let handler = move |sample: &CMSampleBuffer| {
            // While nothing changes on screen, samples come without a picture.
            // SAFETY: The sample is complete when it is delivered.
            let Some(image) = (unsafe { sample.image_buffer() }) else { return };
            *target.picture.lock().unwrap_or_else(|e| e.into_inner()) = Some(Picture(image));
            target.arrived.notify_one();
        };
        let stream = Stream::start(display, SCStreamOutputType::Screen, configure, Box::new(handler))?;
        Some(Self { stream, latest })
    }

    /// Wait for a picture that was not returned before.
    pub fn next(&self, timeout: Duration) -> Option<Picture> {
        let slot = self.latest.picture.lock().unwrap_or_else(|e| e.into_inner());
        let (mut slot, _) = self
            .latest
            .arrived
            .wait_timeout_while(slot, timeout, |p| p.is_none())
            .unwrap_or_else(|e| e.into_inner());
        slot.take()
    }

    /// The system ended it, for example because the display was unplugged.
    pub fn has_stopped(&self) -> bool {
        self.stream.has_stopped()
    }

    /// Someone at the Mac chose "Stop Sharing" in the menu bar.
    pub fn was_stopped_by_user(&self) -> bool {
        self.stream.was_stopped_by_user()
    }
}
