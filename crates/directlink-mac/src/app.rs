//! The app: takes input from the window, runs the session and draws the result.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directlink_app::config::{AppConfig, Appearance};
use directlink_app::platform::Gpu;
use directlink_app::session::client::{start_client, ClientHandle, ClientOptions, StreamPrefs, Target};
use directlink_app::session::host::{start_host, HostHandle, HostOptions, UnknownPeers};
use directlink_app::session::{
    config_dir, default_drop_dir, default_peer_book_path, load_identity, load_peer_book, scan_network,
    ClientState, Shared,
};
use directlink_app::ui::{self, AppUi, Model, Permission, UiAction};
use directlink_crypto::{DeviceIdentity, PeerBook, PeerId, PeerRecord};
use directlink_mac_host::permissions;
use directlink_mac_media::{read_clipboard_text, write_clipboard_text};
use directlink_net::DEFAULT_BEACON_PORT;
use directlink_proto::{Capabilities, ImePipelineMode};
use egui::{Event, Key, Pos2, RawInput, Rect, Vec2};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::platform::macos::WindowAttributesExtMacOS;
use winit::window::{CursorIcon, Fullscreen, Theme, Window, WindowId};

use crate::cli::saved_or_address;
use crate::input::{Input, Route};
use crate::metal::{fit, Renderer, Scene};
use crate::window::{
    fatal_message, hide_app, open_privacy_settings, opens_at_login, pick_files, pick_files_for, set_opens_at_login,
    set_title_color, show_app, Awake, MenuChoice, ModifierEvent, ModifierWatch, PanicKey, StatusItem, Surface,
};

/// Pointer shapes in the order in which the host numbers them. The Mac has no "up arrow".
const CURSOR_SHAPES: [CursorIcon; 14] = [
    CursorIcon::Default,
    CursorIcon::Text,
    CursorIcon::Wait,
    CursorIcon::Crosshair,
    CursorIcon::Default,
    CursorIcon::NwseResize,
    CursorIcon::NeswResize,
    CursorIcon::EwResize,
    CursorIcon::NsResize,
    CursorIcon::Move,
    CursorIcon::NotAllowed,
    CursorIcon::Pointer,
    CursorIcon::Progress,
    CursorIcon::Help,
];

/// Wakes the event loop from any thread, at most once until it has reacted.
#[derive(Clone)]
struct Waker {
    proxy: EventLoopProxy<()>,
    pending: Arc<AtomicBool>,
}

impl Waker {
    fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.proxy.send_event(());
        }
    }
}

/// Open the window, and connect to the saved computer or address `to` if there is one.
pub fn run(to: Option<String>) -> ExitCode {
    let started = EventLoop::<()>::with_user_event().build().map_err(|e| e.to_string()).and_then(|event_loop| {
        let waker = Waker { proxy: event_loop.create_proxy(), pending: Arc::default() };
        let mut app = App::new(waker)?;
        if let Some(to) = to {
            app.connect(saved_or_address(&to));
        }
        event_loop.run_app(&mut app).map_err(|e| e.to_string())
    });
    match started {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            fatal_message(&e);
            ExitCode::FAILURE
        }
    }
}

/// What exists once the window is open.
struct Screen {
    window: Window,
    surface: Surface,
    _modifiers: ModifierWatch,
}

/// What macOS shows and does while this Mac is shared.
struct Sharing {
    _menu: Option<StatusItem>,
    _panic: Option<PanicKey>,
    _awake: Awake,
}

struct App {
    // Fields are dropped in order: the session before the runtime it runs on.
    client: Option<ClientHandle>,
    host: Option<HostHandle>,
    rt: Option<tokio::runtime::Runtime>,
    shared: Arc<Shared>,
    identity: DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    cfg: AppConfig,
    cfg_path: PathBuf,
    scan: Arc<AtomicBool>,
    waker: Waker,

    screen: Option<Screen>,
    renderer: Renderer,
    input: Rc<RefCell<Input>>,
    picked: (Sender<Vec<PathBuf>>, Receiver<Vec<PathBuf>>),
    ctx: egui::Context,
    ui: AppUi,
    started: Instant,
    /// Something happened that the next `step` has to look at.
    dirty: bool,
    /// When the UI wants to be drawn again even if nothing happens.
    redraw_at: Option<Instant>,
    /// Covered by other windows or minimized.
    hidden: bool,
    awake: Option<Awake>,
    /// Exists while this Mac is shared.
    sharing: Option<Sharing>,
    opens_at_login: bool,
    approval_shown: Option<u64>,
    choices: (Sender<MenuChoice>, Receiver<MenuChoice>),
    /// Files chosen for a viewer. `choosing` is set while the panel for that is open.
    chosen: (Sender<(u64, Vec<PathBuf>)>, Receiver<(u64, Vec<PathBuf>)>),
    choosing: bool,
    title: String,
    cursor: Option<CursorIcon>,
    ime_allowed: bool,
}

impl App {
    fn new(waker: Waker) -> Result<Self, String> {
        let identity = load_identity()?;
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
        let cfg_path = AppConfig::default_path(&config_dir());
        let shared = Shared::new(default_drop_dir());
        let wake = waker.clone();
        shared.set_wake(move || wake.wake());
        let scan = Arc::new(AtomicBool::new(true));
        rt.spawn(scan_network(Arc::clone(&shared), identity.peer_id(), Arc::clone(&scan)));
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        Ok(Self {
            client: None,
            host: None,
            rt: Some(rt),
            shared,
            identity,
            peer_book: Arc::new(RwLock::new(load_peer_book(&default_peer_book_path()))),
            cfg: AppConfig::load_or_default(&cfg_path),
            cfg_path,
            scan,
            waker,
            screen: None,
            renderer: Renderer::new()?,
            input: Rc::default(),
            picked: channel(),
            ctx,
            ui: AppUi::default(),
            started: Instant::now(),
            dirty: true,
            redraw_at: None,
            hidden: false,
            awake: None,
            sharing: None,
            opens_at_login: opens_at_login(),
            approval_shown: None,
            choices: channel(),
            chosen: channel(),
            choosing: false,
            title: String::new(),
            cursor: Some(CursorIcon::Default),
            ime_allowed: false,
        })
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let attributes = Window::default_attributes()
            .with_title("DirectLink")
            .with_inner_size(LogicalSize::new(980.0, 680.0))
            .with_min_inner_size(LogicalSize::new(720.0, 480.0))
            .with_titlebar_transparent(true);
        let window = event_loop.create_window(attributes).map_err(|e| e.to_string())?;
        let surface = Surface::new(&window, &self.renderer).ok_or("The window could not be prepared for drawing.")?;
        let (input, waker) = (Rc::clone(&self.input), self.waker.clone());
        let modifiers = ModifierWatch::start(move |event| {
            // Cannot be busy: AppKit delivers events one after another.
            if let Ok(mut i) = input.try_borrow_mut() {
                match event {
                    ModifierEvent::Flags(f) => i.modifiers_changed(f),
                    ModifierEvent::CapsLock => i.caps_lock(),
                }
            }
            waker.wake();
        });
        self.screen = Some(Screen { window, surface, _modifiers: modifiers });
        self.apply_appearance();
        if self.cfg.unattended_enabled {
            self.start_sharing();
        }
        Ok(())
    }

    fn shut_down(&mut self) {
        self.client = None;
        self.stop_sharing();
        if let Some(rt) = self.rt.take() {
            // Time for the goodbye message to go out.
            std::thread::sleep(Duration::from_millis(150));
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }

    /// Handle what happened and draw if needed.
    fn step(&mut self, event_loop: &ActiveEventLoop) {
        let due = self.redraw_at.is_some_and(|t| Instant::now() >= t);
        if !std::mem::take(&mut self.dirty) && !due {
            return;
        }
        let (happened, modifiers) = {
            let mut i = self.input.borrow_mut();
            (i.take(), i.modifiers)
        };
        if happened.close {
            if self.host.is_none() {
                return event_loop.exit();
            }
            self.client = None;
            hide_app();
        }
        let choices: Vec<MenuChoice> = self.choices.1.try_iter().collect();
        for choice in choices {
            match choice {
                MenuChoice::Open => show_app(),
                MenuChoice::StopSharing => self.set_sharing(false),
                MenuChoice::Panic if self.host.is_some() => {
                    self.set_sharing(false);
                    self.ui.notify(&self.ctx, "Everyone was disconnected and sharing is off.");
                    show_app();
                }
                MenuChoice::Panic => {}
            }
        }
        if happened.toggle_toolbar {
            self.ui.toggle_toolbar();
        }
        if happened.toggle_fullscreen {
            self.toggle_fullscreen();
        }
        if let Some(c) = &self.client {
            if happened.release_remote {
                c.release_input();
            }
            if !happened.remote.is_empty() {
                c.send_input(happened.remote);
            }
        }
        let picked: Vec<PathBuf> = self.picked.1.try_iter().flatten().collect();
        self.send_files([happened.dropped, picked].concat());
        if let Ok((conn, files)) = self.chosen.1.try_recv() {
            self.choosing = false;
            if let Some(h) = &self.host {
                h.send_files(conn, files);
            }
        }
        let request = self.shared.lock().file_request.take();
        if let Some(conn) = request {
            self.choose_files_for(conn);
        }
        // Someone is asking to connect: the question must be seen.
        let approval = self.shared.lock().approval.as_ref().map(|a| a.id);
        if approval.is_some() && approval != self.approval_shown {
            show_app();
        }
        self.approval_shown = approval;
        self.scan.store(!self.hidden && self.client.is_none(), Ordering::Relaxed);
        if self.hidden {
            self.redraw_at = None;
        } else {
            self.draw(happened.egui, modifiers);
        }
    }

    fn draw(&mut self, mut events: Vec<Event>, modifiers: egui::Modifiers) {
        add_clipboard_events(&mut events);
        let Some(screen) = &self.screen else { return };
        let (w, h) = screen.surface.size();
        let scale = screen.window.scale_factor() as f32;
        let fullscreen = screen.window.fullscreen().is_some();
        self.ctx.set_pixels_per_point(scale);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w as f32, h as f32) / scale)),
            time: Some(self.started.elapsed().as_secs_f64()),
            events,
            modifiers,
            ..Default::default()
        };

        let (host, host_peers, approval, client, stats, caps, monitors, active_monitor, cursor, frame, transfers, nearby) = {
            let s = self.shared.lock();
            (
                s.host.clone(),
                s.host_peers.clone(),
                s.approval.clone(),
                s.client.clone(),
                s.client_stats.clone(),
                s.client_caps,
                s.monitors.clone(),
                s.active_monitor,
                s.remote_cursor,
                s.frame.clone(),
                s.transfers.clone(),
                s.nearby.clone(),
            )
        };
        let connected = matches!(client, ClientState::Connected { .. });
        if fullscreen && !connected && !matches!(client, ClientState::Connecting { .. }) {
            screen.window.set_fullscreen(None);
        }
        if !matches!(client, ClientState::Connected { .. } | ClientState::Connecting { .. }) {
            self.client = None;
        }
        if connected != self.awake.is_some() {
            self.awake = connected.then(Awake::viewing);
        }
        let title = match &client {
            ClientState::Connected { name } => format!("{name} – DirectLink"),
            _ => "DirectLink".to_owned(),
        };
        if title != self.title {
            screen.window.set_title(&title);
            self.title = title;
        }

        let peers: Vec<_> = self.peer_book.read().map(|b| b.iter().cloned().collect()).unwrap_or_default();
        let drop_dir = self.shared.drop_dir.display().to_string();
        let pairing = self.host.as_ref().and_then(HostHandle::active_pairing_pin);
        let missing = if self.host.is_some() { missing_permissions() } else { Vec::new() };
        if !missing.is_empty() {
            // Notices when they are given.
            self.ctx.request_repaint_after(Duration::from_secs(1));
        }
        let model = Model {
            host: &host,
            host_peers: &host_peers,
            approval: approval.as_ref(),
            client: &client,
            stats: &stats,
            caps,
            has_picture: frame.is_some(),
            monitors: &monitors,
            active_monitor,
            transfers: &transfers,
            nearby: &nearby,
            peers: &peers,
            pairing: pairing.as_ref(),
            autostart: self.opens_at_login,
            missing: &missing,
            fullscreen,
            drop_dir: &drop_dir,
            now_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        };
        let mut cfg = self.cfg.clone();
        let mut actions = Vec::new();
        let ctx = self.ctx.clone();
        let output = ctx.run(input, |ctx| actions.extend(self.ui.show(ctx, &model, &mut cfg)));

        let primitives = ctx.tessellate(output.shapes, scale);
        let [r, g, b, _] = ctx.style().visuals.panel_fill.to_array().map(|v| f32::from(v) / 255.0);
        let picture = frame.as_deref().filter(|_| connected && caps.contains(Capabilities::VIEW_SCREEN));
        let scene = Scene {
            clear: if connected { [0.0, 0.0, 0.0, 1.0] } else { [r, g, b, 1.0] },
            picture,
            primitives: &primitives,
            textures: &output.textures_delta,
            scale,
        };
        screen.surface.show(&mut self.renderer, &scene);

        let delay = output.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        self.redraw_at = Instant::now().checked_add(delay.min(Duration::from_secs(3600)));

        let ui_pointer = !connected || ctx.wants_pointer_input() || ctx.is_pointer_over_area();
        let ui_keyboard = !connected || ctx.wants_keyboard_input();
        self.input.borrow_mut().set_route(Route {
            streaming: connected,
            ui_pointer,
            ui_keyboard,
            keyboard: cfg.keyboard_mode,
            command_is_ctrl: cfg.command_is_ctrl,
            monitor: active_monitor,
            video: fit((w, h), picture.map_or((w, h), |f| (f.width, f.height))),
            scale,
        });
        let cursor = if ui_pointer {
            ui_cursor(output.platform_output.cursor_icon)
        } else {
            let shape = CURSOR_SHAPES.get(usize::from(cursor.0)).copied().unwrap_or_default();
            cursor.1.then_some(shape)
        };
        if cursor != self.cursor {
            self.cursor = cursor;
            screen.window.set_cursor_visible(cursor.is_some());
            if let Some(c) = cursor {
                screen.window.set_cursor(c);
            }
        }
        // Keep the Mac's input methods out of the way when the other PC does the composing.
        let ime = if connected && !ui_keyboard {
            cfg.keyboard_mode == ImePipelineMode::ClientComposedUnicode
        } else {
            ctx.wants_keyboard_input()
        };
        if ime != self.ime_allowed {
            self.ime_allowed = ime;
            screen.window.set_ime_allowed(ime);
        }
        if let Some(area) = output.platform_output.ime {
            let (at, size) = (area.cursor_rect.left_bottom(), area.cursor_rect.size());
            screen.window.set_ime_cursor_area(LogicalPosition::new(at.x, at.y), LogicalSize::new(size.x, size.y));
        }
        if !output.platform_output.copied_text.is_empty() {
            write_clipboard_text(&output.platform_output.copied_text);
        }

        self.apply_config(cfg);
        for a in actions {
            self.run_action(a);
        }
    }

    fn apply_appearance(&mut self) {
        let Some(screen) = &self.screen else { return };
        let theme = match self.cfg.appearance {
            Appearance::System => None,
            Appearance::Light => Some(Theme::Light),
            Appearance::Dark => Some(Theme::Dark),
        };
        screen.window.set_theme(theme);
        let dark = theme.or_else(|| screen.window.theme()) == Some(Theme::Dark);
        ui::apply_theme(&self.ctx, dark);
        set_title_color(&screen.window, self.ctx.style().visuals.panel_fill);
    }

    /// Put changed settings into effect.
    fn apply_config(&mut self, cfg: AppConfig) {
        if cfg == self.cfg {
            return;
        }
        let old = std::mem::replace(&mut self.cfg, cfg);
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            self.ui.notify(&self.ctx, format!("Settings could not be saved: {e}"));
        }
        if let Some(h) = &self.host {
            if old.permissions != self.cfg.permissions {
                h.set_permissions(self.cfg.capabilities());
            }
            h.set_unknown_peers(unknown_peers(&self.cfg));
        }
        if let Some(c) = &self.client {
            if stream_prefs(&old) != stream_prefs(&self.cfg) {
                c.set_stream(stream_prefs(&self.cfg), None);
            }
            c.set_audio(self.cfg.play_audio);
            c.set_clipboard(self.cfg.sync_clipboard);
        }
        if old.appearance != self.cfg.appearance {
            self.apply_appearance();
        }
        // The name is announced from startup, so restart unless that would cut someone off.
        if old.device_name != self.cfg.device_name && self.host.is_some() {
            if self.shared.lock().host_peers.is_empty() {
                self.stop_sharing();
                self.start_sharing();
            } else {
                self.ui.notify(&self.ctx, "The new name is used once everyone has disconnected and sharing restarts.");
            }
        }
    }

    fn start_sharing(&mut self) {
        let Some(rt) = &self.rt else { return };
        let opts = HostOptions {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], self.cfg.listen_port)),
            beacon_port: DEFAULT_BEACON_PORT,
            device_name: self.cfg.device_name.clone(),
            unknown_peers: unknown_peers(&self.cfg),
            permissions: self.cfg.capabilities(),
            peer_book: Arc::clone(&self.peer_book),
            peer_book_path: default_peer_book_path(),
            synthetic: false,
        };
        // A failure is shown on the "This Mac" page.
        self.host = start_host(rt.handle(), self.identity.clone(), Arc::clone(&self.shared), opts).ok();
        if self.host.is_none() {
            return;
        }
        let report = || {
            let (tx, waker) = (self.choices.0.clone(), self.waker.clone());
            move |choice| {
                let _ = tx.send(choice);
                waker.wake();
            }
        };
        let panic = report();
        self.sharing = Some(Sharing {
            _menu: StatusItem::new(report()),
            _panic: PanicKey::new(move || panic(MenuChoice::Panic)),
            _awake: Awake::sharing(),
        });
        if self.sharing.as_ref().is_some_and(|s| s._panic.is_none()) {
            self.ui.notify(&self.ctx, "Another app uses ⌃⌥⇧⌫. Use the menu bar to stop sharing at once.");
        }
    }

    fn stop_sharing(&mut self) {
        self.host = None;
        self.sharing = None;
    }

    /// Turn sharing on or off and remember the choice.
    fn set_sharing(&mut self, on: bool) {
        if on {
            self.start_sharing();
        } else {
            self.stop_sharing();
        }
        self.cfg.unattended_enabled = on;
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            self.ui.notify(&self.ctx, format!("Settings could not be saved: {e}"));
        }
    }

    fn choose_files_for(&mut self, conn: u64) {
        if !std::mem::replace(&mut self.choosing, true) {
            let waker = self.waker.clone();
            pick_files_for(conn, self.chosen.0.clone(), move || waker.wake());
        }
    }

    fn run_action(&mut self, action: UiAction) {
        match action {
            UiAction::ConnectSaved(id) => self.connect(Target::Saved(id)),
            UiAction::ConnectAddress(a) => self.connect(Target::Address(a)),
            UiAction::Pair { pin, address } => self.connect(Target::Pair { pin, address }),
            UiAction::Disconnect => self.client = None,
            UiAction::DismissError => self.shared.update(|s| s.client = ClientState::Idle),
            UiAction::ForgetComputer(id) => self.edit_peer(id, |r| {
                r.outbound = false;
                r.unattended_allowed && r.trusted
            }),
            UiAction::SwitchMonitor(m) => {
                if let Some(c) = &self.client {
                    c.set_stream(stream_prefs(&self.cfg), Some(m));
                }
            }
            UiAction::ToggleFullscreen => self.toggle_fullscreen(),
            UiAction::PickFile => {
                if let Some(s) = &self.screen {
                    let waker = self.waker.clone();
                    pick_files(&s.window, self.picked.0.clone(), move || waker.wake());
                }
            }
            UiAction::RequestFiles => {
                if let Some(c) = &self.client {
                    c.request_files();
                }
            }
            UiAction::OpenDropDir => {
                let dir = &self.shared.drop_dir;
                let opened = std::fs::create_dir_all(dir)
                    .and_then(|()| std::process::Command::new("/usr/bin/open").arg(dir).status());
                if !opened.is_ok_and(|s| s.success()) {
                    self.ui.notify(&self.ctx, "The folder could not be opened.");
                }
            }
            UiAction::Copy(text) => {
                write_clipboard_text(&text);
            }
            UiAction::SetSharing(on) => self.set_sharing(on),
            UiAction::SetAutostart(on) => {
                if let Err(e) = set_opens_at_login(on) {
                    self.ui.notify(&self.ctx, format!("macOS did not accept the change: {e}"));
                }
                self.opens_at_login = opens_at_login();
            }
            // macOS asks the first time. After that, its settings are the only way.
            UiAction::Grant(Permission::ScreenRecording) => {
                if !permissions::request_screen_recording() {
                    open_privacy_settings("Privacy_ScreenCapture");
                }
            }
            UiAction::Grant(Permission::Accessibility) => {
                if !permissions::request_control() {
                    open_privacy_settings("Privacy_Accessibility");
                }
            }
            UiAction::ShowCode => {
                if let Some(h) = &self.host {
                    h.open_pairing_window();
                }
            }
            UiAction::HideCode => {
                if let Some(h) = &self.host {
                    h.close_pairing_window();
                }
            }
            UiAction::AnswerApproval(id, answer) => {
                if let Some(h) = &self.host {
                    h.answer_approval(id, answer);
                }
            }
            UiAction::DisconnectPeer(conn) => {
                if let Some(h) = &self.host {
                    h.disconnect(conn);
                }
            }
            UiAction::SendFilesTo(conn) => self.choose_files_for(conn),
            UiAction::RevokeAccess(id) => {
                self.edit_peer(id, |r| {
                    r.trusted = false;
                    r.unattended_allowed = false;
                    r.outbound
                });
                if let Some(h) = &self.host {
                    h.disconnect_peer(id);
                }
            }
        }
        self.redraw_at = Some(Instant::now());
    }

    /// Change a known computer. It is deleted when `keep` returns false.
    fn edit_peer(&mut self, id: PeerId, keep: impl FnOnce(&mut PeerRecord) -> bool) {
        let mut book = self.peer_book.write().unwrap_or_else(|e| e.into_inner());
        if book.get_mut(id).is_some_and(|r| !keep(r)) {
            book.remove(id);
        }
        let saved = book.save_to_file(&default_peer_book_path());
        drop(book);
        if let Err(e) = saved {
            self.ui.notify(&self.ctx, format!("The change could not be saved: {e}"));
        }
    }

    fn connect(&mut self, target: Target) {
        let Some(rt) = &self.rt else { return };
        self.client = None; // ends the previous one first
        let opts = ClientOptions {
            identity: self.identity.clone(),
            peer_book: Arc::clone(&self.peer_book),
            peer_book_path: default_peer_book_path(),
            beacon_port: DEFAULT_BEACON_PORT,
            device_name: self.cfg.device_name.clone(),
            prefs: stream_prefs(&self.cfg),
            play_audio: self.cfg.play_audio,
            sync_clipboard: self.cfg.sync_clipboard,
            use_devices: true,
            gpu: Some(Gpu),
        };
        self.client = Some(start_client(rt.handle(), Arc::clone(&self.shared), opts, target));
    }

    fn send_files(&mut self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let (connected, viewer) = {
            let s = self.shared.lock();
            let viewer = match s.host_peers.as_slice() {
                [only] => Some(only.conn_id),
                _ => None,
            };
            (matches!(s.client, ClientState::Connected { .. }), viewer)
        };
        match (&self.client, &self.host, viewer) {
            (Some(c), ..) if connected => files.into_iter().for_each(|f| c.send_file(f)),
            (_, Some(h), Some(conn)) => h.send_files(conn, files),
            _ => self.ui.notify(&self.ctx, "Connect to a computer first, then drop files here to send them."),
        }
    }

    fn toggle_fullscreen(&self) {
        if let Some(s) = &self.screen {
            let on = s.window.fullscreen().is_none();
            s.window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.screen.is_none() {
            if let Err(e) = self.open_window(event_loop) {
                fatal_message(&e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, (): ()) {
        self.waker.pending.store(false, Ordering::Release);
        self.dirty = true;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.dirty = true;
        let mut input = self.input.borrow_mut();
        match event {
            WindowEvent::CloseRequested => input.happened.close = true,
            WindowEvent::Focused(on) => input.focus_changed(on),
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    input.key(code, event.state == ElementState::Pressed, event.text.as_deref());
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => input.text(&text),
            WindowEvent::CursorMoved { position, .. } => input.pointer_moved(position.x as f32, position.y as f32),
            WindowEvent::CursorLeft { .. } => input.pointer_left(),
            WindowEvent::MouseInput { state, button, .. } => {
                let number = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                    MouseButton::Other(_) => return,
                };
                input.mouse_button(number, state == ElementState::Pressed);
            }
            WindowEvent::MouseWheel { delta, .. } => match delta {
                MouseScrollDelta::LineDelta(x, y) => input.scrolled(x, y, true),
                MouseScrollDelta::PixelDelta(d) => {
                    let scale = self.screen.as_ref().map_or(1.0, |s| s.window.scale_factor());
                    input.scrolled((d.x / scale) as f32, (d.y / scale) as f32, false);
                }
            },
            WindowEvent::DroppedFile(path) => input.happened.dropped.push(path),
            WindowEvent::Occluded(hidden) => self.hidden = hidden,
            WindowEvent::ThemeChanged(_) if self.cfg.appearance == Appearance::System => {
                drop(input);
                self.apply_appearance();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                drop(input);
                if let Some(s) = &mut self.screen {
                    s.surface.resize(&s.window);
                }
                // At once, so that the content follows while the window is dragged.
                self.step(event_loop);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.step(event_loop);
        event_loop.set_control_flow(self.redraw_at.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    /// Also runs for ⌘Q.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.shut_down();
    }
}

fn missing_permissions() -> Vec<Permission> {
    let mut missing = Vec::new();
    if !permissions::can_record_screen() {
        missing.push(Permission::ScreenRecording);
    }
    if !permissions::can_control() {
        missing.push(Permission::Accessibility);
    }
    missing
}

fn unknown_peers(cfg: &AppConfig) -> UnknownPeers {
    if cfg.trusted_only_unattended {
        UnknownPeers::Reject
    } else {
        UnknownPeers::Ask
    }
}

fn stream_prefs(cfg: &AppConfig) -> StreamPrefs {
    let (max_width, max_height) = cfg.resolution.dimensions();
    StreamPrefs { max_width, max_height, max_bitrate_mbps: cfg.max_bitrate_mbps }
}

/// egui expects copy and paste as events of their own.
fn add_clipboard_events(events: &mut Vec<Event>) {
    let mut extra = Vec::new();
    for e in events.iter() {
        if let Event::Key { key, pressed: true, modifiers, .. } = e {
            if modifiers.mac_cmd && !modifiers.ctrl && !modifiers.alt {
                match key {
                    Key::C => extra.push(Event::Copy),
                    Key::X => extra.push(Event::Cut),
                    Key::V => extra.extend(read_clipboard_text().map(Event::Paste)),
                    _ => {}
                }
            }
        }
    }
    events.extend(extra);
}

fn ui_cursor(icon: egui::CursorIcon) -> Option<CursorIcon> {
    Some(match icon {
        egui::CursorIcon::None => return None,
        egui::CursorIcon::PointingHand => CursorIcon::Pointer,
        egui::CursorIcon::Text => CursorIcon::Text,
        egui::CursorIcon::ResizeHorizontal => CursorIcon::EwResize,
        egui::CursorIcon::NotAllowed => CursorIcon::NotAllowed,
        _ => CursorIcon::Default,
    })
}
