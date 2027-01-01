//! End-to-end tests: a real host and client talking QUIC over loopback, and the UI drawn by the
//! real renderer into a texture.

use std::path::PathBuf;

use directlink_crypto::{PeerId, PeerRecord};
use directlink_proto::{Capabilities, MonitorDescriptor};
use directlink_win_gpu::D3d11DeviceManager;

use directlink_app::config::AppConfig;
use directlink_app::session::*;
use directlink_app::ui::{self, AppUi, Model, Page};

// ---- GPU video ----

/// Smooth colours with some hard edges.
fn test_picture(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let window = (w / 5..w / 2).contains(&x) && (h / 4..h / 2).contains(&y);
            let px = if window { [30, 200, 240] } else { [(x * 255 / w) as u8, (y * 255 / h) as u8, 90] };
            out.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    out
}

/// Mean difference per colour value.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / a.len() as f64
}

/// The GPU, or `None` on machines without one.
fn hardware_gpu() -> Option<D3d11DeviceManager> {
    let gpu = D3d11DeviceManager::new(false).ok()?;
    directlink_win_gpu::Nv12Picture::new(&gpu, 64, 64).is_ok().then_some(gpu)
}

#[test]
fn gpu_conversion_matches_the_cpu() {
    use directlink_win_capture::scale::{convert_and_scale, rotate_bgra, SourceFormat};
    let Some(gpu) = hardware_gpu() else { return };
    let converter = directlink_win_gpu::VideoConverter::new(gpu.clone()).expect("shaders");
    let (w, h) = (640u32, 400u32);
    let source = test_picture(w, h);
    let texture = gpu.upload_bgra(w, h, &source).expect("upload");
    for rotation in 1..=4 {
        for (out_w, out_h) in [(w, h), (w / 2, h / 2), (400, 250)] {
            let (mut expected, mut actual) = (Vec::new(), Vec::new());
            convert_and_scale(
                &source, (w * 4) as usize, SourceFormat::Bgra8, w as usize, h as usize,
                out_w as usize, out_h as usize, &mut expected,
            );
            let expected = rotate_bgra(&expected, out_w as usize, out_h as usize, rotation);
            let (up_w, up_h) = directlink_win_gpu::upright_size(out_w, out_h, rotation);
            let picture = directlink_win_gpu::Nv12Picture::new(&gpu, up_w, up_h).expect("picture");
            converter.desktop_to_nv12(&texture, rotation, &picture).expect("convert");
            assert!(directlink_win_codec::picture_to_bgra(&picture, &mut actual));
            let d = difference(&expected, &actual);
            assert!(d < 1.5, "rotation {rotation}, {out_w}x{out_h}: difference {d}");

            // And back to BGRA with the client's shader.
            let mut canvas = Canvas::on(gpu.clone(), (up_w, up_h));
            let shown = canvas.read(|target| converter.nv12_to_bgra(&picture, target));
            let d = difference(&expected, &shown);
            assert!(d < 1.5, "shown, rotation {rotation}, {out_w}x{out_h}: difference {d}");
        }
    }
}

#[test]
fn gpu_video_round_trip_keeps_the_picture() {
    use directlink_win_codec::{picture_to_bgra, DecodedPicture, MfHardwareEncoder, UnifiedVideoDecoder};
    let Some(gpu) = hardware_gpu() else { return };
    // 1080 is not a multiple of 16, so the decoder pads it.
    let (w, h) = (1920u32, 1080u32);
    let Ok(mut encoder) = MfHardwareEncoder::new_on(&gpu, w, h, 60, 50_000_000) else { return };
    let converter = directlink_win_gpu::VideoConverter::new(gpu.clone()).expect("shaders");
    let mut pool = directlink_win_gpu::Nv12Pool::default();
    let mut decoder = UnifiedVideoDecoder::with_gpu(Some(gpu.clone()));
    let mut source = test_picture(w, h);
    let (mut pictures, mut last) = (0, None);
    for n in 0..30u32 {
        let row = (n * 30 * w * 4) as usize;
        source[row..row + (w * 16) as usize].fill(255);
        let texture = gpu.upload_bgra(w, h, &source).expect("upload");
        let picture = pool.take(&gpu, w, h).expect("picture");
        converter.desktop_to_nv12(&texture, 1, &picture).expect("convert");
        let Some(packet) = encoder.encode_picture(&picture, n == 0, 92).expect("encode") else { continue };
        match decoder.decode(&packet.bytes) {
            Some(DecodedPicture::Gpu(p)) => (pictures, last) = (pictures + 1, Some(p)),
            Some(DecodedPicture::Bgra { .. }) => panic!("decoded on the CPU although there is a GPU"),
            None => {}
        }
    }
    assert!(pictures >= 28, "{pictures} of 30 pictures");
    let mut shown = Vec::new();
    assert!(picture_to_bgra(&last.expect("picture"), &mut shown));
    let d = difference(&source, &shown);
    assert!(d < 3.0, "difference {d}");
}

// ---- UI ----

/// Draws UI frames into a texture and reads the pixels back.
struct Canvas {
    gpu: D3d11DeviceManager,
    renderer: crate::egui_d3d11::EguiD3d11Renderer,
    ctx: egui::Context,
    size: (u32, u32),
    scale: f32,
    time: f64,
}

impl Canvas {
    fn new(dark: bool) -> Self {
        let gpu = D3d11DeviceManager::new(true).expect("device");
        let renderer = crate::egui_d3d11::EguiD3d11Renderer::new(gpu.device()).expect("renderer");
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        ui::apply_theme(&ctx, dark);
        Self { gpu, renderer, ctx, size: (1470, 1020), scale: 1.5, time: 0.0 }
    }

    fn on(gpu: D3d11DeviceManager, size: (u32, u32)) -> Self {
        let renderer = crate::egui_d3d11::EguiD3d11Renderer::new(gpu.device()).expect("renderer");
        Self { gpu, renderer, ctx: egui::Context::default(), size, scale: 1.0, time: 0.0 }
    }

    /// Run a few frames so that layout and animations settle, then return BGRA pixels.
    fn draw(&mut self, mut ui: impl FnMut(&egui::Context)) -> Vec<u8> {
        let (w, h) = self.size;
        let gpu = self.gpu.clone();
        let (ctx, scale) = (self.ctx.clone(), self.scale);
        let (renderer, time) = (&mut self.renderer, &mut self.time);
        read_target(&gpu, (w, h), |rtv| {
            for _ in 0..8 {
                *time += 0.1;
                ctx.set_pixels_per_point(scale);
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(w as f32, h as f32) / scale,
                    )),
                    time: Some(*time),
                    ..Default::default()
                };
                let out = ctx.run(input, &mut ui);
                let prims = ctx.tessellate(out.shapes, scale);
                // SAFETY: Live render target.
                unsafe {
                    gpu.context().ClearRenderTargetView(rtv, &[0.35, 0.45, 0.6, 1.0]);
                }
                renderer
                    .render(gpu.device(), gpu.context(), rtv, w, h, scale, &prims, &out.textures_delta)
                    .expect("render");
            }
        })
    }

    fn read(&mut self, draw: impl FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11RenderTargetView)) -> Vec<u8> {
        read_target(&self.gpu, self.size, draw)
    }
}

/// Draw into a new BGRA texture and return its pixels.
fn read_target(
    gpu: &D3d11DeviceManager,
    (w, h): (u32, u32),
    draw: impl FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11RenderTargetView),
) -> Vec<u8> {        use windows::Win32::Graphics::Direct3D11::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let target = gpu.create_default_texture(w, h, format, false, true).expect("target");
        let mut rtv = None;
        // SAFETY: Live texture from this device.
        unsafe {
            gpu.device().CreateRenderTargetView(&target, None, Some(&mut rtv)).expect("rtv");
        }
        let rtv = rtv.expect("rtv");
        draw(&rtv);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        // SAFETY: The staging copy has the same size and format, and is read row by row.
        unsafe {
            gpu.device().CreateTexture2D(&desc, None, Some(&mut staging)).expect("staging");
            let staging = staging.expect("staging");
            gpu.context().CopyResource(&staging, &target);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context().Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).expect("map");
            for y in 0..h {
                let row = map.pData.cast::<u8>().add((y * map.RowPitch) as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(row, (w * 4) as usize));
            }
            gpu.context().Unmap(&staging, 0);
        }
        pixels
}

/// Write a BMP when `DIRECTLINK_UI_SHOTS` names a folder, for looking at the result.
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
    let running = HostState::Running { addr: "0.0.0.0:44330".parse().expect("addr"), link: "dl1://X".into() };
    let host_peers =
        [HostPeer { conn_id: 1, peer_id: PeerId([3; 16]), name: "Work laptop".into(), stats: stats.clone() }];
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
    let pairing = ("482917".to_owned(), 272u64);
    let approval = ApprovalRequest { id: 1, name: "Rahim's laptop".into(), peer_id: PeerId([7; 16]) };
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
        autostart: true,
        missing: &[],
        fullscreen: false,
        drop_dir: r"C:\Users\me\Downloads\DirectLink",
        now_unix: now,
    };
    let connected = ClientState::Connected { name: "Home Desktop".into() };
    let connecting =
        ClientState::Connecting { name: "Home Desktop".into(), step: "Waiting for someone to accept on the other PC…".into() };
    let failed = ClientState::Failed("Home Desktop did not answer. Check that it is on and sharing in DirectLink.".into());

    for dark in [false, true] {
        let mut canvas = Canvas::new(dark);
        canvas.draw(|_| {}); // loads the fonts, which are kept in the memory reset below
        let mut shot = |name: &str, page: Page, add: bool, model: &Model| {
            canvas.ctx.memory_mut(|m| *m = Default::default());
            ui::apply_theme(&canvas.ctx, dark);
            let mut app = AppUi::default();
            app.page = page;
            if add {
                app.open_add_sheet(None);
            }
            let mut cfg = AppConfig { device_name: "Desk".into(), ..Default::default() };
            let pixels = canvas.draw(|ctx| {
                app.show(ctx, model, &mut cfg);
            });
            let first = &pixels[..4];
            assert!(pixels.chunks(4).filter(|p| *p != first).count() > 2_000, "{name} is blank");
            save_shot(&format!("{name}_{}", if dark { "dark" } else { "light" }), canvas.size, &pixels);
        };
        shot("computers", Page::Computers, false, &base);
        shot("empty", Page::Computers, false, &Model { peers: &[], nearby: &[], ..base });
        shot("add", Page::Computers, true, &base);
        shot("failed", Page::Computers, false, &Model { client: &failed, ..base });
        shot("connecting", Page::Computers, false, &Model { client: &connecting, ..base });
        shot("this_pc_off", Page::ThisPc, false, &base);
        let sharing = Model { host: &running, host_peers: &host_peers, pairing: Some(&pairing), ..base };
        shot("this_pc", Page::ThisPc, false, &sharing);
        shot("approval", Page::ThisPc, false, &Model { approval: Some(&approval), ..sharing });
        shot("settings", Page::Settings, false, &base);
        let streaming = Model { client: &connected, transfers: &transfers, ..base };
        shot("stream", Page::Computers, false, &streaming);
        shot("stream_waiting", Page::Computers, false, &Model { has_picture: false, transfers: &[], ..streaming });
    }
}
