//! DirectLink's interface: a sidebar window for computers, sharing and settings, and a small
//! toolbar over the remote screen.
//!
//! The UI only reads [`Model`], edits [`AppConfig`] and returns [`UiAction`]s. The window shell
//! carries them out.

#[cfg(target_os = "macos")]
mod mac_fonts;
mod widgets;

use std::collections::HashMap;

use directlink_crypto::{PeerId, PeerRecord};
use directlink_proto::{Capabilities, ImePipelineMode, MonitorDescriptor};
use egui::{
    Align, Align2, Area, Color32, Context, Frame, Id, Key, Layout, Margin, Order, RichText,
    ScrollArea, Sense, Stroke, TextEdit, Ui, Vec2,
};

use crate::config::{AppConfig, Appearance, StreamResolution};
use crate::platform::THIS_COMPUTER;
use crate::session::{
    Approval, ApprovalRequest, ClientState, HostPeer, HostState, NearbyPc, StreamStats, Transfer,
    TransferStatus,
};
pub use widgets::{apply_theme, install_fonts};
use widgets::*;

/// The Mac has its own shortcuts and wording, and asks for permissions.
const MAC: bool = cfg!(target_os = "macos");
const SIDEBAR_WIDTH: f32 = 224.0;
const CONTENT_WIDTH: f32 = 620.0;
const BITRATES: [u16; 4] = [20, 50, 100, 200];
/// Seconds the toolbar stays open after connecting.
const TOOLBAR_INTRO: f64 = 4.0;
/// Seconds a finished transfer or a notice stays on screen.
const NOTICE_TIME: f64 = 6.0;

/// What macOS lets an app do only after the person at the Mac agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    ScreenRecording,
    Accessibility,
}

/// Everything the UI shows, captured once per frame.
pub struct Model<'a> {
    pub host: &'a HostState,
    pub host_peers: &'a [HostPeer],
    pub approval: Option<&'a ApprovalRequest>,
    pub client: &'a ClientState,
    pub stats: &'a StreamStats,
    pub caps: Capabilities,
    pub has_picture: bool,
    pub monitors: &'a [MonitorDescriptor],
    pub active_monitor: u8,
    pub transfers: &'a [Transfer],
    pub nearby: &'a [NearbyPc],
    pub peers: &'a [PeerRecord],
    /// Code on display and its remaining seconds.
    pub pairing: Option<&'a (String, u64)>,
    pub autostart: bool,
    /// What the system does not allow yet. Empty on Windows.
    pub missing: &'a [Permission],
    pub fullscreen: bool,
    pub drop_dir: &'a str,
    pub now_unix: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    ConnectSaved(PeerId),
    ConnectAddress(String),
    Pair { pin: String, address: Option<String> },
    Disconnect,
    DismissError,
    SetSharing(bool),
    SetAutostart(bool),
    /// Open the place in System Settings where it is given.
    Grant(Permission),
    ShowCode,
    HideCode,
    AnswerApproval(u64, Approval),
    DisconnectPeer(u64),
    /// Choose files here and send them to a connected computer.
    SendFilesTo(u64),
    /// Remove from "Computers".
    ForgetComputer(PeerId),
    /// Stop letting this computer in.
    RevokeAccess(PeerId),
    SwitchMonitor(u8),
    ToggleFullscreen,
    PickFile,
    /// Choose files on the other PC's screen and have them sent here.
    RequestFiles,
    OpenDropDir,
    Copy(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Computers,
    ThisPc,
    Settings,
}

#[derive(Debug, Clone, PartialEq)]
struct AddSheet {
    by_address: bool,
    code: String,
    address: String,
    /// Set when the sheet was opened from a computer under "Nearby".
    nearby: Option<(String, String)>,
    focus: bool,
}

pub struct AppUi {
    pub page: Page,
    sheet: Option<AddSheet>,
    name_edit: Option<String>,
    notice: Option<(String, f64)>,
    /// When each finished transfer was first seen.
    finished: HashMap<[u8; 16], f64>,
    toolbar_pinned: bool,
    toolbar_until: f64,
    was_connected: bool,
}

impl Default for AppUi {
    fn default() -> Self {
        Self {
            page: Page::Computers,
            sheet: None,
            name_edit: None,
            notice: None,
            finished: HashMap::new(),
            toolbar_pinned: false,
            toolbar_until: 0.0,
            was_connected: false,
        }
    }
}

impl AppUi {
    /// Show a short message at the bottom of the window.
    pub fn notify(&mut self, ctx: &Context, text: impl Into<String>) {
        self.notice = Some((text.into(), ctx.input(|i| i.time) + NOTICE_TIME));
    }

    pub fn toggle_toolbar(&mut self) {
        self.toolbar_pinned = !self.toolbar_pinned;
        self.toolbar_until = 0.0;
    }

    /// Open the "Add a computer" sheet.
    pub fn open_add_sheet(&mut self, nearby: Option<&NearbyPc>) {
        self.sheet = Some(AddSheet {
            by_address: false,
            code: String::new(),
            address: String::new(),
            nearby: nearby.map(|n| (n.name.clone(), n.addr.to_string())),
            focus: true,
        });
    }

    pub fn show(&mut self, ctx: &Context, m: &Model, cfg: &mut AppConfig) -> Vec<UiAction> {
        let mut out = Vec::new();
        let now = ctx.input(|i| i.time);
        let connected = matches!(m.client, ClientState::Connected { .. });
        if connected && !self.was_connected {
            self.sheet = None;
            self.toolbar_until = now + TOOLBAR_INTRO;
        }
        self.was_connected = connected;

        if let ClientState::Connected { name } = m.client {
            self.stream_view(ctx, m, name, cfg, &mut out);
        } else {
            self.launcher(ctx, m, cfg, &mut out);
        }
        self.overlays(ctx, m, now);
        if let Some(a) = m.approval {
            approval_dialog(ctx, a, &mut out);
        }
        out
    }

    // ---- Launcher ----

    fn launcher(&mut self, ctx: &Context, m: &Model, cfg: &mut AppConfig, out: &mut Vec<UiAction>) {
        backdrop(ctx);
        egui::SidePanel::left("sidebar")
            .exact_width(SIDEBAR_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::none().inner_margin(Margin { left: 12.0, right: 6.0, top: 4.0, bottom: 12.0 }))
            .show(ctx, |ui| sidebar_frame(ctx).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                    logo(ui.painter(), r);
                    ui.label(semibold("DirectLink", 15.5));
                });
                ui.add_space(12.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                for (page, icon, label) in [
                    (Page::Computers, Icon::Monitor, "Computers"),
                    (Page::ThisPc, Icon::ThisPc, if MAC { "This Mac" } else { "This PC" }),
                    (Page::Settings, Icon::Gear, "Settings"),
                ] {
                    if sidebar_item(ui, icon, label, self.page == page).clicked() {
                        self.page = page;
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| sharing_status(ui, m));
            }));

        egui::CentralPanel::default()
            .frame(Frame::none().inner_margin(Margin { left: 14.0, right: 14.0, top: 0.0, bottom: 0.0 }))
            .show(ctx, |ui| {
                // The margin is inside the scrolled area, so that shadows are not cut off.
                let margin = Margin { left: 14.0, right: 14.0, top: 16.0, bottom: 22.0 };
                ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| Frame::none().inner_margin(margin).show(ui, |ui| {
                    if let ClientState::Failed(e) = m.client {
                        if error_banner(ui, e) {
                            out.push(UiAction::DismissError);
                        }
                        ui.add_space(14.0);
                    }
                    match self.page {
                        Page::Computers => self.computers_page(ui, m, out),
                        Page::ThisPc => this_pc_page(ui, m, cfg, out),
                        Page::Settings => self.settings_page(ui, m, cfg, out),
                    }
                }));
            });

        if let ClientState::Connecting { name, step } = m.client {
            connecting_dialog(ctx, name, step, out);
        } else if self.sheet.is_some() {
            self.add_sheet(ctx, out);
        }
    }

    fn computers_page(&mut self, ui: &mut Ui, m: &Model, out: &mut Vec<UiAction>) {
        let saved: Vec<&PeerRecord> = m.peers.iter().filter(|r| r.outbound).collect();
        let new_nearby: Vec<&NearbyPc> = m
            .nearby
            .iter()
            .filter(|n| !saved.iter().any(|r| r.peer_id() == n.peer_id))
            .collect();

        ui.horizontal(|ui| {
            page_title(ui, "Computers");
            if !saved.is_empty() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if button(ui, "Add a computer", ButtonKind::Primary).clicked() {
                        self.open_add_sheet(None);
                    }
                });
            }
        });
        ui.add_space(14.0);

        if saved.is_empty() {
            let p = palette(ui.ctx());
            card(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(34.0);
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(84.0), Sense::hover());
                    logo(ui.painter(), r);
                    ui.add_space(14.0);
                    ui.label(semibold("Connect to your first computer", 19.0).color(p.text));
                    ui.label(
                        RichText::new("On the other PC, open DirectLink, go to This PC and choose Show code.")
                            .color(p.secondary),
                    );
                    ui.add_space(10.0);
                    if button(ui, "Enter code", ButtonKind::Primary).clicked() {
                        self.open_add_sheet(None);
                    }
                    ui.add_space(34.0);
                });
            });
        } else {
            let gap = 16.0;
            let columns = ((ui.available_width() + gap) / (190.0 + gap)).floor().max(1.0) as usize;
            let width = ((ui.available_width() + gap) / columns as f32 - gap).min(240.0);
            for (row_index, row) in saved.chunks(columns).enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (i, rec) in row.iter().enumerate() {
                        let id = rec.peer_id();
                        let online = m.nearby.iter().any(|n| n.peer_id == id);
                        let sub = if online { "Ready to connect".into() } else { last_seen(rec.last_seen_unix, m.now_unix) };
                        let tile = computer_tile(ui, width, &rec.label, &sub, online, row_index * columns + i, |ui| {
                            if ui.button("Remove from Computers").clicked() {
                                out.push(UiAction::ForgetComputer(id));
                                ui.close_menu();
                            }
                        });
                        if tile.clicked() {
                            out.push(UiAction::ConnectSaved(id));
                        }
                    }
                });
                ui.add_space(gap - ui.spacing().item_spacing.y);
            }
        }

        if !new_nearby.is_empty() {
            section_title(ui, "Nearby");
            group(ui, |ui| {
                for (i, n) in new_nearby.iter().enumerate() {
                    if i > 0 {
                        separator(ui);
                    }
                    let sub = if n.pairing_active { "Showing a code" } else { "On this network" };
                    row(ui, (Icon::Laptop, if n.pairing_active { BLUE } else { GRAY }), &n.name, sub, |ui| {
                        if n.pairing_active {
                            if button(ui, "Enter code", ButtonKind::Primary).clicked() {
                                self.open_add_sheet(Some(n));
                            }
                        } else if button(ui, "Connect", ButtonKind::Normal).clicked() {
                            out.push(UiAction::ConnectAddress(n.addr.to_string()));
                        }
                    });
                }
            });
        }
    }

    fn add_sheet(&mut self, ctx: &Context, out: &mut Vec<UiAction>) {
        let Some(sheet) = &mut self.sheet else { return };
        let mut close = ctx.input(|i| i.key_pressed(Key::Escape));
        let mut submit = ctx.input(|i| i.key_pressed(Key::Enter));
        dialog(ctx, "add_sheet", 380.0, |ui| {
            match &sheet.nearby {
                Some((name, _)) => dialog_title(ui, &format!("Connect to {name}")),
                None => dialog_title(ui, "Add a computer"),
            }
            ui.add_space(10.0);
            if sheet.nearby.is_none() {
                let mut tab = usize::from(sheet.by_address);
                if segmented(ui, "add_tabs", &["Code", "Address"], &mut tab) {
                    sheet.by_address = tab == 1;
                    sheet.focus = true;
                }
                ui.add_space(14.0);
            }
            if sheet.by_address {
                hint(ui, "IP address, computer name or dl1:// link. The other PC must know this one, or be set to ask.");
                ui.add_space(6.0);
                let r = text_field(ui, &mut sheet.address, "192.168.1.20");
                if std::mem::take(&mut sheet.focus) {
                    r.request_focus();
                }
            } else {
                hint(ui, "Type the 6-digit code shown on the other PC.");
                ui.add_space(6.0);
                code_field(ui, &mut sheet.code, std::mem::take(&mut sheet.focus));
                if sheet.nearby.is_none() {
                    ui.add_space(10.0);
                    hint(ui, "Not on the same network? Add its address too.");
                    ui.add_space(4.0);
                    text_field(ui, &mut sheet.address, "Address (optional)");
                }
            }
            ui.add_space(18.0);
            let ready = if sheet.by_address {
                !sheet.address.trim().is_empty()
            } else {
                sheet.code.len() == 6
            };
            submit &= ready;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(ready, |ui| {
                    submit |= button(ui, "Connect", ButtonKind::Primary).clicked();
                });
                close |= button(ui, "Cancel", ButtonKind::Normal).clicked();
            });
        });
        if submit {
            let typed = sheet.address.trim().to_owned();
            out.push(if sheet.by_address {
                UiAction::ConnectAddress(typed)
            } else {
                let nearby = sheet.nearby.take().map(|(_, addr)| addr);
                UiAction::Pair {
                    pin: std::mem::take(&mut sheet.code),
                    address: nearby.or_else(|| (!typed.is_empty()).then_some(typed)),
                }
            });
            close = true;
        }
        if close {
            self.sheet = None;
        }
    }

    fn settings_page(&mut self, ui: &mut Ui, m: &Model, cfg: &mut AppConfig, out: &mut Vec<UiAction>) {
        ui.set_max_width(CONTENT_WIDTH);
        page_title(ui, "Settings");

        section_title(ui, "When viewing another PC");
        group(ui, |ui| {
            row(ui, (Icon::Resolution, BLUE), "Resolution", "Largest picture to request", |ui| resolution_control(ui, cfg));
            separator(ui);
            row(ui, (Icon::Speed, GREEN), "Bandwidth limit", "In Mbps. Quality adapts below it", |ui| bitrate_control(ui, cfg));
            separator(ui);
            row(ui, (Icon::Sound, PINK), "Play sound from the other PC", "", |ui| {
                toggle(ui, &mut cfg.play_audio, "Play sound from the other PC");
            });
            separator(ui);
            row(ui, (Icon::Clipboard, ORANGE), "Share the clipboard", "Text only, up to 1 MB", |ui| {
                toggle(ui, &mut cfg.sync_clipboard, "Share the clipboard");
            });
        });

        section_title(ui, "Keyboard");
        group(ui, |ui| {
            if MAC {
                let sub = if cfg.command_is_ctrl { "⌘C copies on the other PC" } else { "⌘ opens the Start menu" };
                row(ui, (Icon::Keyboard, INDIGO), "Command key acts as", sub, |ui| {
                    let mut i = usize::from(!cfg.command_is_ctrl);
                    if segmented(ui, "command_key", &["Ctrl", "Windows key"], &mut i) {
                        cfg.command_is_ctrl = i == 0;
                    }
                });
            } else {
                row(ui, (Icon::Keyboard, INDIGO), "Send Windows shortcuts in full screen", "Alt+Tab, the Windows key and similar", |ui| {
                    toggle(ui, &mut cfg.system_keys_fullscreen, "Send Windows shortcuts in full screen");
                });
            }
            separator(ui);
            row(ui, (Icon::Edit, TEAL), "Typing", keyboard_hint(cfg.keyboard_mode), |ui| {
                let mut i = usize::from(cfg.keyboard_mode == ImePipelineMode::ClientComposedUnicode);
                if segmented(ui, "typing", &["Other PC's layout", &format!("This {THIS_COMPUTER}'s layout")], &mut i) {
                    cfg.keyboard_mode = if i == 1 {
                        ImePipelineMode::ClientComposedUnicode
                    } else {
                        ImePipelineMode::HostHardwareScancode
                    };
                }
            });
        });

        section_title(ui, "General");
        group(ui, |ui| {
            row(ui, (Icon::ThisPc, BLUE), &format!("Name of this {THIS_COMPUTER}"), "Shown to other computers", |ui| {
                let text = self.name_edit.get_or_insert_with(|| cfg.device_name.clone());
                let r = ui.add_sized([200.0, 30.0], TextEdit::singleline(text).char_limit(40).margin(Margin::symmetric(8.0, 5.0)));
                if r.lost_focus() {
                    let name = text.trim();
                    if !name.is_empty() {
                        cfg.device_name = name.to_owned();
                    }
                    self.name_edit = None;
                }
            });
            separator(ui);
            row(ui, (Icon::Palette, PURPLE), "Appearance", "", |ui| {
                let all = [Appearance::System, Appearance::Light, Appearance::Dark];
                let mut i = all.iter().position(|a| *a == cfg.appearance).unwrap_or(0);
                if segmented(ui, "appearance", &["Auto", "Light", "Dark"], &mut i) {
                    cfg.appearance = all[i];
                }
            });
            separator(ui);
            row(ui, (Icon::Folder, ORANGE), "Received files", m.drop_dir, |ui| {
                if button(ui, "Open folder", ButtonKind::Normal).clicked() {
                    out.push(UiAction::OpenDropDir);
                }
            });
        });

        section_title(ui, "Shortcuts");
        group(ui, |ui| {
            let mac: [(_, _, &[&str]); 3] = [
                ((Icon::Pin, GRAY), "Show or hide the toolbar", &["⌃", "⌘", "M"]),
                ((Icon::Expand, GRAY), "Full screen", &["⌃", "⌘", "F"]),
                ((Icon::Close, RED), "Cut off everyone connected to this Mac", &["⌃", "⌥", "⇧", "⌫"]),
            ];
            let windows: [(_, _, &[&str]); 3] = [
                ((Icon::Pin, GRAY), "Show or hide the toolbar", &["Ctrl", "Shift", "M"]),
                ((Icon::Expand, GRAY), "Full screen", &["Ctrl", "Alt", "Shift", "F"]),
                ((Icon::Close, RED), "Cut off everyone connected to this PC", &["Ctrl", "Alt", "Shift", "Backspace"]),
            ];
            let rows = if MAC { &mac[..] } else { &windows[..] };
            for (i, &(icon, what, keys)) in rows.iter().enumerate() {
                if i > 0 {
                    separator(ui);
                }
                row(ui, icon, what, "", |ui| keycaps(ui, keys));
            }
        });
        ui.add_space(8.0);
        hint(ui, concat!("DirectLink ", env!("CARGO_PKG_VERSION")));
    }

    // ---- Remote screen ----

    fn stream_view(
        &mut self,
        ctx: &Context,
        m: &Model,
        name: &str,
        cfg: &mut AppConfig,
        out: &mut Vec<UiAction>,
    ) {
        let screen = ctx.screen_rect();
        if !m.caps.contains(Capabilities::VIEW_SCREEN) {
            center_message(ctx, &format!("{name} has paused screen sharing."), false);
        } else if !m.has_picture {
            center_message(ctx, "Waiting for the picture…", true);
        }

        let now = ctx.input(|i| i.time);
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let open_id = Id::new("toolbar_open");
        let was_open = ctx.data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
        // Opens from a small zone at the top edge and stays open while the pointer is near it.
        let (half_width, height) = if was_open { (350.0, 80.0) } else { (70.0, 12.0) };
        let near = pointer.is_some_and(|q| (q.x - screen.center().x).abs() < half_width && q.y < height);
        let menu_open = ctx.memory(|mem| mem.any_popup_open())
            || ctx.data(|d| d.get_temp::<bool>(Id::new("menu_open"))).unwrap_or(false);
        let open = self.toolbar_pinned || near || menu_open || now < self.toolbar_until;
        ctx.data_mut(|d| d.insert_temp(open_id, open));
        if now < self.toolbar_until {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

        if !open {
            Area::new(Id::new("toolbar_handle"))
                .order(Order::Foreground)
                .interactable(false)
                .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 4.0))
                .show(ctx, |ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(44.0, 5.0), Sense::hover());
                    ui.painter().rect(
                        r,
                        2.5,
                        Color32::from_white_alpha(120),
                        Stroke::new(1.0_f32, Color32::from_black_alpha(90)),
                    );
                });
            return;
        }

        // The toolbar sits on top of arbitrary content, so it is always dark.
        let (mut menus_open, mut asked_for_files) = (false, false);
        Area::new(Id::new("toolbar"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 10.0))
            .show(ctx, |ui| {
                ui.style_mut().visuals = dark_visuals();
                toolbar_frame().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.horizontal(|ui| {
                        ui.set_min_height(30.0);
                        ui.add_space(6.0);
                        ui.label(semibold(name, 13.0).color(Color32::WHITE));
                        if m.stats.rtt_ms > 0.0 {
                            ui.add_space(4.0);
                            ui.label(RichText::new(format!("{:.0} ms", m.stats.rtt_ms)).color(DARK.secondary))
                                .on_hover_text(stats_text(m.stats));
                        }
                        if !m.caps.contains(Capabilities::MOUSE) {
                            ui.label(RichText::new("View only").color(DARK.secondary));
                        }
                        ui.add_space(4.0);
                        if m.monitors.len() > 1 {
                            let labels: Vec<String> = (1..=m.monitors.len()).map(|i| i.to_string()).collect();
                            let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                            let mut i = m
                                .monitors
                                .iter()
                                .position(|d| d.monitor_id == m.active_monitor)
                                .unwrap_or(0);
                            if segmented(ui, "monitors", &labels, &mut i) {
                                out.push(UiAction::SwitchMonitor(m.monitors[i].monitor_id));
                            }
                            ui.add_space(4.0);
                        }
                        ui.menu_button("Quality", |ui| {
                            menus_open = true; // runs only while the menu is open
                            ui.set_min_width(250.0);
                            hint(ui, "Resolution");
                            resolution_control(ui, cfg);
                            ui.add_space(6.0);
                            hint(ui, "Bandwidth limit (Mbps)");
                            bitrate_control(ui, cfg);
                            ui.add_space(6.0);
                            hint(ui, &stats_text(m.stats));
                        });
                        let sound = if cfg.play_audio { Icon::Sound } else { Icon::Muted };
                        let tip = if cfg.play_audio { "Mute" } else { "Unmute" };
                        if icon_button(ui, sound, tip).clicked() {
                            cfg.play_audio = !cfg.play_audio;
                        }
                        ui.add_enabled_ui(m.caps.contains(Capabilities::FILE_SEND_TO_HOST), |ui| {
                            if icon_button(ui, Icon::Send, "Send a file, or drop one on this window").clicked() {
                                out.push(UiAction::PickFile);
                            }
                        });
                        ui.add_enabled_ui(m.caps.contains(Capabilities::FILE_RECEIVE_FROM_HOST), |ui| {
                            if icon_button(ui, Icon::Receive, "Get files from the other PC").clicked() {
                                out.push(UiAction::RequestFiles);
                                asked_for_files = true;
                            }
                        });
                        let (icon, tip) = if m.fullscreen {
                            (Icon::Shrink, "Leave full screen")
                        } else {
                            (Icon::Expand, "Full screen")
                        };
                        if icon_button(ui, icon, tip).clicked() {
                            out.push(UiAction::ToggleFullscreen);
                        }
                        let pin = if self.toolbar_pinned { "Hide this bar when not in use" } else { "Keep this bar open" };
                        if icon_button(ui, if self.toolbar_pinned { Icon::Pinned } else { Icon::Pin }, pin).clicked() {
                            self.toolbar_pinned = !self.toolbar_pinned;
                            self.toolbar_until = 0.0;
                        }
                        ui.add_space(4.0);
                        if button(ui, "Disconnect", ButtonKind::Danger).clicked() {
                            out.push(UiAction::Disconnect);
                        }
                    });
                });
            });
        ctx.data_mut(|d| d.insert_temp(Id::new("menu_open"), menus_open));
        if asked_for_files {
            self.notify(ctx, format!("Choose the files on {name}'s screen."));
        }
    }

    // ---- Shown over both ----

    /// Transfers and notices, bottom right.
    fn overlays(&mut self, ctx: &Context, m: &Model, now: f64) {
        for t in m.transfers {
            if matches!(t.status, TransferStatus::Done | TransferStatus::Failed(_)) {
                self.finished.entry(t.id).or_insert(now);
            }
        }
        self.finished.retain(|id, _| m.transfers.iter().any(|t| &t.id == id));
        if self.notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.notice = None;
        }
        let visible: Vec<&Transfer> = m
            .transfers
            .iter()
            .filter(|t| self.finished.get(&t.id).is_none_or(|at| now - at < NOTICE_TIME))
            .collect();
        if visible.is_empty() && self.notice.is_none() {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        let p = palette(ctx);
        Area::new(Id::new("overlays"))
            .order(Order::Foreground)
            .interactable(false)
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for t in visible.iter().rev().take(4).rev() {
                    let icon = match &t.status {
                        TransferStatus::Done => (Icon::Done, GREEN),
                        TransferStatus::Failed(_) => (Icon::Close, RED),
                        _ if t.incoming => (Icon::Receive, BLUE),
                        _ => (Icon::Send, BLUE),
                    };
                    floating_card(ui, 320.0, icon, |ui| {
                        ui.add(egui::Label::new(semibold(&t.name, 13.0).color(p.text)).truncate());
                        let verb = if t.incoming { "Receiving" } else { "Sending" };
                        match &t.status {
                            TransferStatus::Preparing => hint(ui, "Preparing…"),
                            TransferStatus::Active { progress, mb_per_s } => {
                                progress_bar(ui, *progress);
                                hint(ui, &format!("{verb} · {:.0}% · {mb_per_s:.1} MB/s", progress * 100.0));
                            }
                            TransferStatus::Done if t.incoming => hint(ui, "Saved in Downloads, DirectLink folder"),
                            TransferStatus::Done => hint(ui, "Delivered"),
                            TransferStatus::Failed(e) => {
                                ui.label(RichText::new(e).size(12.0).color(p.red));
                            }
                        }
                    });
                }
                if let Some((text, _)) = &self.notice {
                    floating_card(ui, 320.0, (Icon::Info, BLUE), |ui| {
                        ui.label(RichText::new(text).color(p.text));
                    });
                }
            });
    }
}

fn this_pc_page(ui: &mut Ui, m: &Model, cfg: &mut AppConfig, out: &mut Vec<UiAction>) {
    ui.set_max_width(CONTENT_WIDTH);
    page_title(ui, &format!("This {THIS_COMPUTER}"));
    ui.add_space(14.0);
    let sharing = matches!(m.host, HostState::Running { .. });

    if let HostState::Error(e) = m.host {
        error_text(ui, &format!("Sharing could not start. {e}"));
        ui.add_space(10.0);
    }
    group(ui, |ui| {
        let sub = format!("Paired computers can connect to {}", cfg.device_name);
        let label = format!("Allow connections to this {THIS_COMPUTER}");
        row(ui, (Icon::Share, GREEN), &label, &sub, |ui| {
            let mut on = sharing;
            if toggle(ui, &mut on, &label) {
                out.push(UiAction::SetSharing(on));
            }
        });
        separator(ui);
        let (label, sub) = if MAC {
            ("Open when I log in", "So that this Mac can be reached after a restart")
        } else {
            ("Start when I sign in to Windows", "Runs quietly in the notification area")
        };
        row(ui, (Icon::Power, ORANGE), label, sub, |ui| {
            let mut on = m.autostart;
            if toggle(ui, &mut on, label) {
                out.push(UiAction::SetAutostart(on));
            }
        });
    });

    if !m.missing.is_empty() {
        section_title(ui, "macOS needs your permission");
        group(ui, |ui| {
            for (i, permission) in m.missing.iter().enumerate() {
                if i > 0 {
                    separator(ui);
                }
                let (icon, name, sub) = match permission {
                    Permission::ScreenRecording => {
                        ((Icon::Eye, BLUE), "Screen & System Audio Recording", "Until then, others see and hear nothing")
                    }
                    Permission::Accessibility => {
                        ((Icon::Mouse, INDIGO), "Accessibility", "Until then, others can look but not control")
                    }
                };
                row(ui, icon, name, sub, |ui| {
                    if button(ui, "Allow", ButtonKind::Primary).clicked() {
                        out.push(UiAction::Grant(*permission));
                    }
                });
            }
        });
        ui.add_space(4.0);
        hint(ui, "Turn DirectLink on in System Settings. After allowing screen recording, quit and open DirectLink again.");
    }

    if let HostState::Running { link, .. } = m.host {
        section_title(ui, "Add a computer");
        card(ui, |ui| match m.pairing {
            Some((code, left)) => {
                ui.vertical_centered(|ui| {
                    hint(ui, "Enter this code in DirectLink on the other PC");
                    ui.add_space(8.0);
                    code_display(ui, code);
                    ui.add_space(8.0);
                    hint(ui, &format!("Expires in {}:{:02}. Works once.", left / 60, left % 60));
                    ui.add_space(8.0);
                    if button(ui, "Hide code", ButtonKind::Normal).clicked() {
                        out.push(UiAction::HideCode);
                    }
                });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
            }
            None => row(ui, (Icon::Key, INDIGO), "Pair with a code", "You only do this once for each computer", |ui| {
                if button(ui, "Show code", ButtonKind::Primary).clicked() {
                    out.push(UiAction::ShowCode);
                }
            }),
        });

        if !m.host_peers.is_empty() {
            section_title(ui, "Connected now");
            group(ui, |ui| {
                for (i, peer) in m.host_peers.iter().enumerate() {
                    if i > 0 {
                        separator(ui);
                    }
                    let s = &peer.stats;
                    let sub = if s.width > 0 {
                        format!("{} × {} · {:.0} fps · {:.1} Mbps · {}", s.width, s.height, s.fps, s.mbps, s.codec)
                    } else {
                        "Connected".into()
                    };
                    row(ui, (Icon::Laptop, GREEN), &peer.name, &sub, |ui| {
                        if button(ui, "Disconnect", ButtonKind::Danger).clicked() {
                            out.push(UiAction::DisconnectPeer(peer.conn_id));
                        }
                        if button(ui, "Send files", ButtonKind::Normal).clicked() {
                            out.push(UiAction::SendFilesTo(peer.conn_id));
                        }
                    });
                }
            });
        }

        section_title(ui, "Connected computers can");
        group(ui, |ui| {
            let rows = [
                ((Icon::Eye, BLUE), "See the screen", Capabilities::VIEW_SCREEN),
                (
                    (Icon::Mouse, INDIGO),
                    "Use the keyboard and mouse",
                    Capabilities::KEYBOARD_SCANCODE | Capabilities::KEYBOARD_UNICODE | Capabilities::MOUSE,
                ),
                ((Icon::Sound, PINK), "Hear sound", Capabilities::AUDIO_LISTEN),
                ((Icon::Clipboard, ORANGE), "Share the clipboard", Capabilities::CLIPBOARD_READ | Capabilities::CLIPBOARD_WRITE),
                ((Icon::Receive, TEAL), "Send files here", Capabilities::FILE_SEND_TO_HOST),
                ((Icon::Send, GREEN), "Get files from here", Capabilities::FILE_RECEIVE_FROM_HOST),
            ];
            for (i, (icon, label, bits)) in rows.into_iter().enumerate() {
                if i > 0 {
                    separator(ui);
                }
                row(ui, icon, label, "", |ui| {
                    let mut on = cfg.capabilities().contains(bits);
                    if toggle(ui, &mut on, label) {
                        cfg.permissions = if on {
                            cfg.permissions | bits.bits()
                        } else {
                            cfg.permissions & !bits.bits()
                        };
                    }
                });
            }
        });

        section_title(ui, "Other ways in");
        group(ui, |ui| {
            row(ui, (Icon::Help, PURPLE), "Ask me about unknown computers", "Otherwise they are turned away", |ui| {
                let mut ask = !cfg.trusted_only_unattended;
                if toggle(ui, &mut ask, "Ask me about unknown computers") {
                    cfg.trusted_only_unattended = !ask;
                }
            });
            separator(ui);
            row(ui, (Icon::Link, BLUE), "Connection link", &format!("For networks where this {THIS_COMPUTER} can't be found. Valid for a day"), |ui| {
                if button(ui, "Copy link", ButtonKind::Normal).clicked() {
                    out.push(UiAction::Copy(link.clone()));
                }
            });
        });
    }

    let allowed: Vec<&PeerRecord> = m.peers.iter().filter(|r| r.trusted && r.unattended_allowed).collect();
    if !allowed.is_empty() {
        section_title(ui, "Computers with access");
        group(ui, |ui| {
            for (i, rec) in allowed.iter().enumerate() {
                if i > 0 {
                    separator(ui);
                }
                row(ui, (Icon::Laptop, GRAY), &rec.label, &last_seen(rec.last_seen_unix, m.now_unix), |ui| {
                    if button(ui, "Remove access", ButtonKind::Normal).clicked() {
                        out.push(UiAction::RevokeAccess(rec.peer_id()));
                    }
                });
            }
        });
    }
}

fn approval_dialog(ctx: &Context, a: &ApprovalRequest, out: &mut Vec<UiAction>) {
    dialog(ctx, "approval", 410.0, |ui| {
        badge(ui, Icon::Person, BLUE, 46.0);
        ui.add_space(8.0);
        dialog_title(ui, &format!("Let \"{}\" connect to this {THIS_COMPUTER}?", a.name));
        ui.add_space(6.0);
        hint(ui, &format!("It could see and control this {THIS_COMPUTER}. Only accept if you know who is asking."));
        ui.add_space(18.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut answer = None;
            if button(ui, "Allow once", ButtonKind::Primary).clicked() {
                answer = Some(Approval::Once);
            }
            if button(ui, "Always allow", ButtonKind::Normal).clicked() {
                answer = Some(Approval::Always);
            }
            if button(ui, "Don't allow", ButtonKind::Normal).clicked() {
                answer = Some(Approval::Deny);
            }
            if let Some(x) = answer {
                out.push(UiAction::AnswerApproval(a.id, x));
            }
        });
    });
}

fn connecting_dialog(ctx: &Context, name: &str, step: &str, out: &mut Vec<UiAction>) {
    dialog(ctx, "connecting", 320.0, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(4.0);
            badge(ui, Icon::Monitor, BLUE, 54.0);
            ui.add_space(10.0);
            if !name.is_empty() {
                dialog_title(ui, name);
            }
            hint(ui, step);
            ui.add_space(8.0);
            ui.add(egui::Spinner::new().size(20.0).color(palette(ui.ctx()).accent_light));
            ui.add_space(12.0);
            let cancel = button(ui, "Cancel", ButtonKind::Normal).clicked();
            if cancel || ui.input(|i| i.key_pressed(Key::Escape)) {
                out.push(UiAction::Disconnect);
            }
        });
    });
}

fn sharing_status(ui: &mut Ui, m: &Model) {
    let p = palette(ui.ctx());
    let (color, text) = match m.host {
        HostState::Running { .. } if m.host_peers.is_empty() => (p.green, "Ready for connections".to_owned()),
        HostState::Running { .. } => (p.orange, match m.host_peers {
            [one] => format!("{} is connected", one.name),
            many => format!("{} connected", many.len()),
        }),
        HostState::Off => (p.tertiary, "Not sharing".to_owned()),
        HostState::Error(_) => (p.red, "Sharing failed".to_owned()),
    };
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        status_dot(ui, color, !matches!(m.host, HostState::Off));
        ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.secondary)).truncate());
    });
}

fn resolution_control(ui: &mut Ui, cfg: &mut AppConfig) {
    let labels = StreamResolution::ALL.map(StreamResolution::label);
    let mut i = StreamResolution::ALL.iter().position(|r| *r == cfg.resolution).unwrap_or(1);
    if segmented(ui, "resolution", &labels, &mut i) {
        cfg.resolution = StreamResolution::ALL[i];
    }
}

fn bitrate_control(ui: &mut Ui, cfg: &mut AppConfig) {
    let labels = BITRATES.map(|b| b.to_string());
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let mut i = BITRATES.iter().position(|b| *b >= cfg.max_bitrate_mbps).unwrap_or(BITRATES.len() - 1);
    if segmented(ui, "bitrate", &labels, &mut i) {
        cfg.max_bitrate_mbps = BITRATES[i];
    }
}

fn keyboard_hint(mode: ImePipelineMode) -> &'static str {
    match mode {
        ImePipelineMode::HostHardwareScancode => "For Avro on the other PC",
        ImePipelineMode::ClientComposedUnicode if MAC => "For a Bangla layout on this Mac",
        ImePipelineMode::ClientComposedUnicode => "For Avro on this PC",
    }
}

fn stats_text(s: &StreamStats) -> String {
    if s.width == 0 {
        return "No picture yet".into();
    }
    format!(
        "{} × {} · {:.0} fps · {:.1} Mbps · {}\nNetwork {:.0} ms · decoding {:.1} ms",
        s.width, s.height, s.fps, s.mbps, s.codec, s.rtt_ms, s.decode_ms
    )
}

fn last_seen(then: u64, now: u64) -> String {
    let secs = now.saturating_sub(then);
    let plural = |n: u64, unit: &str| format!("Last used {n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs {
        _ if then == 0 => "Not used yet".into(),
        0..=3599 => "Used recently".into(),
        3600..=86_399 => plural(secs / 3600, "hour"),
        _ => plural(secs / 86_400, "day"),
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, Pos2, RawInput, Rect};

    #[test]
    fn the_quality_menu_stays_open_until_a_click_elsewhere() {
        let (client, stats) = (ClientState::Connected { name: "Desk".into() }, StreamStats::default());
        let model = Model {
            host: &HostState::Off,
            host_peers: &[],
            approval: None,
            client: &client,
            stats: &stats,
            caps: Capabilities::TRUSTED_FULL,
            has_picture: true,
            monitors: &[],
            active_monitor: 0,
            transfers: &[],
            nearby: &[],
            peers: &[],
            pairing: None,
            autostart: false,
            missing: &[],
            fullscreen: false,
            drop_dir: "",
            now_unix: 0,
        };
        let ctx = Context::default();
        install_fonts(&ctx);
        apply_theme(&ctx, true);
        let (mut ui, mut cfg, mut time) = (AppUi::default(), AppConfig::default(), 0.0);
        let mut frame = |events: Vec<Event>, seconds: f64| {
            time += seconds;
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(980.0, 680.0)));
            let _ = ctx.run(RawInput { screen_rect, time: Some(time), events, ..Default::default() }, |ctx| {
                ui.show(ctx, &model, &mut cfg);
            });
            let open = |id: &str| ctx.data(|d| d.get_temp::<bool>(Id::new(id))).unwrap_or(false);
            (open("menu_open"), open("toolbar_open"), cfg.max_bitrate_mbps)
        };
        let button = |pos: Pos2, pressed: bool| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut click = |x: f32, y: f32| {
            let pos = Pos2::new(x, y);
            frame(vec![Event::PointerMoved(pos)], 0.05);
            frame(vec![button(pos, true)], 0.05);
            frame(vec![button(pos, false)], 0.05);
            // Longer than the toolbar stays by itself.
            (0..8).map(|_| frame(Vec::new(), 1.0)).last().expect("frames")
        };
        // The first thing in the bar that can be clicked is the menu's button.
        let x = (200..700).step_by(15).map(|x| x as f32).find(|x| click(*x, 28.0).0).expect("menu opens");
        let choices: Vec<_> = (0..4).map(|i| click(x + 10.0 + 50.0 * i as f32, 158.0)).collect();
        assert!(choices.iter().all(|c| c.0 && c.1), "{choices:?}");
        assert!(choices.windows(2).any(|c| c[0].2 != c[1].2), "no choice was made: {choices:?}");
        let (menu, toolbar, _) = click(300.0, 600.0);
        assert!(!menu && !toolbar);
    }
}
