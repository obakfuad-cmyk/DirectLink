//! The parts of the Mac window that `winit` does not cover.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::mpsc::Sender;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSColor, NSEvent, NSEventMask, NSModalResponseOK, NSOpenPanel, NSView, NSWindow,
};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGColorSpace};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSSize, NSString};
use objc2_metal::{MTLCommandBuffer, MTLPixelFormat};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::metal::{Renderer, Scene};

const KEY_CAPS_LOCK: u16 = 0x39;

/// The view that `winit` made for the window.
fn view(window: &Window) -> Option<Retained<NSView>> {
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(h) = handle.as_raw() else { return None };
    // SAFETY: The pointer is a live NSView, which is retained here. `winit` windows are only used
    // on the main thread.
    unsafe { Retained::retain(h.ns_view.as_ptr().cast::<NSView>()) }
}

fn ns_window(window: &Window) -> Option<Retained<NSWindow>> {
    view(window)?.window()
}

/// The window's surface for Metal.
pub struct Surface {
    layer: Retained<CAMetalLayer>,
    size: (u32, u32),
}

impl Surface {
    pub fn new(window: &Window, renderer: &Renderer) -> Option<Self> {
        let view = view(window)?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(renderer.device()));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        // The system converts to the screen's own colours, which are stronger on recent Macs.
        // SAFETY: A constant of the system.
        layer.setColorspace(CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB })).as_deref());
        // Show a picture as soon as it is ready, without a queue that adds delay.
        layer.setDisplaySyncEnabled(false);
        layer.setOpaque(true);
        // Set before `wantsLayer`, so that the view uses this layer and not one of its own.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        let mut surface = Self { layer, size: (0, 0) };
        surface.resize(window);
        Some(surface)
    }

    pub fn resize(&mut self, window: &Window) {
        let size = window.inner_size();
        self.size = (size.width.max(1), size.height.max(1));
        self.layer.setContentsScale(window.scale_factor());
        self.layer.setDrawableSize(NSSize::new(f64::from(self.size.0), f64::from(self.size.1)));
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn show(&self, renderer: &mut Renderer, scene: &Scene) {
        // `None` when the window is not on screen.
        let Some(drawable) = self.layer.nextDrawable() else { return };
        if let Some(commands) = renderer.draw(&drawable.texture(), scene) {
            commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
            commands.commit();
        }
    }
}

/// Match the title bar to the content.
pub fn set_title_color(window: &Window, c: egui::Color32) {
    if let Some(w) = ns_window(window) {
        let [r, g, b, _] = c.to_array().map(|v| f64::from(v) / 255.0);
        w.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0)));
    }
}

/// Reports modifier keys as AppKit has them. `winit` does not report Caps Lock, and loses track of
/// left and right when a key is released while another app is in front.
pub struct ModifierWatch(Option<Retained<AnyObject>>);

pub enum ModifierEvent {
    /// Raw flags of the event.
    Flags(u64),
    CapsLock,
}

impl ModifierWatch {
    pub fn start(report: impl Fn(ModifierEvent) + 'static) -> Self {
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: AppKit passes a live event, and wants it back to go on with it.
            let e = unsafe { event.as_ref() };
            report(if e.keyCode() == KEY_CAPS_LOCK {
                ModifierEvent::CapsLock
            } else {
                ModifierEvent::Flags(e.modifierFlags().0 as u64)
            });
            event.as_ptr()
        });
        // SAFETY: The block returns the event it was given.
        Self(unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::FlagsChanged, &handler)
        })
    }
}

impl Drop for ModifierWatch {
    fn drop(&mut self) {
        if let Some(monitor) = self.0.take() {
            // SAFETY: It came from `addLocalMonitor…` and is removed once.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

/// Ask for files to send. They arrive on `chosen`, followed by a call to `wake`.
pub fn pick_files(window: &Window, chosen: Sender<Vec<PathBuf>>, wake: impl Fn() + 'static) {
    let (Some(mtm), Some(parent)) = (MainThreadMarker::new(), ns_window(window)) else { return };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setAllowsMultipleSelection(true);
    panel.setCanChooseDirectories(false);
    panel.setPrompt(Some(&NSString::from_str("Send")));
    let source = panel.clone();
    let done = RcBlock::new(move |response| {
        if response == NSModalResponseOK {
            let urls = source.URLs();
            let files = urls.iter().filter_map(|u| u.path()).map(|p| PathBuf::from(p.to_string()));
            let _ = chosen.send(files.collect());
            wake();
        }
    });
    panel.beginSheetModalForWindow_completionHandler(&parent, &done);
}

/// While this exists, the display stays on and the system does not slow the app down.
pub struct Awake(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Awake {
    pub fn new() -> Self {
        let options = NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleDisplaySleepDisabled;
        let reason = NSString::from_str("Showing another computer's screen");
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason))
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: The object came from `beginActivity…` and is ended once.
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}

/// Show a message and wait, for problems before the window exists.
pub fn fatal_message(text: &str) {
    if let Some(mtm) = MainThreadMarker::new() {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("DirectLink could not start"));
        alert.setInformativeText(&NSString::from_str(text));
        alert.runModal();
    }
}
