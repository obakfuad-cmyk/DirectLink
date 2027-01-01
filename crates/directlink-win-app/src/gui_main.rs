#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod egui_d3d11;
mod window;

use std::cell::RefCell;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directlink_crypto::{DeviceIdentity, PeerBook, PeerId};
use directlink_net::DEFAULT_BEACON_PORT;
use directlink_proto::{Capabilities, ImePipelineMode};
use directlink_win_gpu::{D3d11DeviceManager, FlipModelPresenter};
use directlink_win_input::ViewportImeGuard;
use directlink_win_service::{is_autostart_enabled, set_autostart_enabled};
use directlink_win_shell::{read_clipboard_text, write_clipboard_text};
use egui::{CursorIcon, Event, Key, Pos2, RawInput, Rect, Vec2};
use windows::core::PCWSTR;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDC_ARROW, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEWE,
};

use directlink_app::config::{AppConfig, Appearance};
use crate::egui_d3d11::EguiD3d11Renderer;
use directlink_app::session::client::{start_client, ClientHandle, ClientOptions, StreamPrefs, Target};
use directlink_app::session::host::{start_host, HostHandle, HostOptions, UnknownPeers, CURSOR_SHAPES};
use directlink_app::session::{
    config_dir, default_drop_dir, default_peer_book_path, load_identity, load_peer_book,
    scan_network, ClientState, Pixels, Shared,
};
use directlink_app::ui::{self, AppUi, Model, UiAction};
use crate::window::{Route, Window};

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app, unless it is already busy further up the call stack.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--self-test") {
        return run_gui_self_test();
    }
    let started_by_windows = std::env::args().any(|a| a == "--unattended");
    // SAFETY: Called once, before any window exists.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if !window::claim_single_instance(&config_dir().to_string_lossy()) {
        return ExitCode::SUCCESS;
    }
    match App::new(started_by_windows) {
        Ok(app) => APP.with(|a| *a.borrow_mut() = Some(app)),
        Err(e) => {
            window::fatal_message(&format!("DirectLink could not start.\n\n{e}"));
            return ExitCode::FAILURE;
        }
    }
    loop {
        window::pump_messages();
        let Some(next) = with_app(App::step).flatten() else { break };
        if !next.is_zero() {
            window::wait_for_message(next.as_millis().clamp(1, 60_000) as u32);
        }
    }
    APP.with(|a| {
        if let Some(mut app) = a.borrow_mut().take() {
            app.shut_down();
        }
    });
    ExitCode::SUCCESS
}

/// Checks that the GPU and the renderer work, without opening a window.
fn run_gui_self_test() -> ExitCode {
    let ok = D3d11DeviceManager::new(true).is_ok_and(|m| EguiD3d11Renderer::new(m.device()).is_ok());
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

struct App {
    // Fields are dropped in order: the sessions before the runtime they run on.
    client: Option<ClientHandle>,
    host: Option<HostHandle>,
    rt: Option<tokio::runtime::Runtime>,
    shared: Arc<Shared>,
    identity: DeviceIdentity,
    peer_book: Arc<RwLock<PeerBook>>,
    cfg: AppConfig,
    cfg_path: PathBuf,
    autostart: bool,
    scan: Arc<AtomicBool>,

    window: Window,
    ime_guard: Option<ViewportImeGuard>,
    gpu: D3d11DeviceManager,
    presenter: FlipModelPresenter,
    renderer: EguiD3d11Renderer,
    ctx: egui::Context,
    ui: AppUi,
    dark: bool,
    started: Instant,
    /// When the UI wants to be drawn again even if nothing happens.
    redraw_at: Option<Instant>,
    shown_seq: u64,
    approval_shown: Option<u64>,
    /// Files chosen for a connected computer. `None` while no dialog for that is open.
    chosen: Option<Receiver<(u64, Vec<PathBuf>)>>,
    title: String,
}

impl App {
    fn new(started_by_windows: bool) -> Result<Self, String> {
        let identity = load_identity()?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let cfg_path = AppConfig::default_path(&config_dir());
        let cfg = AppConfig::load_or_default(&cfg_path);
        let peer_book = Arc::new(RwLock::new(load_peer_book(&default_peer_book_path())));
        let drop_dir = default_drop_dir();
        let _ = std::fs::create_dir_all(&drop_dir);
        let shared = Shared::new(drop_dir);

        let window = Window::create(|| {
            with_app(App::step);
        })
        .map_err(|e| e.to_string())?;
        shared.set_wake(window::wake);
        let gpu = D3d11DeviceManager::new(true).map_err(|e| e.to_string())?;
        let (w, h) = window.client_size();
        let presenter =
            FlipModelPresenter::new(gpu.clone(), window.hwnd, w, h).map_err(|e| e.to_string())?;
        let renderer = EguiD3d11Renderer::new(gpu.device()).map_err(|e| e.to_string())?;
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        window::set_cursor(Some(IDC_ARROW));

        let scan = Arc::new(AtomicBool::new(true));
        rt.spawn(scan_network(Arc::clone(&shared), identity.peer_id(), Arc::clone(&scan)));

        let mut app = Self {
            client: None,
            host: None,
            rt: Some(rt),
            shared,
            identity,
            peer_book,
            cfg,
            cfg_path,
            autostart: is_autostart_enabled(),
            scan,
            window,
            ime_guard: None,
            gpu,
            presenter,
            renderer,
            ctx,
            ui: AppUi::default(),
            dark: false,
            started: Instant::now(),
            redraw_at: None,
            shown_seq: 0,
            approval_shown: None,
            chosen: None,
            title: String::new(),
        };
        app.apply_appearance();
        if app.cfg.unattended_enabled || started_by_windows {
            app.start_sharing();
        }
        // Started by Windows at sign-in: stay out of the way, in the notification area.
        if !(started_by_windows && app.window.has_tray()) {
            app.window.show();
        }
        Ok(app)
    }

    fn shut_down(&mut self) {
        self.client = None;
        self.host = None;
        if let Some(rt) = self.rt.take() {
            // Time for the goodbye messages to go out.
            std::thread::sleep(Duration::from_millis(150));
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }

    /// Handle what happened and draw if needed. Returns how long to sleep, or `None` to quit.
    fn step(&mut self) -> Option<Duration> {
        let due = self.redraw_at.is_some_and(|t| Instant::now() >= t);
        if !window::is_dirty() && !due {
            return Some(self.time_to_next());
        }
        let mut events = Vec::new();
        let mut modifiers = egui::Modifiers::NONE;
        let mut remote = Vec::new();
        let mut dropped = Vec::new();
        let mut resized = None;
        let (mut close, mut show, mut quit, mut stop_sharing, mut panic) = (false, false, false, false, false);
        let (mut release, mut theme, mut fullscreen) = (false, false, false);
        window::take_input(|i| {
            events = std::mem::take(&mut i.egui);
            modifiers = i.modifiers;
            remote = std::mem::take(&mut i.remote);
            dropped = std::mem::take(&mut i.dropped);
            resized = i.resized;
            (close, show, quit, stop_sharing, panic) = (i.close, i.show, i.quit, i.stop_sharing, i.panic);
            (release, theme, fullscreen) = (i.release_remote, i.theme_changed, i.toggle_fullscreen);
            if i.toggle_toolbar {
                self.ui.toggle_toolbar();
            }
        });
        if quit {
            return None;
        }
        if close {
            if self.host.is_none() || !self.window.has_tray() {
                return None;
            }
            self.close_to_tray();
        }
        if show {
            self.window.show();
        }
        if let Some((w, h)) = resized {
            let _ = self.presenter.resize(w, h);
        }
        if theme {
            self.apply_appearance();
        }
        if panic && self.host.is_some() {
            self.set_sharing(false);
            self.ui.notify(&self.ctx, "Everyone was disconnected and sharing is off.");
            self.window.show();
        } else if stop_sharing {
            self.set_sharing(false);
        }
        if fullscreen {
            self.toggle_fullscreen();
        }
        if let Some(c) = &self.client {
            if release {
                c.release_input();
            }
            if !remote.is_empty() {
                c.send_input(remote);
            }
        }
        if !dropped.is_empty() {
            self.send_files(dropped);
        }

        if let Some((conn, files)) = self.chosen.as_ref().and_then(|c| c.try_recv().ok()) {
            self.chosen = None;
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
            self.window.show();
        }
        self.approval_shown = approval;
        self.scan.store(self.window.is_visible() && self.client.is_none(), Ordering::Relaxed);

        if self.window.is_visible() {
            self.draw(events, modifiers);
        } else {
            self.redraw_at = None;
        }
        Some(self.time_to_next())
    }

    fn time_to_next(&self) -> Duration {
        match self.redraw_at {
            Some(t) => t.saturating_duration_since(Instant::now()),
            None => Duration::from_secs(60),
        }
    }

    fn draw(&mut self, mut events: Vec<Event>, modifiers: egui::Modifiers) {
        self.add_clipboard_events(&mut events);
        let scale = self.window.scale();
        self.ctx.set_pixels_per_point(scale);
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(self.presenter.width() as f32, self.presenter.height() as f32) / scale,
            )),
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
        if !connected {
            self.window.set_fullscreen(false);
        }
        if !matches!(client, ClientState::Connected { .. } | ClientState::Connecting { .. }) {
            self.client = None;
        }
        self.update_title(&client);
        let peers: Vec<_> = self
            .peer_book
            .read()
            .map(|b| b.iter().cloned().collect())
            .unwrap_or_default();
        let pairing = self.host.as_ref().and_then(HostHandle::active_pairing_pin);
        let drop_dir = self.shared.drop_dir.display().to_string();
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
            autostart: self.autostart,
            missing: &[],
            fullscreen: self.window.is_fullscreen(),
            drop_dir: &drop_dir,
            now_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };

        let mut cfg = self.cfg.clone();
        let mut actions = Vec::new();
        let ctx = self.ctx.clone();
        let output = ctx.run(input, |ctx| {
            actions.extend(self.ui.show(ctx, &model, &mut cfg));
        });

        // Picture first, then the UI on top of it.
        self.presenter.wait_for_frame_slot(100);
        let background = if connected { [0.0, 0.0, 0.0, 1.0] } else { clear_color(ctx.style().visuals.panel_fill) };
        self.presenter.clear_background(background);
        let show_picture = connected && caps.contains(Capabilities::VIEW_SCREEN);
        if let Some(f) = frame.filter(|_| show_picture) {
            // Sharpen only when the picture is scaled. At 1:1 it would distort text.
            let (_, _, width, _) = self.presenter.video_viewport_rect();
            let sharpness = if (width - f.width as f32).abs() < 1.5 { 0.0 } else { 0.2 };
            if f.seq != self.shown_seq {
                self.shown_seq = f.seq;
                let _ = match &f.pixels {
                    Pixels::Bgra(b) => self.presenter.upload_and_render_bgra(f.width, f.height, b, sharpness),
                    Pixels::Gpu(p) => self.presenter.render_nv12(p, sharpness),
                };
            } else {
                let _ = self.presenter.render_cached_frame(sharpness);
            }
        } else {
            self.shown_seq = 0;
        }
        let primitives = ctx.tessellate(output.shapes, scale);
        if let Some(target) = self.presenter.back_buffer_rtv() {
            let _ = self.renderer.render(
                self.gpu.device(),
                self.gpu.context(),
                target,
                self.presenter.width(),
                self.presenter.height(),
                scale,
                &primitives,
                &output.textures_delta,
            );
        }
        let _ = self.presenter.present();

        let delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        self.redraw_at = Instant::now().checked_add(delay.min(Duration::from_secs(3600)));

        let ui_pointer = !connected || ctx.wants_pointer_input() || ctx.is_pointer_over_area() || approval.is_some();
        let ui_keyboard = !connected || ctx.wants_keyboard_input() || approval.is_some();
        let system_keys = connected && self.window.is_fullscreen() && cfg.system_keys_fullscreen;
        window::set_route(Route {
            streaming: connected,
            ui_pointer,
            ui_keyboard,
            system_keys,
            keyboard: cfg.keyboard_mode,
            monitor: active_monitor,
            video: self.presenter.video_viewport_rect(),
            scale,
        });
        self.window.set_system_key_capture(system_keys);
        window::set_cursor(if ui_pointer {
            system_cursor(output.platform_output.cursor_icon)
        } else {
            let shape = CURSOR_SHAPES.get(usize::from(cursor.0)).copied().unwrap_or(IDC_ARROW);
            cursor.1.then_some(shape)
        });
        // Keep this PC's input method out of the way when the other PC does the composing.
        let suppress = connected && cfg.keyboard_mode == ImePipelineMode::HostHardwareScancode;
        if suppress != self.ime_guard.is_some() {
            self.ime_guard = suppress.then(|| ViewportImeGuard::suppress(self.window.hwnd));
        }
        if !output.platform_output.copied_text.is_empty() {
            write_clipboard_text(self.window.hwnd, &output.platform_output.copied_text);
        }

        self.apply_config(cfg);
        for a in actions {
            self.run_action(a);
        }
    }

    /// egui expects copy and paste as events of their own.
    fn add_clipboard_events(&self, events: &mut Vec<Event>) {
        let mut extra = Vec::new();
        for e in events.iter() {
            if let Event::Key { key, pressed: true, modifiers, .. } = e {
                if modifiers.ctrl && !modifiers.alt {
                    match key {
                        Key::C => extra.push(Event::Copy),
                        Key::X => extra.push(Event::Cut),
                        Key::V => extra.extend(read_clipboard_text(self.window.hwnd).map(Event::Paste)),
                        _ => {}
                    }
                }
            }
        }
        events.extend(extra);
    }

    fn apply_appearance(&mut self) {
        self.dark = match self.cfg.appearance {
            Appearance::System => window::system_uses_dark(),
            Appearance::Light => false,
            Appearance::Dark => true,
        };
        ui::apply_theme(&self.ctx, self.dark);
        let color = self.ctx.style().visuals.panel_fill;
        self.window.set_title_color(self.dark, color);
    }

    fn update_title(&mut self, client: &ClientState) {
        let title = match client {
            ClientState::Connected { name } => format!("{name} - DirectLink"),
            _ => "DirectLink".to_owned(),
        };
        if title != self.title {
            self.window.set_title(&title);
            self.title = title;
        }
    }

    fn save_config(&mut self) {
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            self.ui.notify(&self.ctx, format!("Settings could not be saved: {e}"));
        }
    }

    /// Put changed settings into effect.
    fn apply_config(&mut self, cfg: AppConfig) {
        if cfg == self.cfg {
            return;
        }
        let old = std::mem::replace(&mut self.cfg, cfg);
        self.save_config();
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

    fn run_action(&mut self, action: UiAction) {
        match action {
            UiAction::ConnectSaved(id) => self.connect(Target::Saved(id)),
            UiAction::ConnectAddress(a) => self.connect(Target::Address(a)),
            UiAction::Pair { pin, address } => self.connect(Target::Pair { pin, address }),
            UiAction::Disconnect => self.client = None,
            UiAction::DismissError => self.shared.update(|s| s.client = ClientState::Idle),
            UiAction::SetSharing(on) => self.set_sharing(on),
            UiAction::SetAutostart(on) => self.set_autostart(on),
            UiAction::Grant(_) => {} // Windows needs no permissions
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
            UiAction::ForgetComputer(id) => self.edit_peer(id, |r| {
                r.outbound = false;
                r.unattended_allowed && r.trusted
            }),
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
            UiAction::SwitchMonitor(m) => {
                if let Some(c) = &self.client {
                    c.set_stream(stream_prefs(&self.cfg), Some(m));
                }
            }
            UiAction::ToggleFullscreen => self.toggle_fullscreen(),
            UiAction::PickFile => {
                let files = self.window.pick_files();
                self.send_files(files);
            }
            UiAction::RequestFiles => {
                if let Some(c) = &self.client {
                    c.request_files();
                }
            }
            UiAction::SendFilesTo(conn) => self.choose_files_for(conn),
            UiAction::OpenDropDir => {
                let _ = std::process::Command::new("explorer.exe").arg(&self.shared.drop_dir).spawn();
            }
            UiAction::Copy(text) => {
                let ok = write_clipboard_text(self.window.hwnd, &text);
                self.ui.notify(&self.ctx, if ok { "Link copied." } else { "The clipboard is busy. Try again." });
            }
        }
        self.redraw_at = Some(Instant::now());
    }

    /// Change a known computer. It is deleted when `keep` returns false.
    fn edit_peer(&mut self, id: PeerId, keep: impl FnOnce(&mut directlink_crypto::PeerRecord) -> bool) {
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
            gpu: (!self.gpu.is_warp()).then(|| self.gpu.clone()),
        };
        self.client = Some(start_client(rt.handle(), Arc::clone(&self.shared), opts, target));
    }

    fn send_files(&mut self, files: Vec<PathBuf>) {
        let (connected, viewer) = {
            let s = self.shared.lock();
            let viewer = match s.host_peers.as_slice() {
                [only] => Some(only.conn_id),
                _ => None,
            };
            (matches!(s.client, ClientState::Connected { .. }), viewer)
        };
        match &self.client {
            Some(c) if connected => files.into_iter().for_each(|f| c.send_file(f)),
            _ if files.is_empty() => {}
            _ if viewer.is_some() => {
                if let (Some(h), Some(conn)) = (&self.host, viewer) {
                    h.send_files(conn, files);
                }
            }
            _ => self.ui.notify(&self.ctx, "Connect to a computer first, then drop files here to send them."),
        }
    }

    /// Ask for files and send them to a connected computer. The dialog runs on its own thread, so
    /// that the panic shortcut and the tray menu keep working while someone far away has it open.
    fn choose_files_for(&mut self, conn: u64) {
        if self.chosen.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let shared = Arc::clone(&self.shared);
        let dialog = std::thread::Builder::new().name("dl-choose-files".into()).spawn(move || {
            let _ = tx.send((conn, window::pick_files_on_top()));
            shared.update(|_| {}); // wakes the window
        });
        self.chosen = dialog.is_ok().then_some(rx);
    }

    fn toggle_fullscreen(&mut self) {
        let on = !self.window.is_fullscreen();
        self.window.set_fullscreen(on);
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
        // A failure is shown on the "This PC" page.
        self.host = start_host(rt.handle(), self.identity.clone(), Arc::clone(&self.shared), opts).ok();
        if self.host.is_some() {
            self.window.set_tray(true, "DirectLink - sharing this PC");
            self.window.set_panic_hotkey(true);
        }
    }

    fn stop_sharing(&mut self) {
        self.host = None;
        self.window.set_panic_hotkey(false);
        self.window.set_tray(false, "");
    }

    /// Turn sharing on or off and remember the choice.
    fn set_sharing(&mut self, on: bool) {
        if on {
            self.start_sharing();
        } else {
            self.stop_sharing();
            // Nothing left to do in the background, and no tray icon to come back through.
            self.window.show();
        }
        self.cfg.unattended_enabled = on;
        self.save_config();
    }

    fn set_autostart(&mut self, on: bool) {
        let result = std::env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|exe| set_autostart_enabled(&exe, on));
        if let Err(e) = result {
            self.ui.notify(&self.ctx, format!("Windows did not accept the change: {e}"));
        }
        self.autostart = is_autostart_enabled();
    }

    fn close_to_tray(&mut self) {
        self.client = None;
        self.window.set_fullscreen(false);
        self.window.hide();
        if !self.cfg.tray_hint_shown {
            self.cfg.tray_hint_shown = true;
            self.save_config();
            self.window.tray_notice(
                "DirectLink is still running",
                "This PC stays reachable. To quit, right-click this icon.",
            );
        }
    }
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

/// The render target stores sRGB values as they are, so no conversion is needed.
fn clear_color(c: egui::Color32) -> [f32; 4] {
    [c.r(), c.g(), c.b(), 255].map(|v| f32::from(v) / 255.0)
}

fn system_cursor(icon: CursorIcon) -> Option<PCWSTR> {
    Some(match icon {
        CursorIcon::None => return None,
        CursorIcon::PointingHand => IDC_HAND,
        CursorIcon::Text => IDC_IBEAM,
        CursorIcon::ResizeHorizontal => IDC_SIZEWE,
        CursorIcon::NotAllowed => IDC_NO,
        _ => IDC_ARROW,
    })
}
