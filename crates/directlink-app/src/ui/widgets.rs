//! Look and building blocks of the interface: colours, fonts, icons and controls.

use egui::{
    Align, Align2, Area, Color32, Context, FontFamily, FontId, Frame, Id,
    LayerId, Layout, Margin, Mesh, Order, Painter, Pos2, Rect, Response, RichText, Rounding, Sense,
    Shadow, Shape, Stroke, TextEdit, Ui, UiBuilder, Vec2, WidgetInfo, WidgetType,
};

#[cfg(not(target_os = "macos"))]
use egui::{FontData, FontDefinitions};

pub struct Palette {
    pub window: Color32,
    pub sidebar: Color32,
    pub card: Color32,
    /// Track of switches, segments and progress bars.
    pub track: Color32,
    /// Raised controls, from top to bottom.
    pub control: [Color32; 2],
    pub hover: Color32,
    pub knob: Color32,
    pub border: Color32,
    pub text: Color32,
    pub secondary: Color32,
    pub tertiary: Color32,
    pub accent: Color32,
    /// Top of accent-coloured controls.
    pub accent_light: Color32,
    pub green: Color32,
    pub orange: Color32,
    pub red: Color32,
    /// Opacity of shadows.
    pub shadow: f32,
}

pub const DARK: Palette = Palette {
    window: Color32::from_rgb(21, 21, 25),
    sidebar: Color32::from_rgb(31, 31, 37),
    card: Color32::from_rgb(36, 36, 42),
    track: Color32::from_rgb(54, 54, 62),
    control: [Color32::from_rgb(76, 76, 85), Color32::from_rgb(64, 64, 72)],
    hover: Color32::from_rgba_premultiplied(18, 18, 18, 18),
    knob: Color32::from_rgb(106, 106, 117),
    border: Color32::from_rgba_premultiplied(22, 22, 22, 22),
    text: Color32::from_rgb(245, 245, 247),
    secondary: Color32::from_rgb(169, 169, 178),
    tertiary: Color32::from_rgb(122, 122, 132),
    accent: Color32::from_rgb(28, 105, 238),
    accent_light: Color32::from_rgb(64, 139, 255),
    green: Color32::from_rgb(48, 209, 88),
    orange: Color32::from_rgb(255, 159, 10),
    red: Color32::from_rgb(255, 105, 97),
    shadow: 0.42,
};

pub const LIGHT: Palette = Palette {
    window: Color32::from_rgb(240, 241, 246),
    sidebar: Color32::from_rgb(250, 250, 253),
    card: Color32::WHITE,
    track: Color32::from_rgb(229, 230, 237),
    control: [Color32::WHITE, Color32::from_rgb(247, 247, 250)],
    hover: Color32::from_rgba_premultiplied(0, 0, 0, 13),
    knob: Color32::WHITE,
    border: Color32::from_rgba_premultiplied(0, 0, 0, 22),
    text: Color32::from_rgb(27, 27, 31),
    secondary: Color32::from_rgb(97, 97, 106),
    tertiary: Color32::from_rgb(150, 150, 160),
    accent: Color32::from_rgb(10, 92, 224),
    accent_light: Color32::from_rgb(38, 124, 250),
    green: Color32::from_rgb(40, 180, 78),
    orange: Color32::from_rgb(235, 130, 0),
    red: Color32::from_rgb(208, 36, 28),
    shadow: 0.11,
};

/// Colours of row icons.
pub const BLUE: Color32 = Color32::from_rgb(38, 124, 250);
pub const INDIGO: Color32 = Color32::from_rgb(99, 91, 240);
pub const PURPLE: Color32 = Color32::from_rgb(168, 85, 235);
pub const PINK: Color32 = Color32::from_rgb(238, 72, 132);
pub const ORANGE: Color32 = Color32::from_rgb(245, 140, 32);
pub const GREEN: Color32 = Color32::from_rgb(42, 184, 92);
pub const TEAL: Color32 = Color32::from_rgb(18, 170, 184);
pub const GRAY: Color32 = Color32::from_rgb(128, 130, 142);
pub const RED: Color32 = Color32::from_rgb(232, 66, 60);

fn pick(dark: bool) -> &'static Palette {
    if dark {
        &DARK
    } else {
        &LIGHT
    }
}

pub fn palette(ctx: &Context) -> &'static Palette {
    pick(ctx.style().visuals.dark_mode)
}

fn pal(ui: &Ui) -> &'static Palette {
    pick(ui.visuals().dark_mode)
}

fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn icon_family() -> FontFamily {
    FontFamily::Name("icons".into())
}

pub fn semibold(text: &str, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, semibold_family()))
}

/// The Mac's system font, with Kohinoor for Bangla and Hindi, and Phosphor icons.
#[cfg(target_os = "macos")]
pub fn install_fonts(ctx: &Context) {
    ctx.set_fonts(super::mac_fonts::definitions(semibold_family(), icon_family()));
}

/// Segoe UI, with Nirmala UI for Bangla and other Indic scripts, and the icon font of Windows 11
/// or 10.
#[cfg(not(target_os = "macos"))]
pub fn install_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    let builtin = fonts.families[&FontFamily::Proportional].clone();
    let (mut regular, mut bold, mut icons) = (Vec::new(), Vec::new(), Vec::new());
    let windows = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    for (name, file) in [
        ("segoe", "segoeui.ttf"),
        ("segoe_semibold", "seguisb.ttf"),
        ("nirmala", "Nirmala.ttc"),
        ("icons", "SegoeIcons.ttf"),
        ("icons_win10", "segmdl2.ttf"),
    ] {
        if name == "icons_win10" && !icons.is_empty() {
            continue;
        }
        let Ok(bytes) = std::fs::read(format!(r"{windows}\Fonts\{file}")) else { continue };
        fonts.font_data.insert(name.into(), FontData::from_owned(bytes));
        match name {
            "segoe" => regular.push(name.to_owned()),
            "segoe_semibold" => bold.push(name.to_owned()),
            "nirmala" => {
                regular.push(name.to_owned());
                bold.push(name.to_owned());
            }
            _ => icons.push(name.to_owned()),
        }
    }
    for family in [&mut regular, &mut bold, &mut icons] {
        family.extend(builtin.iter().cloned());
    }
    fonts.families.insert(FontFamily::Proportional, regular);
    fonts.families.insert(semibold_family(), bold);
    fonts.families.insert(icon_family(), icons);
    ctx.set_fonts(fonts);
}

pub fn dark_visuals() -> egui::Visuals {
    visuals(true)
}

fn shadow(p: &Palette, offset: f32, blur: f32, strength: f32) -> Shadow {
    Shadow {
        offset: Vec2::new(0.0, offset),
        blur,
        spread: 0.0,
        color: Color32::from_black_alpha((255.0 * p.shadow * strength).min(255.0) as u8),
    }
}

fn visuals(dark: bool) -> egui::Visuals {
    let p = pick(dark);
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.override_text_color = Some(p.text);
    v.panel_fill = p.window;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0_f32, p.border);
    v.window_rounding = Rounding::same(14.0);
    v.menu_rounding = Rounding::same(12.0);
    v.popup_shadow = shadow(p, 8.0, 28.0, 1.5);
    v.window_shadow = shadow(p, 18.0, 56.0, 2.2);
    v.extreme_bg_color = if dark { Color32::from_rgb(25, 25, 30) } else { Color32::WHITE };
    v.selection.bg_fill = p.accent.gamma_multiply(0.45);
    v.selection.stroke = Stroke::new(1.5_f32, p.accent_light);
    let w = &mut v.widgets;
    for (state, fill, border) in [
        (&mut w.noninteractive, p.card, p.border),
        (&mut w.inactive, p.track, p.border),
        (&mut w.hovered, p.track, p.tertiary),
        (&mut w.active, p.track, p.accent_light),
        (&mut w.open, p.track, p.border),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0_f32, border);
        state.fg_stroke = Stroke::new(1.0_f32, p.text);
        state.rounding = Rounding::same(8.0);
        state.expansion = 0.0;
    }
    v
}

pub fn apply_theme(ctx: &Context, dark: bool) {
    ctx.style_mut(|s| {
        s.visuals = visuals(dark);
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(12.0, 5.0);
        s.spacing.menu_margin = Margin::same(12.0);
        s.interaction.selectable_labels = false;
        for (style, size) in [
            (egui::TextStyle::Body, 13.5),
            (egui::TextStyle::Button, 13.5),
            (egui::TextStyle::Small, 12.0),
        ] {
            s.text_styles.insert(style, FontId::new(size, FontFamily::Proportional));
        }
    });
}

// ---- Painting ----

/// White that lets most of what is below through. `Color32::from_white_alpha` comes out brighter.
fn veil(opacity: u8) -> Color32 {
    Color32::from_rgba_premultiplied(opacity, opacity, opacity, opacity)
}

/// Rounded rectangle filled from `a` to `b` along `direction`, with smooth edges.
fn gradient(painter: &Painter, rect: Rect, rounding: Rounding, direction: Vec2, a: Color32, b: Color32) {
    const STEPS: u32 = 10;
    let half_pixel = 0.5 / painter.ctx().pixels_per_point();
    let color = |p: Pos2| {
        let q = (p - rect.min) / rect.size();
        a.lerp_to_gamma(b, (q.dot(direction) / (direction.x + direction.y)).clamp(0.0, 1.0))
    };
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.center(), color(rect.center()));
    for (corner, inward, radius, start) in [
        (rect.right_bottom(), Vec2::new(-1.0, -1.0), rounding.se, 0.0),
        (rect.left_bottom(), Vec2::new(1.0, -1.0), rounding.sw, 90.0),
        (rect.left_top(), Vec2::new(1.0, 1.0), rounding.nw, 180.0),
        (rect.right_top(), Vec2::new(-1.0, 1.0), rounding.ne, 270.0f32),
    ] {
        for i in 0..=STEPS {
            let normal = Vec2::angled((start + 90.0 * i as f32 / STEPS as f32).to_radians());
            let edge = corner + inward * radius + normal * radius;
            mesh.colored_vertex(edge - normal * half_pixel, color(edge));
            mesh.colored_vertex(edge + normal * half_pixel, Color32::TRANSPARENT);
        }
    }
    let n = 4 * (STEPS + 1);
    for i in 0..n {
        let (inner, next) = (1 + 2 * i, 1 + 2 * ((i + 1) % n));
        mesh.add_triangle(0, inner, next);
        mesh.add_triangle(inner, inner + 1, next);
        mesh.add_triangle(next, inner + 1, next + 1);
    }
    painter.add(Shape::mesh(mesh));
}

fn lighter(c: Color32, by: f32) -> Color32 {
    c.lerp_to_gamma(Color32::WHITE, by)
}

/// Round spot of colour that fades out.
fn glow(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    const STEPS: u32 = 48;
    let mut mesh = Mesh::default();
    mesh.colored_vertex(center, color);
    for (r, strength) in [(0.5, 0.32), (1.0, 0.0)] {
        for i in 0..STEPS {
            let out = Vec2::angled(i as f32 / STEPS as f32 * std::f32::consts::TAU);
            mesh.colored_vertex(center + out * radius * r, color.gamma_multiply(strength));
        }
    }
    for i in 0..STEPS {
        let (a, b) = (1 + i, 1 + (i + 1) % STEPS);
        mesh.add_triangle(0, a, b);
        mesh.add_triangle(a, a + STEPS, b);
        mesh.add_triangle(b, a + STEPS, b + STEPS);
    }
    painter.add(Shape::mesh(mesh));
}

/// Window background: plain at the top, where it meets the title bar, with a hint of colour below.
pub fn backdrop(ctx: &Context) {
    let p = palette(ctx);
    let painter = ctx.layer_painter(LayerId::background());
    let r = ctx.screen_rect();
    painter.rect_filled(r, 0.0, p.window);
    let strength = if ctx.style().visuals.dark_mode { 0.20 } else { 0.15 };
    let radius = (r.height() * 0.95).min(r.width() * 0.8);
    glow(&painter, r.right_bottom(), radius, INDIGO.gamma_multiply(strength));
    glow(&painter, r.left_bottom() + Vec2::new(r.width() * 0.3, 0.0), radius * 0.8, BLUE.gamma_multiply(strength * 0.8));
}

/// The app icon. `build.rs` draws the same thing for Windows.
pub fn logo(painter: &Painter, rect: Rect) {
    let k = rect.width() / 256.0;
    let area = |l: f32, t: f32, r: f32, b: f32| {
        Rect::from_min_max(rect.min + Vec2::new(l, t) * k, rect.min + Vec2::new(r, b) * k)
    };
    let (a, b) = (Color32::from_rgb(56, 172, 255), Color32::from_rgb(98, 62, 238));
    let tile = area(10.0, 10.0, 246.0, 246.0);
    gradient(painter, tile, Rounding::same(56.0 * k), Vec2::splat(1.0), a, b);
    painter.rect_filled(area(44.0, 58.0, 164.0, 148.0), 16.0 * k, a.lerp_to_gamma(b, 0.4).lerp_to_gamma(Color32::WHITE, 0.58));
    painter.rect_filled(area(81.0, 91.0, 223.0, 203.0), 26.0 * k, a.lerp_to_gamma(b, 0.56));
    painter.rect_filled(area(92.0, 102.0, 212.0, 192.0), 16.0 * k, Color32::WHITE);
    let pointer = [(132.0, 118.0), (168.0, 158.0), (146.0, 161.0), (132.0, 174.0)];
    let points = pointer.iter().map(|&(x, y)| rect.min + Vec2::new(x, y) * k).collect();
    painter.add(Shape::convex_polygon(points, a.lerp_to_gamma(b, 0.56), Stroke::NONE));
}

/// White icon on a coloured tile.
fn badge_at(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let rounding = Rounding::same(rect.width() * 0.27);
    gradient(painter, rect, rounding, Vec2::new(0.0, 1.0), lighter(color, 0.16), color);
    draw_icon(painter, icon, rect.center(), rect.width() * 0.54, Color32::WHITE);
}

pub fn badge(ui: &mut Ui, icon: Icon, color: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    badge_at(ui.painter(), rect, icon, color);
}

/// 0 to 1 as the pointer arrives.
fn hover_amount(ui: &Ui, r: &Response) -> f32 {
    ui.ctx().animate_bool_with_time(r.id.with("hover"), r.hovered() || r.has_focus(), 0.12)
}

// ---- Text ----

pub fn page_title(ui: &mut Ui, text: &str) {
    ui.label(semibold(text, 26.0).color(pal(ui).text));
}

pub fn section_title(ui: &mut Ui, text: &str) {
    ui.add_space(18.0);
    ui.label(semibold(text, 13.5).color(pal(ui).text));
    ui.add_space(3.0);
}

pub fn dialog_title(ui: &mut Ui, text: &str) {
    ui.label(semibold(text, 17.0).color(pal(ui).text));
}

pub fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(12.5).color(pal(ui).secondary));
}

pub fn error_text(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(pal(ui).red));
}

fn truncated(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    ui.fonts(|f| f.layout_job(job))
}

// ---- Containers ----

/// Floating panel at the left edge of the window.
pub fn sidebar_frame(ctx: &Context) -> Frame {
    let p = palette(ctx);
    Frame::none()
        .fill(p.sidebar)
        .stroke(Stroke::new(1.0_f32, p.border))
        .rounding(16.0)
        .shadow(shadow(p, 4.0, 18.0, 0.8))
        .inner_margin(Margin::symmetric(10.0, 14.0))
}

fn card_frame(ui: &Ui, vertical: f32) -> Frame {
    let p = pal(ui);
    Frame::none()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .rounding(14.0)
        .shadow(shadow(p, 3.0, 14.0, 0.7))
        .inner_margin(Margin::symmetric(14.0, vertical))
}

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    card_frame(ui, 14.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Card holding [`row`]s divided by [`separator`]s.
pub fn group(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    card_frame(ui, 4.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        add(ui);
    });
}

/// Where the text of a [`row`] starts, after its icon.
const ROW_TEXT: f32 = 42.0;

pub fn separator(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    let x = r.left() + ROW_TEXT..=r.right();
    ui.painter().hline(x, r.center().y, Stroke::new(1.0_f32, pal(ui).border));
}

/// Icon, title and optional second line on the left, a control on the right.
pub fn row(ui: &mut Ui, icon: (Icon, Color32), title: &str, sub: &str, control: impl FnOnce(&mut Ui)) {
    let height = if sub.is_empty() { 48.0 } else { 56.0 };
    let size = Vec2::new(ui.available_width(), height);
    ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_height(height);
        control(ui);
        let p = pal(ui);
        let rest = ui.available_rect_before_wrap();
        let tile = Rect::from_center_size(Pos2::new(rest.left() + 15.0, rest.center().y), Vec2::splat(30.0));
        badge_at(ui.painter(), tile, icon.0, icon.1);
        let left = rest.left() + ROW_TEXT;
        let width = rest.width() - ROW_TEXT - 12.0;
        let title = truncated(ui, title, FontId::proportional(13.5), p.text, width);
        if sub.is_empty() {
            let y = rest.center().y - title.size().y / 2.0;
            ui.painter().galley(Pos2::new(left, y), title, p.text);
        } else {
            let sub = truncated(ui, sub, FontId::proportional(12.0), p.secondary, width);
            let y = rest.center().y - (title.size().y + sub.size().y + 1.0) / 2.0;
            let sub_y = y + title.size().y + 1.0;
            ui.painter().galley(Pos2::new(left, y), title, p.text);
            ui.painter().galley(Pos2::new(left, sub_y), sub, p.secondary);
        }
    });
}

/// Card in a floating layer, for transfers and notices.
pub fn floating_card(ui: &mut Ui, width: f32, icon: (Icon, Color32), add: impl FnOnce(&mut Ui)) {
    let p = pal(ui);
    Frame::none()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .rounding(14.0)
        .shadow(ui.visuals().popup_shadow)
        .inner_margin(Margin::symmetric(12.0, 11.0))
        .show(ui, |ui| {
            ui.set_width(width - 24.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 11.0;
                badge(ui, icon.0, icon.1, 32.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.set_width(ui.available_width());
                    add(ui);
                });
            });
        });
}

pub fn toolbar_frame() -> Frame {
    Frame::none()
        .fill(Color32::from_rgba_unmultiplied(28, 28, 34, 240))
        .stroke(Stroke::new(1.0_f32, veil(40)))
        .rounding(16.0)
        .inner_margin(Margin::symmetric(8.0, 7.0))
        .shadow(shadow(&DARK, 8.0, 28.0, 1.1))
}

/// Centered dialog. Everything behind it is dimmed and does not react.
pub fn dialog(ctx: &Context, id: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    let screen = ctx.screen_rect();
    Area::new(Id::new((id, "dim")))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (r, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            let dim = if ui.visuals().dark_mode { 130 } else { 70 };
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha(dim));
        });
    let area = Area::new(Id::new(id))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::new(0.0, -20.0))
        .show(ctx, |ui| {
            let p = pal(ui);
            Frame::none()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border))
                .rounding(18.0)
                .shadow(ui.visuals().window_shadow)
                .inner_margin(Margin::same(22.0))
                .show(ui, |ui| {
                    ui.set_width(width - 44.0);
                    add(ui);
                });
        });
    ctx.move_to_top(area.response.layer_id);
}

/// Message in the middle of the remote screen.
pub fn center_message(ctx: &Context, text: &str, busy: bool) {
    Area::new(Id::new("center_message"))
        .order(Order::Middle)
        .interactable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                if busy {
                    ui.add(egui::Spinner::new().size(28.0).color(Color32::WHITE));
                    ui.add_space(8.0);
                }
                ui.label(RichText::new(text).size(15.0).color(Color32::from_gray(220)));
            });
        });
}

/// Returns true when dismissed.
pub fn error_banner(ui: &mut Ui, text: &str) -> bool {
    let p = pal(ui);
    Frame::none()
        .fill(p.card.lerp_to_gamma(p.red, 0.12))
        .stroke(Stroke::new(1.0_f32, p.red.gamma_multiply(0.4)))
        .rounding(14.0)
        .shadow(shadow(p, 3.0, 14.0, 0.7))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(30.0);
                badge(ui, Icon::Warning, RED, 30.0);
                ui.add_space(4.0);
                let text_width = ui.available_width() - 80.0;
                ui.allocate_ui(Vec2::new(text_width, 20.0), |ui| {
                    ui.set_width(text_width);
                    ui.add(egui::Label::new(RichText::new(text).color(p.text)).wrap());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    button(ui, "OK", ButtonKind::Normal).clicked()
                })
                .inner
            })
            .inner
        })
        .inner
}

// ---- Controls ----

fn focus_ring(ui: &Ui, r: &Response, rounding: f32) {
    if r.has_focus() {
        let stroke = Stroke::new(2.0_f32, pal(ui).accent_light.gamma_multiply(0.7));
        ui.painter().rect_stroke(r.rect.expand(2.5), rounding + 2.5, stroke);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Normal,
    Danger,
}

pub fn button(ui: &mut Ui, text: &str, kind: ButtonKind) -> Response {
    const ROUNDING: f32 = 9.0;
    let p = pal(ui);
    let (font, text_color) = match kind {
        ButtonKind::Primary => (FontId::new(13.5, semibold_family()), Color32::WHITE),
        ButtonKind::Normal => (FontId::proportional(13.5), p.text),
        ButtonKind::Danger => (FontId::proportional(13.5), p.red),
    };
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, text_color);
    let size = Vec2::new(galley.size().x + 28.0, 30.0);
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), text));
    let hover = hover_amount(ui, &r);
    let pressed = r.is_pointer_button_down_on();
    let painter = ui.painter();
    let rounding = Rounding::same(ROUNDING);
    let down = Vec2::new(0.0, 1.0);
    if kind == ButtonKind::Primary {
        let halo = Shadow {
            offset: Vec2::new(0.0, 2.0),
            blur: 9.0 + 5.0 * hover,
            spread: 0.0,
            color: p.accent.gamma_multiply(0.38),
        };
        painter.add(halo.as_shape(rect, rounding));
        let shade = |c: Color32| if pressed { c.lerp_to_gamma(Color32::BLACK, 0.16) } else { lighter(c, 0.10 * hover) };
        gradient(painter, rect, rounding, down, shade(p.accent_light), shade(p.accent));
    } else {
        painter.add(shadow(p, 1.0, 4.0, 0.8).as_shape(rect, rounding));
        let shade = |c: Color32| c.lerp_to_gamma(p.tertiary, if pressed { 0.30 } else { 0.14 * hover });
        gradient(painter, rect, rounding, down, shade(p.control[0]), shade(p.control[1]));
        painter.rect_stroke(rect, rounding, Stroke::new(1.0_f32, p.border));
    }
    painter.galley(rect.center() - galley.size() / 2.0, galley, text_color);
    focus_ring(ui, &r, ROUNDING);
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Returns true when switched.
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> bool {
    let (rect, r) = ui.allocate_exact_size(Vec2::new(44.0, 26.0), Sense::click());
    if r.clicked() {
        *on = !*on;
    }
    r.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, ui.is_enabled(), *on, label));
    let p = pal(ui);
    let t = ui.ctx().animate_bool_responsive(r.id, *on);
    let off = if ui.visuals().dark_mode { Color32::from_rgb(78, 78, 88) } else { Color32::from_rgb(205, 206, 214) };
    let (top, bottom) = (off.lerp_to_gamma(p.green, t), off.lerp_to_gamma(lighter(p.green, 0.14), t));
    gradient(ui.painter(), rect, Rounding::same(13.0), Vec2::new(0.0, 1.0), top, bottom);
    let x = egui::lerp(rect.left() + 13.0..=rect.right() - 13.0, t);
    let knob = Rect::from_center_size(Pos2::new(x, rect.center().y), Vec2::splat(22.0));
    let drop = Shadow { offset: Vec2::new(0.0, 1.5), blur: 5.0, spread: 0.0, color: Color32::from_black_alpha(70) };
    ui.painter().add(drop.as_shape(knob, Rounding::same(11.0)));
    ui.painter().circle_filled(knob.center(), 11.0, Color32::WHITE);
    focus_ring(ui, &r, 13.0);
    r.clicked()
}

/// One choice out of a few. Returns true when changed.
pub fn segmented(ui: &mut Ui, id: &str, labels: &[&str], selected: &mut usize) -> bool {
    let p = pal(ui);
    let font = FontId::proportional(13.0);
    let galleys: Vec<_> = labels
        .iter()
        .map(|l| ui.painter().layout_no_wrap((*l).to_owned(), font.clone(), p.text))
        .collect();
    let widths: Vec<f32> = galleys.iter().map(|g| (g.size().x + 24.0).max(34.0)).collect();
    let size = Vec2::new(widths.iter().sum::<f32>() + 4.0, 30.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, 9.0, p.track);

    let cell = |i: usize| {
        let x = rect.left() + 2.0 + widths[..i].iter().sum::<f32>();
        Rect::from_min_size(Pos2::new(x, rect.top() + 2.0), Vec2::new(widths[i], 26.0))
    };
    let mut changed = false;
    let mut responses = Vec::with_capacity(labels.len());
    for (i, label) in labels.iter().enumerate() {
        let r = ui.interact(cell(i), ui.id().with((id, i)), Sense::click());
        if r.clicked() && i != *selected {
            *selected = i;
            changed = true;
        }
        r.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, ui.is_enabled(), i == *selected, *label));
        responses.push(r);
    }
    // The raised part slides to the new choice. Its place is relative, so scrolling does not move it.
    if let Some(i) = Some(*selected).filter(|i| *i < labels.len()) {
        let slide = |what: &str, to: f32| ui.ctx().animate_value_with_time(ui.id().with((id, what)), to, 0.14);
        let left = rect.left() + slide("left", cell(i).left() - rect.left());
        let pill = Rect::from_min_size(Pos2::new(left, cell(i).top()), Vec2::new(slide("width", widths[i]), 26.0));
        ui.painter().add(shadow(p, 1.0, 5.0, 1.1).as_shape(pill, Rounding::same(7.5)));
        ui.painter().rect_filled(pill, 7.5, p.knob);
    }
    for (i, (galley, r)) in galleys.into_iter().zip(&responses).enumerate() {
        if r.hovered() && i != *selected {
            ui.painter().rect_filled(r.rect, 7.5, p.hover);
        }
        ui.painter().galley(r.rect.center() - galley.size() / 2.0, galley, p.text);
        focus_ring(ui, r, 7.5);
    }
    changed
}

pub fn text_field(ui: &mut Ui, text: &mut String, placeholder: &str) -> Response {
    ui.add(
        TextEdit::singleline(text)
            .hint_text(RichText::new(placeholder).color(pal(ui).secondary.gamma_multiply(0.75)))
            .desired_width(ui.available_width())
            .margin(Margin::symmetric(11.0, 8.0)),
    )
}

/// Shortcut shown as keys. For right-to-left layouts.
pub fn keycaps(ui: &mut Ui, keys: &[&str]) {
    let p = pal(ui);
    ui.spacing_mut().item_spacing.x = 5.0;
    for key in keys.iter().rev() {
        let galley = ui.painter().layout_no_wrap((*key).to_owned(), FontId::proportional(12.0), p.secondary);
        let size = Vec2::new((galley.size().x + 14.0).max(25.0), 24.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let rounding = Rounding::same(6.0);
        ui.painter().add(shadow(p, 1.5, 2.0, 1.2).as_shape(rect, rounding));
        gradient(ui.painter(), rect, rounding, Vec2::new(0.0, 1.0), p.control[0], p.control[1]);
        ui.painter().rect_stroke(rect, rounding, Stroke::new(1.0_f32, p.border));
        ui.painter().galley(rect.center() - galley.size() / 2.0, galley, p.secondary);
    }
}

fn digit_box(ui: &Ui, rect: Rect, digit: Option<char>, stroke: Stroke, size: f32) {
    let p = pal(ui);
    ui.painter().rect(rect, 11.0, ui.visuals().extreme_bg_color, stroke);
    if let Some(d) = digit {
        let font = FontId::new(size, semibold_family());
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, d, font, p.text);
    }
}

/// Left edges of six boxes with a wider gap in the middle.
fn digit_x(i: usize, cell: f32) -> f32 {
    i as f32 * (cell + 8.0) + if i >= 3 { 10.0 } else { 0.0 }
}

/// Six separate digit boxes backed by one invisible text field, so that paste works.
pub fn code_field(ui: &mut Ui, code: &mut String, focus: bool) {
    let p = pal(ui);
    let width = ui.available_width();
    let cell = (width - 50.0) / 6.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 56.0), Sense::hover());
    let edit = TextEdit::singleline(code)
        .frame(false)
        .text_color(Color32::TRANSPARENT)
        .desired_width(width);
    let r = ui
        .scope(|ui| {
            ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
            ui.visuals_mut().selection.bg_fill = Color32::TRANSPARENT;
            ui.visuals_mut().override_text_color = None;
            ui.put(rect, edit)
        })
        .inner;
    if focus {
        r.request_focus();
    }
    code.retain(|c| c.is_ascii_digit());
    code.truncate(6);
    let digits: Vec<char> = code.chars().collect();
    for i in 0..6 {
        let min = rect.min + Vec2::new(digit_x(i, cell), 0.0);
        let current = r.has_focus() && i == digits.len().min(5);
        let stroke = if current { Stroke::new(2.0_f32, p.accent_light) } else { Stroke::new(1.0_f32, p.tertiary) };
        digit_box(ui, Rect::from_min_size(min, Vec2::new(cell, 56.0)), digits.get(i).copied(), stroke, 25.0);
    }
}

/// A pairing code to read out.
pub fn code_display(ui: &mut Ui, code: &str) {
    const CELL: Vec2 = Vec2::new(48.0, 62.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(digit_x(5, CELL.x) + CELL.x, CELL.y), Sense::hover());
    for (i, d) in code.chars().take(6).enumerate() {
        let min = rect.min + Vec2::new(digit_x(i, CELL.x), 0.0);
        digit_box(ui, Rect::from_min_size(min, CELL), Some(d), Stroke::new(1.0_f32, pal(ui).border), 32.0);
    }
}

pub fn progress_bar(ui: &mut Ui, progress: f32) {
    let p = pal(ui);
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), Sense::hover());
    ui.painter().rect_filled(r, 3.0, p.track);
    let mut done = r;
    done.set_width((r.width() * progress.clamp(0.0, 1.0)).max(6.0));
    gradient(ui.painter(), done, Rounding::same(3.0), Vec2::new(1.0, 0.0), p.accent, p.accent_light);
}

pub fn sidebar_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let p = pal(ui);
    let (rect, r) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::click());
    r.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, label));
    let rounding = Rounding::same(10.0);
    if selected {
        let halo = Shadow { offset: Vec2::new(0.0, 2.0), blur: 10.0, spread: 0.0, color: p.accent.gamma_multiply(0.35) };
        ui.painter().add(halo.as_shape(rect, rounding));
        gradient(ui.painter(), rect, rounding, Vec2::new(0.0, 1.0), p.accent_light, p.accent);
    } else {
        ui.painter().rect_filled(rect, rounding, p.hover.gamma_multiply(hover_amount(ui, &r)));
    }
    let (color, icon_color) = if selected { (Color32::WHITE, Color32::WHITE) } else { (p.text, p.accent_light) };
    draw_icon(ui.painter(), icon, Pos2::new(rect.left() + 21.0, rect.center().y), 17.0, icon_color);
    let font = if selected { FontId::new(13.5, semibold_family()) } else { FontId::proportional(13.5) };
    ui.painter().text(Pos2::new(rect.left() + 40.0, rect.center().y), Align2::LEFT_CENTER, label, font, color);
    focus_ring(ui, &r, 10.0);
    r
}

pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    let (rect, r) = ui.allocate_exact_size(Vec2::new(34.0, 30.0), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), tip));
    let p = pal(ui);
    ui.painter().rect_filled(rect, 9.0, p.hover.gamma_multiply(1.4 * hover_amount(ui, &r)));
    let color = if ui.is_enabled() { p.text } else { p.tertiary };
    draw_icon(ui.painter(), icon, rect.center(), 16.0, color);
    focus_ring(ui, &r, 9.0);
    r.on_hover_text(tip)
}

/// A saved computer. The tile itself is the connect button, and `menu` fills its "…" menu.
pub fn computer_tile(
    ui: &mut Ui,
    width: f32,
    name: &str,
    sub: &str,
    online: bool,
    index: usize,
    menu: impl FnOnce(&mut Ui),
) -> Response {
    const ROUNDING: f32 = 16.0;
    const COLORS: [(Color32, Color32); 5] =
        [(BLUE, PURPLE), (TEAL, BLUE), (ORANGE, PINK), (GREEN, TEAL), (PURPLE, PINK)];
    let p = pal(ui);
    let (slot, r) = ui.allocate_exact_size(Vec2::new(width, 178.0), Sense::click());
    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, format!("Connect to {name}")));
    let hover = hover_amount(ui, &r);
    let rect = slot.translate(Vec2::new(0.0, -3.0 * hover));
    let painter = ui.painter();
    painter.add(shadow(p, 3.0 + 7.0 * hover, 14.0 + 16.0 * hover, 0.7 + 0.7 * hover).as_shape(rect, Rounding::same(ROUNDING)));
    painter.rect(rect, ROUNDING, p.card, Stroke::new(1.0_f32, p.border));

    let art = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + 108.0));
    let top = Rounding { nw: ROUNDING, ne: ROUNDING, sw: 0.0, se: 0.0 };
    let (a, b) = COLORS[index % COLORS.len()];
    // Computers that are not around keep a trace of their colour.
    let fade = |c: Color32| if online { c } else { c.lerp_to_gamma(p.track.lerp_to_gamma(GRAY, 0.55), 0.78) };
    gradient(painter, art, top, Vec2::splat(1.0), lighter(fade(a), 0.08), fade(b));
    let inside = painter.with_clip_rect(art.intersect(painter.clip_rect()));
    inside.circle_filled(art.right_bottom() + Vec2::new(-26.0, 12.0), 62.0, veil(30));
    inside.circle_filled(art.left_bottom() + Vec2::new(34.0, 30.0), 54.0, veil(24));
    draw_icon(painter, Icon::Monitor, art.center() + Vec2::new(0.0, 4.0), 46.0 + 3.0 * hover, veil(if online { 245 } else { 205 }));
    if online {
        let label = painter.layout_no_wrap("Online".into(), FontId::new(11.5, semibold_family()), Color32::WHITE);
        let chip = Rect::from_min_size(rect.min + Vec2::splat(10.0), Vec2::new(label.size().x + 27.0, 21.0));
        painter.rect_filled(chip, 10.5, Color32::from_black_alpha(85));
        painter.circle_filled(Pos2::new(chip.left() + 11.0, chip.center().y), 3.5, DARK.green);
        painter.galley(Pos2::new(chip.left() + 19.0, chip.center().y - label.size().y / 2.0), label, Color32::WHITE);
    }

    let left = rect.left() + 14.0;
    let title = truncated(ui, name, FontId::new(14.5, semibold_family()), p.text, width - 28.0);
    painter.galley(Pos2::new(left, art.bottom() + 12.0), title, p.text);
    let (line, color) = if r.hovered() { ("Click to connect", p.accent_light) } else { (sub, p.secondary) };
    painter.text(Pos2::new(left, rect.bottom() - 20.0), Align2::LEFT_CENTER, line, FontId::proportional(12.0), color);
    focus_ring(ui, &r, ROUNDING);

    let corner = Rect::from_min_size(Pos2::new(rect.right() - 40.0, rect.top() + 8.0), Vec2::new(32.0, 24.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(corner).id_salt(("tile_menu", index)));
    child.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
    let states = &mut child.visuals_mut().widgets;
    for (state, fill) in [
        (&mut states.inactive, Color32::TRANSPARENT),
        (&mut states.hovered, Color32::from_black_alpha(70)),
        (&mut states.active, Color32::from_black_alpha(100)),
        (&mut states.open, Color32::from_black_alpha(100)),
    ] {
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::NONE;
    }
    child.menu_button(glyph(Icon::More, 15.0).color(Color32::WHITE), menu);
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Status light with a soft halo.
pub fn status_dot(ui: &mut Ui, color: Color32, lit: bool) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    if lit {
        ui.painter().circle_filled(r.center(), 7.0, color.gamma_multiply(0.25));
    }
    ui.painter().circle_filled(r.center(), 4.0, color);
}

// ---- Icons ----

/// Glyphs that the icon fonts of Windows 10 and 11 share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Monitor = 0xE7F4,
    Laptop = 0xE7F8,
    ThisPc = 0xE977,
    Gear = 0xE713,
    Sound = 0xE767,
    Muted = 0xE74F,
    Send = 0xE898,
    Receive = 0xE896,
    Expand = 0xE740,
    Shrink = 0xE73F,
    Pin = 0xE718,
    Pinned = 0xE840,
    Keyboard = 0xE765,
    Mouse = 0xE962,
    Clipboard = 0xE77F,
    Speed = 0xEC4A,
    Resolution = 0xE9A6,
    Power = 0xE7E8,
    Link = 0xE71B,
    Folder = 0xE8B7,
    Eye = 0xE7B3,
    Key = 0xE8D7,
    Person = 0xE77B,
    Help = 0xE897,
    Edit = 0xE70F,
    Palette = 0xE790,
    Close = 0xE711,
    More = 0xE712,
    Done = 0xE73E,
    Warning = 0xE7BA,
    Info = 0xE946,
    Share = 0xEC05,
}

fn glyph(icon: Icon, size: f32) -> RichText {
    RichText::new(icon_char(icon)).font(FontId::new(size, icon_family()))
}

#[cfg(not(target_os = "macos"))]
fn icon_char(icon: Icon) -> char {
    char::from_u32(icon as u32).unwrap_or(' ')
}

/// Microsoft's icon font may not be used on a Mac, so these come from Phosphor.
#[cfg(target_os = "macos")]
fn icon_char(icon: Icon) -> char {
    use egui_phosphor::regular as ph;
    let glyph = match icon {
        Icon::Monitor => ph::MONITOR,
        Icon::Laptop => ph::LAPTOP,
        Icon::ThisPc => ph::DESKTOP_TOWER,
        Icon::Gear => ph::GEAR_SIX,
        Icon::Sound => ph::SPEAKER_HIGH,
        Icon::Muted => ph::SPEAKER_SLASH,
        Icon::Send => ph::UPLOAD_SIMPLE,
        Icon::Receive => ph::DOWNLOAD_SIMPLE,
        Icon::Expand => ph::ARROWS_OUT_SIMPLE,
        Icon::Shrink => ph::ARROWS_IN_SIMPLE,
        Icon::Pin => ph::PUSH_PIN,
        Icon::Pinned => ph::PUSH_PIN_SLASH,
        Icon::Keyboard => ph::KEYBOARD,
        Icon::Mouse => ph::MOUSE,
        Icon::Clipboard => ph::CLIPBOARD_TEXT,
        Icon::Speed => ph::GAUGE,
        Icon::Resolution => ph::FRAME_CORNERS,
        Icon::Power => ph::POWER,
        Icon::Link => ph::LINK,
        Icon::Folder => ph::FOLDER,
        Icon::Eye => ph::EYE,
        Icon::Key => ph::KEY,
        Icon::Person => ph::USER,
        Icon::Help => ph::QUESTION,
        Icon::Edit => ph::PENCIL_SIMPLE,
        Icon::Palette => ph::PALETTE,
        Icon::Close => ph::X,
        Icon::More => ph::DOTS_THREE,
        Icon::Done => ph::CHECK,
        Icon::Warning => ph::WARNING,
        Icon::Info => ph::INFO,
        Icon::Share => ph::SHARE_NETWORK,
    };
    glyph.chars().next().unwrap_or(' ')
}

pub fn draw_icon(painter: &Painter, icon: Icon, center: Pos2, size: f32, color: Color32) {
    let galley = painter.layout_no_wrap(icon_char(icon).into(), FontId::new(size, icon_family()), color);
    // Center what is visible. Line height and baseline differ between the fonts.
    let offset = galley.mesh_bounds.center().to_vec2();
    painter.galley(center - offset, galley, color);
}
