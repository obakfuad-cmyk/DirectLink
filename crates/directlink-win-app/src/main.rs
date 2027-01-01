//! Command-line companion. It shares its modules with the GUI and does not use all of them.

#[allow(dead_code)]
mod config;
#[cfg(test)]
mod egui_d3d11;
#[allow(dead_code)]
mod session;
#[cfg(test)]
#[allow(dead_code)]
mod ui;

use std::env;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use directlink_core::{InputInjector, VirtualDisplayController};
use directlink_crypto::DeviceIdentity;
use directlink_net::DEFAULT_BEACON_PORT;
use directlink_win_audio::{LowDelayAudioCodec, CHANNELS, FRAME_SAMPLES_5MS};
use directlink_win_capture::{enumerate_dxgi_monitors, CapturedBgraFrame, HybridDesktopCapturer};
use directlink_win_codec::{probe_hardware_codecs, DecodedPicture, MfHardwareEncoder, UnifiedVideoDecoder};
use directlink_win_gpu::{D3d11DeviceManager, Nv12Pool, VideoConverter};
use directlink_win_input::{IddCxController, WindowsInputInjector};
use directlink_win_service::{
    active_console_session_id, is_autostart_enabled, is_service_installed,
    query_input_desktop_name, set_autostart_enabled, uninstall_windows_service,
};

use crate::config::AppConfig;
use crate::session::client::{start_client, ClientOptions, StreamPrefs, Target};
use crate::session::host::{start_host, HostOptions, UnknownPeers};
use crate::session::{ClientState, Shared};

/// This PC's identity, or an explanation on stderr.
fn identity() -> Result<DeviceIdentity, ExitCode> {
    session::load_identity().map_err(|e| {
        eprintln!("{e}");
        ExitCode::FAILURE
    })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the async runtime starts")
}
fn main() -> ExitCode {
    // SAFETY: Enable per-monitor v2 DPI awareness before querying monitors or injecting input.
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h") | Some("--help") | Some("help") | None => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("-V") | Some("--version") => {
            println!("directlink-cli {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("identity") => {
            let id = match identity() {
                Ok(id) => id,
                Err(code) => return code,
            };
            println!("PeerId: {}", id.peer_id());
            ExitCode::SUCCESS
        }        Some("peers") => {
            let book = session::load_peer_book(&session::default_peer_book_path());
            let list: Vec<_> = book.iter().collect();
            if list.is_empty() {
                println!("No paired devices yet. Pair once with a 6-digit code in DirectLink.exe or `directlink-cli pair <PIN>`.");
            } else {
                println!("Paired Devices ({}):", list.len());
                for rec in list {
                    println!(
                        "  {} | {} | can connect here={} | last={:?}",
                        rec.label,
                        rec.peer_id(),
                        rec.trusted && rec.unattended_allowed,                        rec.last_endpoints.first()
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Some("unattended") => run_unattended_cli(args.get(1).map(String::as_str)),
        Some("service") => run_service_cli(args.get(1).map(String::as_str)),
        Some("pair") => {
            let Some(pin) = args.get(1) else {
                eprintln!("Usage: directlink-cli pair <6-DIGIT-PIN> [HOST_IP]");
                return ExitCode::FAILURE;
            };
            let opt_ip = args.get(2).cloned();
            run_connect_cli(Target::Pair { pin: pin.clone(), address: opt_ip }, true)
        }
        Some("ticket") => {
            let link = identity().map(|id| session::make_link(&id, session::DEFAULT_QUIC_PORT));
            match link {
                Ok(Ok(link)) => {
                    println!("{link}");
                    ExitCode::SUCCESS
                }
                Ok(Err(e)) => {
                    eprintln!("Failed to create a link: {e}");
                    ExitCode::FAILURE
                }
                Err(code) => code,
            }
        }        Some("status") => {
            let inj = WindowsInputInjector::new_dry_run(None);
            let idd = IddCxController::probe();
            let monitors = enumerate_dxgi_monitors().unwrap_or_default();
            let codecs = probe_hardware_codecs();
            println!("DirectLink {} System Status:", env!("CARGO_PKG_VERSION"));
            println!("  Console Session ID: {}", active_console_session_id());
            println!(
                "  Input Desktop:      {}",
                query_input_desktop_name().unwrap_or_else(|| "unknown".into())
            );
            println!("  Auto-Start (HKCU):  {}", is_autostart_enabled());
            println!("  Service Installed:  {}", is_service_installed());
            println!("  Input Pipeline:     {:?}", inj.pipeline_status());
            println!(
                "  IddCx Driver:       {}",
                if idd.is_available() {
                    "installed"
                } else {
                    "not installed (optional)"
                }
            );
            println!("  DXGI Monitors:      {}", monitors.len());
            println!("  HW Video Encoders:  {:?}", codecs.encoders);
            println!("  HW Video Decoders:  {:?}", codecs.decoders);
            println!(
                "  File Chunk Size:    {} KiB (BLAKE3 Merkle)",
                directlink_files::CHUNK_SIZE_BYTES / 1024
            );
            ExitCode::SUCCESS
        }
        Some("host") => {
            let port: u16 = args
                .windows(2)
                .find(|w| w[0] == "--port")
                .and_then(|w| w[1].parse().ok())
                .unwrap_or(44330);
            let unattended = args.iter().any(|a| a == "--unattended");
            run_host_cli(port, unattended)
        }
        Some("connect") => {
            let Some(target) = args.get(1) else {
                eprintln!("Usage: directlink-cli connect <IP | IP:PORT | dl1://TICKET>");
                return ExitCode::FAILURE;
            };
            run_connect_cli(Target::Address(target.clone()), false)
        }
        Some("bench-net") => run_bench_net(args.iter().any(|a| a == "--quick")),
        Some("relay") => {
            let bind_str = args
                .windows(2)
                .find(|w| w[0] == "--bind")
                .map(|w| w[1].as_str())
                .unwrap_or("0.0.0.0:44331");
            run_relay(bind_str)
        }
        Some("stream-test") => run_stream_test(),
        Some(cmd) => {
            eprintln!("Unknown subcommand: {cmd}");
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn run_unattended_cli(sub: Option<&str>) -> ExitCode {
    let cfg_path = AppConfig::default_path(&session::config_dir());
    let mut cfg = AppConfig::load_or_default(&cfg_path);
    match sub {
        Some("enable") => {
            let gui_exe = env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("DirectLink.exe")))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| env::current_exe().unwrap_or_default());
            if let Err(e) = set_autostart_enabled(&gui_exe, true) {
                eprintln!("Failed to enable auto-start: {e}");
                return ExitCode::FAILURE;
            }
            cfg.unattended_enabled = true;
            if let Err(e) = cfg.save(&cfg_path) {
                eprintln!("Failed to save config: {e}");
                return ExitCode::FAILURE;
            }
            println!("Unattended Access ENABLED (auto-start registered for {}).", gui_exe.display());
            ExitCode::SUCCESS
        }
        Some("disable") => {
            let gui_exe = env::current_exe().unwrap_or_default();
            let _ = set_autostart_enabled(&gui_exe, false);
            cfg.unattended_enabled = false;
            let _ = cfg.save(&cfg_path);
            println!("Unattended Access DISABLED.");
            ExitCode::SUCCESS
        }
        Some("status") | None => {
            let book = session::load_peer_book(&session::default_peer_book_path());
            let count = book.iter().filter(|r| r.trusted && r.unattended_allowed).count();
            println!("Unattended Access Status:");
            println!("  Config enabled:     {}", cfg.unattended_enabled);
            println!("  Trusted-only mode:  {}", cfg.trusted_only_unattended);
            println!("  HKCU auto-start:    {}", is_autostart_enabled());
            println!("  Windows Service:    {}", is_service_installed());
            println!("  Paired devices:     {count}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("Unknown unattended action '{other}'. Use enable|disable|status.");
            ExitCode::FAILURE
        }
    }
}

fn run_service_cli(sub: Option<&str>) -> ExitCode {
    match sub {
        Some("uninstall") => match uninstall_windows_service() {
            Ok(()) => {
                println!("Uninstalled DirectLinkSvc.");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        // Earlier versions registered this program as a service, but it never answered the
        // service manager, so Windows could not start it.
        _ => {
            eprintln!("DirectLink cannot run as a Windows service yet.");
            eprintln!("Use `directlink-cli unattended enable` to start it when you sign in.");
            eprintln!("Usage: directlink-cli service uninstall   Remove a service left by an earlier version");
            ExitCode::FAILURE
        }
    }
}

fn run_host_cli(port: u16, unattended: bool) -> ExitCode {
    let id = match identity() {
        Ok(id) => id,
        Err(code) => return code,
    };
    let rt = runtime();
    let cfg = AppConfig::load_or_default(&AppConfig::default_path(&session::config_dir()));
    let peer_book_path = session::default_peer_book_path();
    let shared = Shared::new(session::default_drop_dir());
    let opts = HostOptions {
        bind_addr: std::net::SocketAddr::from(([0, 0, 0, 0], port)),
        beacon_port: DEFAULT_BEACON_PORT,
        device_name: cfg.device_name.clone(),
        // There is nobody here to ask.
        unknown_peers: UnknownPeers::Reject,
        permissions: cfg.capabilities(),
        peer_book: Arc::new(RwLock::new(session::load_peer_book(&peer_book_path))),
        peer_book_path,
        synthetic: false,
    };
    let mut handle = match start_host(rt.handle(), id, shared, opts) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Sharing could not start. {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("Sharing this PC on {}", handle.local_addr);
    if unattended {
        println!("Paired computers can connect.");
    } else {
        println!("Pairing code (5 minutes, works once): {}", handle.open_pairing_window());
    }
    println!("Press Ctrl+C to stop.");
    rt.block_on(async {
        let _ = tokio::signal::ctrl_c().await;
    });
    handle.stop();
    rt.shutdown_timeout(Duration::from_millis(500));
    ExitCode::SUCCESS
}

/// Connect and print what happens. With `pair_only`, disconnect once connected.
fn run_connect_cli(target: Target, pair_only: bool) -> ExitCode {
    let identity = match identity() {
        Ok(id) => id,
        Err(code) => return code,
    };
    let rt = runtime();
    let cfg = AppConfig::load_or_default(&AppConfig::default_path(&session::config_dir()));
    let peer_book_path = session::default_peer_book_path();
    let shared = Shared::new(session::default_drop_dir());
    let (max_width, max_height) = cfg.resolution.dimensions();
    let opts = ClientOptions {
        identity,
        peer_book: Arc::new(RwLock::new(session::load_peer_book(&peer_book_path))),
        peer_book_path,
        beacon_port: DEFAULT_BEACON_PORT,
        device_name: cfg.device_name,
        prefs: StreamPrefs { max_width, max_height, max_bitrate_mbps: cfg.max_bitrate_mbps },
        play_audio: false,
        sync_clipboard: false,
        use_devices: false,
        gpu: D3d11DeviceManager::new(false).ok(),
    };
    let mut handle = start_client(rt.handle(), Arc::clone(&shared), opts, target);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    rt.spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let mut last = ClientState::Idle;
    let mut last_stats = Instant::now();
    let code = loop {
        let (state, stats) = {
            let s = shared.lock();
            (s.client.clone(), s.client_stats.clone())
        };
        if state != last {
            match &state {
                ClientState::Connecting { step, .. } => println!("{step}"),
                ClientState::Connected { name } => println!("Connected to {name}."),
                ClientState::Failed(e) => {
                    eprintln!("{e}");
                    break ExitCode::FAILURE;
                }
                ClientState::Idle => {}
            }
            if pair_only && matches!(state, ClientState::Connected { .. }) {
                println!("Paired. It is now listed under Computers.");
                break ExitCode::SUCCESS;
            }
            last = state;
        }
        if stats.fps > 0.0 && last_stats.elapsed() > Duration::from_secs(2) {
            last_stats = Instant::now();
            println!(
                "{}x{} {} | {:.0} fps | {:.1} Mbps | network {:.1} ms | decode {:.1} ms",
                stats.width, stats.height, stats.codec, stats.fps, stats.mbps, stats.rtt_ms, stats.decode_ms
            );
        }
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    handle.stop();
    std::thread::sleep(Duration::from_millis(150));
    rt.shutdown_timeout(Duration::from_millis(500));
    code
}
fn run_relay(bind_str: &str) -> ExitCode {
    let bind: std::net::SocketAddr = match bind_str.parse() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!("Invalid --bind address '{bind_str}': {e}");
            return ExitCode::FAILURE;
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Failed to create Tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(async move {
        let srv = match directlink_net::RelayServer::spawn(bind).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Failed to start BYON relay on {bind}: {e}");
                return ExitCode::FAILURE;
            }
        };
        println!(
            "DirectLink BYON blind relay listening on {} (Ctrl+C to stop)",
            srv.addr()
        );
        let _ = tokio::signal::ctrl_c().await;
        srv.stop();
        ExitCode::SUCCESS
    })
}

fn run_bench_net(quick: bool) -> ExitCode {
    let p0_count = if quick { 250 } else { 1000 };
    let p4_bytes = if quick { 512 * 1024 } else { 4 * 1024 * 1024 };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Failed to create Tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(directlink_net::run_five_lane_benchmark(
        p0_count,
        p4_bytes,
        Duration::ZERO,
    )) {
        Ok(r) => {
            println!("DirectLink 5-Lane QUIC Benchmark:");
            println!("  TLS 1.3 SAS match: {}", r.sas_match);
            println!("  P0 input packets:  {}/{} received", r.p0_received, r.p0_sent);
            println!(
                "  P0 latency p50:    {} us ({:.2} ms)",
                r.p0_p50_us,
                r.p0_p50_us as f64 / 1000.0
            );
            println!(
                "  P0 latency p99:    {} us ({:.2} ms)",
                r.p0_p99_us,
                r.p0_p99_us as f64 / 1000.0
            );
            println!("  P1 audio packets:  {}", r.p1_received);
            println!("  P2 video shards:   {}", r.p2_received);
            println!(
                "  P4 bulk transfer:  {} bytes in {:.2}s",
                r.p4_bytes_transferred,
                r.elapsed.as_secs_f64()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("bench-net failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Run the video and audio path on this PC and report measured times.
fn run_stream_test() -> ExitCode {
    match stream_test() {
        Ok(()) => {
            println!("Stream test: PASS");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Stream test: FAIL. {e}");
            ExitCode::FAILURE
        }
    }
}

/// Median and 99th percentile in milliseconds.
fn percentiles(mut ms: Vec<f32>) -> (f32, f32) {
    ms.sort_by(f32::total_cmp);
    match ms.len() {
        0 => (0.0, 0.0),
        n => (ms[n / 2], ms[(n * 99 / 100).min(n - 1)]),
    }
}

fn stream_test() -> Result<(), String> {
    const FRAMES: u64 = 120;
    let gpu = D3d11DeviceManager::new(true).map_err(|e| format!("No Direct3D 11 device: {e}"))?;
    println!("  GPU:      {}", if gpu.is_warp() { "software (WARP)" } else { "hardware" });

    // With the display asleep this measures the fallback.
    let mut capturer = HybridDesktopCapturer::new(0);
    let mut times = Vec::new();
    let mut size = (0, 0);
    for _ in 0..30 {
        let t = Instant::now();
        if let Some(f) = capturer.acquire_bgra_frame(16, 2560, 1440) {
            times.push(t.elapsed().as_secs_f32() * 1000.0);
            size = (f.width, f.height);
            capturer.recycle(f.bgra);
        }
    }
    let (p50, _) = percentiles(times.clone());
    println!(
        "  Capture:  {} {}x{}, {} new frames, median {p50:.1} ms including the wait for a change",
        capturer.backend_name(), size.0, size.1, times.len()
    );

    for (w, h) in [(1920, 1080), (2560, 1440)] {
        let frames: Vec<_> =
            (0..8).map(|n| CapturedBgraFrame::synthetic_test_pattern(w, h, n * 3)).collect();
        let mut encoder = match MfHardwareEncoder::new(w, h, 60, 50_000_000) {
            Ok(e) => e,
            Err(e) => {
                println!("  Video:    no hardware encoder ({e}), the software codec will be used");
                break;
            }
        };
        let mut decoder = UnifiedVideoDecoder::new();
        let (mut enc_ms, mut dec_ms, mut bytes) = (Vec::new(), Vec::new(), 0usize);
        for n in 0..FRAMES {
            let t = Instant::now();
            let f = &frames[(n % 8) as usize];
            let out = encoder.encode_bgra(w, h, &f.bgra, n == 0, 92).map_err(|e| e.to_string())?;
            let Some(out) = out else { continue };
            enc_ms.push(t.elapsed().as_secs_f32() * 1000.0);
            bytes += out.bytes.len();
            let t = Instant::now();
            if let Some((dw, dh, _)) = decoder.decode_bgra(&out.bytes) {
                if (dw, dh) != (w, h) {
                    return Err(format!("decoded {dw}x{dh} instead of {w}x{h}"));
                }
                dec_ms.push(t.elapsed().as_secs_f32() * 1000.0);
            }
        }
        if dec_ms.len() as u64 + 3 < FRAMES {
            return Err(format!("only {} of {FRAMES} frames came back at {w}x{h}", dec_ms.len()));
        }
        let count = dec_ms.len();
        let ((e50, e99), (d50, d99)) = (percentiles(enc_ms), percentiles(dec_ms));
        println!(
            "  Video:    {} {w}x{h}, {count} frames, encode {e50:.1} ms (p99 {e99:.1}), decode {d50:.1} ms (p99 {d99:.1}), {:.1} KB/frame",
            encoder.encoder_label(), bytes as f32 / 1000.0 / FRAMES as f32
        );
    }

    for (w, h) in [(1920, 1080), (2560, 1440)] {
        match gpu_video_test(&gpu, w, h, FRAMES) {
            Ok(line) => println!("  On GPU:   {line}"),
            Err(e) => println!("  On GPU:   not available at {w}x{h}, the CPU will help ({e})"),
        }
    }

    let mut enc = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS).map_err(|e| e.to_string())?;
    let mut dec = LowDelayAudioCodec::new(FRAME_SAMPLES_5MS).map_err(|e| e.to_string())?;
    let packet = enc.encode(&vec![0.25; FRAME_SAMPLES_5MS * CHANNELS]).map_err(|e| e.to_string())?;
    dec.decode(&packet).map_err(|e| e.to_string())?;
    println!("  Audio:    OK, {} bytes per 5 ms", packet.len());
    Ok(())
}
/// The path used when the GPU can do everything: pictures never leave video memory.
fn gpu_video_test(gpu: &D3d11DeviceManager, w: u32, h: u32, count: u64) -> Result<String, String> {
    let converter = VideoConverter::new(gpu.clone()).map_err(|e| e.to_string())?;
    let mut encoder = MfHardwareEncoder::new_on(gpu, w, h, 60, 50_000_000).map_err(|e| e.to_string())?;
    let mut decoder = UnifiedVideoDecoder::with_gpu(Some(gpu.clone()));
    let mut pool = Nv12Pool::default();
    let sources = (0..8)
        .map(|n| gpu.upload_bgra(w, h, &CapturedBgraFrame::synthetic_test_pattern(w, h, n * 3).bgra))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let (mut enc_ms, mut dec_ms) = (Vec::new(), Vec::new());
    for n in 0..count {
        let t = Instant::now();
        let picture = pool.take(gpu, w, h).map_err(|e| e.to_string())?;
        converter.desktop_to_nv12(&sources[(n % 8) as usize], 1, &picture).map_err(|e| e.to_string())?;
        let out = encoder.encode_picture(&picture, n == 0, 92).map_err(|e| e.to_string())?;
        let Some(out) = out else { continue };
        enc_ms.push(t.elapsed().as_secs_f32() * 1000.0);
        let t = Instant::now();
        match decoder.decode(&out.bytes) {
            Some(DecodedPicture::Gpu(_)) => {
                gpu.finish(); // decoding has only been queued until now
                dec_ms.push(t.elapsed().as_secs_f32() * 1000.0);
            }
            Some(_) => return Err("this GPU does not decode".into()),
            None => {}
        }
    }
    if dec_ms.len() as u64 + 3 < count {
        return Err(format!("only {} of {count} frames came back", dec_ms.len()));
    }
    let ((e50, e99), (d50, d99)) = (percentiles(enc_ms), percentiles(dec_ms));
    Ok(format!("{w}x{h}, convert and encode {e50:.1} ms (p99 {e99:.1}), decode {d50:.1} ms (p99 {d99:.1})"))
}

fn print_usage() {
    println!(
        "DirectLink {} — Serverless P2P Remote Desktop, Unattended Access & File Sharing",
        env!("CARGO_PKG_VERSION")
    );
    println!("Usage: directlink-cli [COMMAND]");
    println!("Commands:");
    println!("  identity                        Show this PC's id");
    println!("  peers                           List saved PCs authorized for 1-click unattended access");
    println!("  pair <6-DIGIT-PIN> [HOST_IP]    Pair once with a 6-digit code & save PC");
    println!("  unattended enable|disable|status Configure zero-admin auto-start unattended hosting");
    println!("  service uninstall               Remove a service left by an earlier version");
    println!("  host [--port P] [--unattended]  Start Host server (shows 6-digit code unless --unattended)");
    println!("  connect TARGET                  Connect to IP, IP:PORT, or dl1:// ticket");
    println!("  relay [--bind ADDR]             Run standalone BYON blind UDP relay (default 0.0.0.0:44331)");
    println!("  status                          Inspect GPU, monitors, HW codecs, auto-start & drivers");
    println!("  ticket                          Print a dl1:// connection link, valid for a day");
    println!("  bench-net [--quick]             Run 5-lane mutual-TLS 1.3 QUIC priority benchmark");
    println!("  stream-test                     Measure capture, video and audio on this PC");
}

#[cfg(test)]
mod tests;
