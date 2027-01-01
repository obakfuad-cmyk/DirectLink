//! Draws every screen and the remote picture with Metal and reads the pixels back.
//! Set `DIRECTLINK_UI_SHOTS` to a folder to keep the images.
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::sync::Arc;

use directlink_app::config::AppConfig;
use directlink_app::platform::GpuPicture;
use directlink_app::session::{
    ClientState, DecodedFrame, HostState, NearbyPc, Pixels, StreamStats, Transfer, TransferStatus,
};
use directlink_app::ui::{self, AppUi, Model, Page, Permission};
use directlink_crypto::{PeerId, PeerRecord};
use directlink_mac::metal::{fit, Renderer, Scene};
use directlink_mac::test_host::test_picture;
use directlink_mac_media::encoder::VideoToolboxEncoder;
use directlink_mac_media::{DecodedPicture, UnifiedVideoDecoder, DLHW_CODEC_H264, DLHW_CODEC_HEVC};
use directlink_proto::{Capabilities, MonitorDescriptor};

const SIZE: (u32, u32) = (1960, 1360);
const SCALE: f32 = 2.0;

struct Canvas {
    renderer: Renderer,
    ctx: egui::Context,
    time: f64,
}

impl Canvas {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        Self { renderer: Renderer::new().expect("renderer"), ctx, time: 0.0 }
    }

    /// Run a few frames so that layout and animations settle, then return BGRA pixels.
    fn draw(&mut self, picture: Option<&DecodedFrame>, mut ui: impl FnMut(&egui::Context)) -> Vec<u8> {
        let (w, h) = SIZE;
        let mut pixels = Vec::new();
        for _ in 0..8 {
            self.time += 0.1;
            self.ctx.set_pixels_per_point(SCALE);
            let size = egui::vec2(w as f32, h as f32) / SCALE;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                time: Some(self.time),
                ..Default::default()
            };
            let out = self.ctx.run(input, &mut ui);
            let primitives = self.ctx.tessellate(out.shapes, SCALE);
            let clear = self.ctx.style().visuals.panel_fill.to_array().map(|v| f32::from(v) / 255.0);
            let scene = Scene { clear, picture, primitives: &primitives, textures: &out.textures_delta, scale: SCALE };
            pixels = self.renderer.draw_to_memory(w, h, &scene).expect("pixels");
        }
        pixels
    }
}

fn save_shot(name: &str, (w, h): (u32, u32), bgra: &[u8]) {
    let Some(dir) = std::env::var_os("DIRECTLINK_UI_SHOTS") else { return };
    let mut out = b"BM".to_vec();
    for v in [54 + bgra.len() as u32, 0, 54, 40, w, (h as i32).wrapping_neg() as u32, 1 | 32 << 16] {
        out.extend(v.to_le_bytes());
    }
    out.extend([0; 24]);
    out.extend(bgra);
    std::fs::write(PathBuf::from(dir).join(format!("{name}.bmp")), out).expect("save");
}

#[test]
fn every_screen_renders() {
    let pc = |n: u8, label: &str, outbound: bool, inbound: bool, seen: u64| PeerRecord {
        peer_id: [n; 16],
        public_key: [n; 32],
        label: label.into(),
        trusted: inbound,
        unattended_allowed: inbound,
        shared_rendezvous_secret: None,
        last_seen_unix: seen,
        default_capabilities: Capabilities::TRUSTED_FULL,
        outbound,
        last_mac: None,
        last_endpoints: Vec::new(),
    };
    let now = 1_800_000_000;
    let peers = [
        pc(1, "Home Desktop", true, false, now - 7200),
        pc(2, "অফিসের পিসি", true, false, now - 90_000),
        pc(3, "Studio workstation with a long name", true, true, now - 600_000),
    ];
    let nearby = [(1u8, "Home Desktop", false), (8, "Living room", true), (9, "Work laptop", false)].map(
        |(n, name, pairing_active)| NearbyPc {
            peer_id: PeerId([n; 16]),
            name: name.into(),
            addr: "192.168.1.20:44330".parse().expect("addr"),
            pairing_active,
        },
    );
    let stats = StreamStats {
        fps: 60.0,
        mbps: 24.3,
        rtt_ms: 4.0,
        decode_ms: 3.1,
        codec: "H.264".into(),
        width: 2560,
        height: 1440,
        ..Default::default()
    };
    let transfer = |n: u8, name: &str, status| Transfer { id: [n; 16], name: name.into(), incoming: false, status };
    let transfers = [
        transfer(1, "holiday-video.mp4", TransferStatus::Active { progress: 0.42, mb_per_s: 61.0 }),
        transfer(2, "report.pdf", TransferStatus::Done),
        transfer(3, "notes.txt", TransferStatus::Failed("That PC does not accept files.".into())),
    ];
    let monitors = [0u8, 1, 2].map(|i| MonitorDescriptor {
        monitor_id: i,
        name: format!("Display {i}"),
        left: 0,
        top: 0,
        width: 2560,
        height: 1440,
        dpi: 96,
        refresh_hz_millihz: 60_000,
        hdr_capable: false,
        primary: i == 0,
        virtual_display: false,
    });
    let base = Model {
        host: &HostState::Off,
        host_peers: &[],
        approval: None,
        client: &ClientState::Idle,
        stats: &stats,
        caps: Capabilities::TRUSTED_FULL,
        has_picture: true,
        monitors: &monitors,
        active_monitor: 1,
        transfers: &[],
        nearby: &nearby,
        peers: &peers,
        pairing: None,
        autostart: false,
        missing: &[],
        fullscreen: false,
        drop_dir: "/Users/me/Downloads/DirectLink",
        now_unix: now,
    };
    let connected = ClientState::Connected { name: "Home Desktop".into() };
    let connecting =
        ClientState::Connecting { name: "Home Desktop".into(), step: "Waiting for someone to accept on the other PC…".into() };
    let failed = ClientState::Failed("Home Desktop did not answer. Check that it is on and sharing in DirectLink.".into());

    let picture = software(1280, 720);

    for dark in [false, true] {
        let mut canvas = Canvas::new();
        canvas.draw(None, |_| {}); // loads the fonts, which are kept in the memory reset below
        let mut shot = |name: &str, page: Page, add: bool, model: &Model| {
            canvas.ctx.memory_mut(|m| *m = Default::default());
            ui::apply_theme(&canvas.ctx, dark);
            let mut app = AppUi::default();
            app.page = page;
            if add {
                app.open_add_sheet(None);
            }
            let mut cfg = AppConfig { device_name: "MacBook".into(), ..Default::default() };
            let streaming = model.client == &connected && model.has_picture;
            let pixels = canvas.draw(streaming.then_some(&picture), |ctx| {
                app.show(ctx, model, &mut cfg);
            });
            let first = &pixels[..4];
            assert!(pixels.chunks(4).filter(|p| *p != first).count() > 2_000, "{name} is blank");
            save_shot(&format!("{name}_{}", if dark { "dark" } else { "light" }), SIZE, &pixels);
        };
        shot("computers", Page::Computers, false, &base);
        shot("empty", Page::Computers, false, &Model { peers: &[], nearby: &[], ..base });
        shot("add", Page::Computers, true, &base);
        shot("failed", Page::Computers, false, &Model { client: &failed, ..base });
        shot("connecting", Page::Computers, false, &Model { client: &connecting, ..base });
        shot("this_mac_off", Page::ThisPc, false, &base);
        let missing = [Permission::ScreenRecording, Permission::Accessibility];
        let pairing = ("482917".to_owned(), 272u64);
        let running = HostState::Running { addr: "0.0.0.0:44330".parse().expect("addr"), link: "dl1://X".into() };
        let sharing = Model { host: &running, ..base };
        shot("this_mac_permissions", Page::ThisPc, false, &Model { missing: &missing, ..sharing });
        shot("this_mac", Page::ThisPc, false, &Model { pairing: Some(&pairing), ..sharing });
        shot("settings", Page::Settings, false, &base);
        let streaming = Model { client: &connected, transfers: &transfers, ..base };
        shot("stream", Page::Computers, false, &streaming);
        shot("stream_waiting", Page::Computers, false, &Model { has_picture: false, transfers: &[], ..streaming });
    }
}

fn software(w: u32, h: u32) -> DecodedFrame {
    DecodedFrame { width: w, height: h, pixels: Pixels::Bgra(test_picture(w as usize, h as usize, 3).into()), seq: 1 }
}

fn hardware(codec: u8, w: u32, h: u32, bgra: &[u8]) -> Arc<GpuPicture> {
    let mut encoder = VideoToolboxEncoder::new(codec, w, h, 80_000_000).expect("encoder");
    let mut decoder = UnifiedVideoDecoder::with_gpu(None);
    for i in 0..5 {
        let data = encoder.encode_bgra(bgra, i == 0).expect("encoded");
        if let Some(DecodedPicture::Gpu(p)) = decoder.decode(&data) {
            return p;
        }
    }
    panic!("no picture");
}

/// Mean difference per colour value between two images.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / a.len() as f64
}

#[test]
fn pictures_keep_their_colours() {
    // 1080 is not a multiple of 16, so the decoder's buffer may be larger than the picture.
    let (w, h) = (1920, 1080);
    let source = test_picture(w as usize, h as usize, 3);
    let mut renderer = Renderer::new().expect("renderer");
    let mut draw = |frame: &DecodedFrame, w, h| {
        let scene = Scene {
            clear: [0.0, 0.0, 0.0, 1.0],
            picture: Some(frame),
            primitives: &[],
            textures: &Default::default(),
            scale: 1.0,
        };
        renderer.draw_to_memory(w, h, &scene).expect("pixels")
    };
    let exact = draw(&software(w, h), w, h);
    assert!(difference(&exact, &source) < 0.01, "software pictures are shown as they are");
    for (seq, codec) in [(2, DLHW_CODEC_H264), (3, DLHW_CODEC_HEVC)] {
        let pixels = Pixels::Gpu(hardware(codec, w, h, &source));
        let shown = draw(&DecodedFrame { width: w, height: h, pixels, seq }, w, h);
        let d = difference(&shown, &source);
        assert!(d < 3.0, "codec {codec}: {d}");
        save_shot(&format!("video_{codec}"), (w, h), &shown);
    }
    // A taller window: black above and below, and the picture in between.
    let (ww, wh) = (1000, 1000);
    let boxed = draw(&software(w, h), ww, wh);
    let (_, top, _, height) = fit((ww, wh), (w, h));
    let row = |y: u32| &boxed[(y * ww * 4) as usize..][..(ww * 4) as usize];
    assert!(row(top as u32 - 1).chunks(4).all(|p| p == [0, 0, 0, 255]));
    assert!(row((top + height) as u32).chunks(4).all(|p| p == [0, 0, 0, 255]));
    assert!(row(top as u32 + 5).chunks(4).any(|p| p != [0, 0, 0, 255]));
    save_shot("video_boxed", (ww, wh), &boxed);
}
