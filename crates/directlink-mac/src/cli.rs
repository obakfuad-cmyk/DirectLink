//! Command-line viewer: pairs, connects and prints what arrives.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use directlink_app::config::AppConfig;
use directlink_app::platform::Gpu;
use directlink_app::session::client::{start_client, ClientOptions, StreamPrefs, Target};
use directlink_app::session::{self, ClientState, Shared};
use directlink_net::{discover_lan_hosts, DEFAULT_BEACON_PORT};

use crate::test_host::{TestHost, TestHostOptions};

const USAGE: &str = "\
DirectLink for Mac, command line

  directlink-mac-cli find                         List PCs on this network
  directlink-mac-cli pair <CODE> [ADDRESS]        Pair with the PC that shows this code
  directlink-mac-cli peers                        List paired PCs
  directlink-mac-cli connect <NAME | ADDRESS> [--seconds N]
                                                  Connect and print measurements
  directlink-mac-cli test-host [--port N] [--width N --height N]
                                                  Share a test picture, for trying the viewer";

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |name: &str| args.windows(2).find(|w| w[0] == name).and_then(|w| w[1].parse::<u64>().ok());
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["find"] => find(),
        ["peers"] => peers(),
        ["pair", code] => view(Target::Pair { pin: (*code).into(), address: None }, true, None),
        ["pair", code, address] => {
            view(Target::Pair { pin: (*code).into(), address: Some((*address).into()) }, true, None)
        }
        ["connect", target, ..] => view(saved_or_address(target), false, option("--seconds")),
        ["test-host", ..] => test_host(
            option("--port").map_or(session::DEFAULT_QUIC_PORT, |p| p as u16),
            // Even numbers, which the video format needs.
            (option("--width").map_or(1920, |n| n as u32 & !1), option("--height").map_or(1080, |n| n as u32 & !1)),
        ),
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())
}

/// A saved computer by its name, or else an address.
pub(crate) fn saved_or_address(text: &str) -> Target {
    let book = session::load_peer_book(&session::default_peer_book_path());
    let saved = book.iter().find(|r| r.outbound && r.label.eq_ignore_ascii_case(text)).map(|r| r.peer_id());
    saved.map_or_else(|| Target::Address(text.into()), Target::Saved)
}

fn find() -> Result<(), String> {
    let hosts = runtime()?
        .block_on(discover_lan_hosts(DEFAULT_BEACON_PORT, Duration::from_secs(1)))
        .map_err(|e| e.to_string())?;
    if hosts.is_empty() {
        println!("No PC is sharing on this network.");
    }
    for h in hosts {
        let code = if h.pairing_active { " (showing a code)" } else { "" };
        println!("{}  {}{code}", h.addr, session::clean_name(&h.device_name));
    }
    Ok(())
}

fn peers() -> Result<(), String> {
    let book = session::load_peer_book(&session::default_peer_book_path());
    for r in book.iter().filter(|r| r.outbound) {
        let address = r.last_endpoints.first().map(ToString::to_string).unwrap_or_default();
        println!("{}  {address}", r.label);
    }
    Ok(())
}

/// Connect and print what happens. With `pair_only`, stop once connected.
fn view(target: Target, pair_only: bool, seconds: Option<u64>) -> Result<(), String> {
    let identity = session::load_identity()?;
    let rt = runtime()?;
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
        gpu: Some(Gpu),
    };
    let mut handle = start_client(rt.handle(), Arc::clone(&shared), opts, target);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    rt.spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        flag.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let mut last = ClientState::Idle;
    let mut printed = Instant::now();
    let result = loop {
        let (state, stats) = {
            let s = shared.lock();
            (s.client.clone(), s.client_stats.clone())
        };
        if state != last {
            match &state {
                ClientState::Connecting { step, .. } => println!("{step}"),
                ClientState::Connected { name } => println!("Connected to {name}."),
                ClientState::Failed(e) => break Err(e.clone()),
                ClientState::Idle => {}
            }
            if pair_only && matches!(state, ClientState::Connected { .. }) {
                println!("Paired.");
                break Ok(());
            }
            last = state;
        }
        if stats.fps > 0.0 && printed.elapsed() > Duration::from_secs(2) {
            printed = Instant::now();
            println!(
                "{}x{} {} | {:.0} fps | {:.1} Mbps | network {:.1} ms | decode {:.1} ms | {} frames",
                stats.width, stats.height, stats.codec, stats.fps, stats.mbps, stats.rtt_ms, stats.decode_ms, stats.frames
            );
        }
        if stop.load(Ordering::Relaxed) || seconds.is_some_and(|s| started.elapsed().as_secs() >= s) {
            break Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    handle.stop();
    // Time for the goodbye to go out.
    std::thread::sleep(Duration::from_millis(150));
    rt.shutdown_timeout(Duration::from_millis(500));
    result
}

fn test_host(port: u16, size: (u32, u32)) -> Result<(), String> {
    let rt = runtime()?;
    let options = TestHostOptions { port, beacon_port: Some(DEFAULT_BEACON_PORT), size, ..Default::default() };
    let host = rt.block_on(TestHost::start(options))?;
    println!("Sharing a test picture on {}. Code: {}", host.addr, host.pin);
    println!("Press Ctrl+C to stop.");
    rt.block_on(async {
        let _ = tokio::signal::ctrl_c().await;
    });
    Ok(())
}
