//! The real viewer session against the test host, over QUIC on this Mac.
#![cfg(target_os = "macos")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use directlink_app::platform::Gpu;
use directlink_app::session::client::{start_client, ClientHandle, ClientOptions, StreamPrefs, Target};
use directlink_app::session::{ClientState, Pixels, SessionState, Shared, TransferStatus};
use directlink_crypto::{DeviceIdentity, PeerBook};
use directlink_mac::test_host::{test_picture, TestHost, TestHostOptions};
use directlink_mac_media::{DLHW_CODEC_H264, DLHW_CODEC_HEVC};
use directlink_proto::{ControlMessage, InputEvent};

struct Viewer {
    rt: tokio::runtime::Runtime,
    dir: PathBuf,
    identity: DeviceIdentity,
    book: Arc<RwLock<PeerBook>>,
    shared: Arc<Shared>,
}

impl Viewer {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("directlink_mac_{}_{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        Self {
            rt: tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime"),
            identity: DeviceIdentity::generate(),
            book: Arc::default(),
            shared: Shared::new(dir.clone()),
            dir,
        }
    }

    fn host(&self, options: TestHostOptions) -> TestHost {
        let received = self.dir.join("received");
        std::fs::create_dir_all(&received).expect("dir");
        self.rt.block_on(TestHost::start(TestHostOptions { drop_dir: received, ..options })).expect("host")
    }

    fn connect(&self, target: Target) -> ClientHandle {
        let options = ClientOptions {
            identity: self.identity.clone(),
            peer_book: Arc::clone(&self.book),
            peer_book_path: self.dir.join("peerbook.json"),
            beacon_port: 1, // nobody answers there, so the saved address is used
            device_name: "Mac".into(),
            prefs: StreamPrefs { max_width: 1920, max_height: 1080, max_bitrate_mbps: 50 },
            play_audio: false,
            sync_clipboard: false,
            use_devices: false,
            gpu: Some(Gpu),
        };
        start_client(self.rt.handle(), Arc::clone(&self.shared), options, target)
    }

    fn pair(&self, host: &TestHost, addr: SocketAddr) -> ClientHandle {
        let handle = self.connect(Target::Pair { pin: host.pin.clone(), address: Some(addr.to_string()) });
        self.wait("paired", |s| matches!(s.client, ClientState::Connected { .. }).then_some(()));
        handle
    }

    fn wait<R>(&self, what: &str, f: impl Fn(&SessionState) -> Option<R>) -> R {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(r) = f(&self.shared.lock()) {
                return r;
            }
            assert!(Instant::now() < deadline, "timed out: {what}. {:?}", self.shared.lock().client);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn pairs_shows_the_picture_and_reconnects_without_a_code() {
    for codec in [DLHW_CODEC_H264, DLHW_CODEC_HEVC] {
        let viewer = Viewer::new(&format!("picture{codec}"));
        let host = viewer.host(TestHostOptions { codec, ..Default::default() });
        let mut first = viewer.pair(&host, host.addr);
        let frame = viewer.wait("20 frames", |s| s.frame.clone().filter(|f| f.seq > 20));
        let Pixels::Gpu(picture) = &frame.pixels else { panic!("not decoded by VideoToolbox") };
        assert_eq!((picture.width(), picture.height()), (640, 360));
        // The red bar at the top left and the magenta one at the right, in BGRA.
        let pixels = picture.to_bgra().expect("pixels");
        let source = test_picture(640, 360, 0);
        for x in [50, 590] {
            let at = (20 * 640 + x) * 4;
            for c in 0..3 {
                let (got, want) = (pixels[at + c], source[at + c]);
                assert!(got.abs_diff(want) < 12, "codec {codec}, x {x}: {got} instead of {want}");
            }
        }
        first.stop();

        let _again = viewer.connect(Target::Saved(host.peer_id()));
        viewer.wait("connected again", |s| {
            (matches!(s.client, ClientState::Connected { .. }) && s.frame.is_some() && s.monitors.len() == 2).then_some(())
        });
        assert_eq!(host.received().paired.len(), 1);
    }
}

#[test]
fn a_wrong_code_is_refused() {
    let viewer = Viewer::new("wrong");
    let host = viewer.host(TestHostOptions::default());
    let _handle = viewer.connect(Target::Pair { pin: "000000".into(), address: Some(host.addr.to_string()) });
    let why = viewer.wait("refused", |s| match &s.client {
        ClientState::Failed(e) => Some(e.clone()),
        _ => None,
    });
    assert!(why.contains("code is not right"), "{why}");
    assert!(host.received().paired.is_empty());
}

#[test]
fn input_monitor_choice_and_files_arrive() {
    let viewer = Viewer::new("input");
    let host = viewer.host(TestHostOptions::default());
    let handle = viewer.pair(&host, host.addr);
    let sent = vec![
        InputEvent::HidKey { usage_id: 4, pressed: true, modifiers: 0 },
        InputEvent::HidKey { usage_id: 4, pressed: false, modifiers: 0 },
        InputEvent::UnicodeText("বাংলা".into()),
        InputEvent::MouseWheel { dx: 0, dy: -7 },
        InputEvent::HidKey { usage_id: 0xE0, pressed: true, modifiers: 0 },
    ];
    handle.send_input(sent.clone());
    handle.release_input(); // the window lost focus
    handle.set_stream(StreamPrefs { max_width: 1920, max_height: 1080, max_bitrate_mbps: 20 }, Some(1));
    let file = viewer.dir.join("ছবি.bin");
    let content: Vec<u8> = (0..700_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&file, &content).expect("file");
    handle.send_file(file);
    viewer.wait("file delivered", |s| s.transfers.iter().any(|t| t.status == TransferStatus::Done).then_some(()));

    let received = host.received();
    let release = InputEvent::HidKey { usage_id: 0xE0, pressed: false, modifiers: 0 };
    assert_eq!(received.input, [sent, vec![release]].concat());
    assert!(received.control.iter().any(|m| matches!(m, ControlMessage::StreamSettings { monitor_id: 1, .. })));
    assert_eq!(std::fs::read(&received.files[0]).expect("received"), content);
}

#[test]
fn files_from_the_host_are_saved_in_the_drop_folder() {
    let viewer = Viewer::new("receive");
    let from = viewer.dir.join("on the PC");
    std::fs::create_dir_all(&from).expect("dir");
    let file = from.join("ছবি ১.bin");
    let content: Vec<u8> = (0..700_000u32).map(|i| (i * 11 % 251) as u8).collect();
    std::fs::write(&file, &content).expect("file");
    let host = viewer.host(TestHostOptions { file_to_send: Some(file), ..Default::default() });
    let handle = viewer.pair(&host, host.addr);
    handle.request_files();
    viewer.wait("file received", |s| {
        s.transfers.iter().any(|t| t.incoming && t.status == TransferStatus::Done).then_some(())
    });
    assert_eq!(std::fs::read(viewer.dir.join("ছবি ১.bin")).expect("received"), content);
    // The host is told that it arrived whole, and the picture goes on.
    let deadline = Instant::now() + Duration::from_secs(5);
    let told = |m: &ControlMessage| matches!(m, ControlMessage::FileTransferResult { ok: true, .. });
    while !host.received().control.iter().any(told) {
        assert!(Instant::now() < deadline, "the host was not told");
        std::thread::sleep(Duration::from_millis(5));
    }
    let seen = viewer.shared.lock().frame.as_ref().map_or(0, |f| f.seq);
    viewer.wait("more pictures", |s| s.frame.as_ref().filter(|f| f.seq > seen + 10).map(|_| ()));
}

/// Passes packets on between the viewer and the host until `cut` is set.
async fn relay(socket: tokio::net::UdpSocket, host: SocketAddr, cut: Arc<AtomicBool>) {
    let out = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("socket");
    let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
    let mut viewer = None;
    loop {
        tokio::select! {
            r = socket.recv_from(&mut a) => if let Ok((n, from)) = r {
                viewer = Some(from);
                if !cut.load(Ordering::Relaxed) { let _ = out.send_to(&a[..n], host).await; }
            },
            r = out.recv_from(&mut b) => if let (Ok((n, _)), Some(to)) = (r, viewer) {
                if !cut.load(Ordering::Relaxed) { let _ = socket.send_to(&b[..n], to).await; }
            },
        }
    }
}

#[test]
fn recovers_from_a_short_gap_and_from_a_lost_connection() {
    let viewer = Viewer::new("drop");
    let host = viewer.host(TestHostOptions::default());
    let socket = viewer.rt.block_on(tokio::net::UdpSocket::bind("127.0.0.1:0")).expect("socket");
    let addr = socket.local_addr().expect("addr");
    let cut = Arc::new(AtomicBool::new(false));
    viewer.rt.spawn(relay(socket, host.addr, Arc::clone(&cut)));
    let _handle = viewer.pair(&host, addr);
    let seq = |s: &SessionState| s.frame.as_ref().map_or(0, |f| f.seq);
    viewer.wait("picture", |s| (seq(s) > 10).then_some(()));

    // Shorter than the connection's timeout: the same connection goes on.
    cut.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(1));
    cut.store(false, Ordering::Relaxed);
    let before = seq(&viewer.shared.lock());
    viewer.wait("picture after a gap", |s| (seq(s) > before + 10).then_some(()));
    assert!(matches!(viewer.shared.lock().client, ClientState::Connected { .. }));

    // Long enough to lose the connection, which is then made again.
    cut.store(true, Ordering::Relaxed);
    viewer.wait("noticed", |s| matches!(s.client, ClientState::Connecting { .. }).then_some(()));
    cut.store(false, Ordering::Relaxed);
    viewer.wait("connected again", |s| matches!(s.client, ClientState::Connected { .. }).then_some(()));
    let before = seq(&viewer.shared.lock());
    viewer.wait("picture again", |s| (seq(s) != before && seq(s) > 5).then_some(()));
}
