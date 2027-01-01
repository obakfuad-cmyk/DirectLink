//! The parts of the Mac window that `winit` does not cover.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null_mut, NonNull};
use std::sync::mpsc::Sender;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSApplication, NSColor, NSEvent, NSEventMask, NSImage, NSMenu, NSMenuItem, NSModalPanelWindowLevel,
    NSModalResponseOK, NSOpenPanel, NSStatusBar, NSStatusItem, NSVariableStatusItemLength, NSView, NSWindow,
};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGColorSpace};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSSize, NSString};
use objc2_metal::{MTLCommandBuffer, MTLPixelFormat};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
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

/// Ask for files to send to a viewer, who may be the one answering. Works without our window.
pub fn pick_files_for(conn: u64, chosen: Sender<(u64, Vec<PathBuf>)>, wake: impl Fn() + 'static) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setAllowsMultipleSelection(true);
    panel.setCanChooseDirectories(false);
    panel.setPrompt(Some(&NSString::from_str("Send")));
    panel.setLevel(NSModalPanelWindowLevel);
    let source = panel.clone();
    let done = RcBlock::new(move |response| {
        let urls = source.URLs();
        let files = urls.iter().filter_map(|u| u.path()).map(|p| PathBuf::from(p.to_string()));
        let files = if response == NSModalResponseOK { files.collect() } else { Vec::new() };
        let _ = chosen.send((conn, files));
        wake();
    });
    NSApplication::sharedApplication(mtm).activate();
    panel.beginWithCompletionHandler(&done);
}

/// Hide the app, as with ⌘H. Its Dock icon and the menu bar item bring it back.
pub fn hide_app() {
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm).hide(None);
    }
}

pub fn show_app() {
    if let Some(mtm) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(mtm);
        app.unhide(None);
        app.activate();
    }
}

/// Open a page of System Settings under "Privacy & Security".
pub fn open_privacy_settings(page: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{page}");
    let _ = std::process::Command::new("/usr/bin/open").arg(url).status();
}

/// Whether the app opens when the user logs in.
pub fn opens_at_login() -> bool {
    // SAFETY: Plain calls without arguments.
    unsafe { SMAppService::mainAppService().status() == SMAppServiceStatus::Enabled }
}

pub fn set_opens_at_login(on: bool) -> Result<(), String> {
    // SAFETY: As above.
    let result = unsafe {
        let service = SMAppService::mainAppService();
        if on { service.registerAndReturnError() } else { service.unregisterAndReturnError() }
    };
    result.map_err(|e| e.localizedDescription().to_string())
}

/// What was chosen outside of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuChoice {
    Open,
    StopSharing,
    /// The shortcut that cuts everyone off, ⌃⌥⇧⌫.
    Panic,
}

type Choose = Box<dyn Fn(MenuChoice)>;

define_class!(
    // SAFETY: NSObject has no rules for subclasses, and the class has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DirectLinkMenuTarget"]
    #[ivars = Choose]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(openWindow:))]
        fn open_window(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(MenuChoice::Open);
        }

        #[unsafe(method(stopSharing:))]
        fn stop_sharing(&self, _sender: Option<&AnyObject>) {
            (self.ivars())(MenuChoice::StopSharing);
        }
    }
);

/// The item in the menu bar while this Mac is shared.
pub struct StatusItem {
    item: Retained<NSStatusItem>,
    _target: Retained<MenuTarget>,
}

impl StatusItem {
    pub fn new(choose: impl Fn(MenuChoice) + 'static) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let title = NSString::from_str("DirectLink is sharing this Mac");
        if let Some(button) = item.button(mtm) {
            let symbol = NSString::from_str("rectangle.on.rectangle");
            button.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&symbol, Some(&title)).as_deref());
            button.setToolTip(Some(&title));
        }
        let menu = NSMenu::new(mtm);
        let none = NSString::new();
        // SAFETY: The selectors are methods of the targets they are given. The target is kept
        // alive by `StatusItem`, because menu items do not retain theirs.
        let target = unsafe {
            let target = MenuTarget::alloc(mtm).set_ivars(Box::new(choose) as Choose);
            let target: Retained<MenuTarget> = msg_send![super(target), init];
            let add = |title: &str, action: Sel| {
                menu.addItemWithTitle_action_keyEquivalent(&NSString::from_str(title), Some(action), &none)
            };
            add("Open DirectLink", sel!(openWindow:)).setTarget(Some(&target));
            add("Stop Sharing This Mac", sel!(stopSharing:)).setTarget(Some(&target));
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            add("Quit DirectLink", sel!(terminate:)).setTarget(Some(&NSApplication::sharedApplication(mtm)));
            target
        };
        item.setMenu(Some(&menu));
        Some(Self { item, _target: target })
    }
}

impl Drop for StatusItem {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

#[repr(C)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HotKeyId {
    signature: u32,
    id: u32,
}

// Hot keys work in every app and need no permission. Only this old interface offers them.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
        count: usize,
        types: *const EventTypeSpec,
        data: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn RemoveEventHandler(handler: *mut c_void) -> i32;
    fn RegisterEventHotKey(
        key: u32,
        modifiers: u32,
        id: HotKeyId,
        target: *mut c_void,
        options: u32,
        out: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key: *mut c_void) -> i32;
}

/// Reports ⌃⌥⇧⌫, whichever app is in front.
pub struct PanicKey {
    hot_key: *mut c_void,
    handler: *mut c_void,
    /// The handler holds a pointer to this, so it is freed after the handler is removed.
    _pressed: Box<Box<dyn Fn()>>,
}

impl PanicKey {
    pub fn new(pressed: impl Fn() + 'static) -> Option<Self> {
        const BACKSPACE: u32 = 0x33;
        const SHIFT_OPTION_CONTROL: u32 = 0x0200 | 0x0800 | 0x1000;
        unsafe extern "C" fn on_press(_next: *mut c_void, _event: *mut c_void, data: *mut c_void) -> i32 {
            // SAFETY: `data` is `_pressed`, which outlives the handler.
            unsafe { (*data.cast::<Box<dyn Fn()>>())() };
            0
        }
        MainThreadMarker::new()?;
        let pressed: Box<Box<dyn Fn()>> = Box::new(Box::new(pressed));
        let mut this = Self { hot_key: null_mut(), handler: null_mut(), _pressed: pressed };
        let event = EventTypeSpec { class: u32::from_be_bytes(*b"keyb"), kind: 5 };
        let id = HotKeyId { signature: u32::from_be_bytes(*b"DLnk"), id: 1 };
        // SAFETY: Pointers to live values. What was made so far is undone in `Drop` on failure.
        let ok = unsafe {
            let target = GetApplicationEventTarget();
            let data = (&raw const *this._pressed).cast_mut().cast();
            InstallEventHandler(target, on_press, 1, &event, data, &mut this.handler) == 0
                && RegisterEventHotKey(BACKSPACE, SHIFT_OPTION_CONTROL, id, target, 0, &mut this.hot_key) == 0
        };
        ok.then_some(this)
    }
}

impl Drop for PanicKey {
    fn drop(&mut self) {
        // SAFETY: Each was made by the matching call and is removed once.
        unsafe {
            if !self.hot_key.is_null() {
                UnregisterEventHotKey(self.hot_key);
            }
            if !self.handler.is_null() {
                RemoveEventHandler(self.handler);
            }
        }
    }
}

/// While this exists, the system does not slow the app down.
pub struct Awake(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Awake {
    /// For viewing another computer. The display stays on as well.
    pub fn viewing() -> Self {
        let options = NSActivityOptions::UserInitiated
            | NSActivityOptions::LatencyCritical
            | NSActivityOptions::IdleDisplaySleepDisabled;
        Self::with(options, "Showing another computer's screen")
    }

    /// For being reachable while hidden. The Mac may still go to sleep.
    pub fn sharing() -> Self {
        Self::with(NSActivityOptions::UserInitiatedAllowingIdleSystemSleep, "Ready for connections")
    }

    fn with(options: NSActivityOptions, reason: &str) -> Self {
        let reason = NSString::from_str(reason);
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason))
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
