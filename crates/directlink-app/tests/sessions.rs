//! Host and client sessions against each other over the loopback interface, without real screens,
//! input or sound. The same rules hold on every system that can host.
#![cfg(any(windows, target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use directlink_app::session::client::{start_client, ClientHandle, ClientOptions, StreamPrefs, Target};
use directlink_app::session::host::{start_host, HostHandle, HostOptions, UnknownPeers};
use directlink_app::session::*;
use directlink_crypto::{DeviceIdentity, PeerBook, PeerRecord};
use directlink_proto::{Capabilities, InputEvent};

/// Without a GPU given, Windows decodes to main memory. A Mac always decodes to video memory.
fn has_pixels(f: &DecodedFrame) -> bool {
    match &f.pixels {
        Pixels::Bgra(b) => !b.is_empty(),
        Pixels::Gpu(_) => cfg!(target_os = "macos"),
    }
}

/// Folder that is removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("directlink_test_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One PC: identity, peer book and state.
struct Pc {
    id: DeviceIdentity,
    book: Arc<RwLock<PeerBook>>,
    book_path: PathBuf,
    shared: Arc<Shared>,
}

impl Pc {
    fn new(dir: &Path, name: &str) -> Self {
        let drop_dir = dir.join(format!("{name}_received"));
        std::fs::create_dir_all(&drop_dir).expect("drop dir");
        Self {
            id: DeviceIdentity::generate(),
            book: Arc::new(RwLock::new(PeerBook::new())),
            book_path: dir.join(format!("{name}.json")),
            shared: Shared::new(drop_dir),
        }
    }

    fn host(&self, rt: &tokio::runtime::Runtime, unknown_peers: UnknownPeers) -> HostHandle {
        let opts = HostOptions {
            bind_addr: "127.0.0.1:0".parse().expect("addr"),
            beacon_port: 0,
            device_name: "Desk".into(),
            unknown_peers,
            permissions: Capabilities::TRUSTED_FULL,
            peer_book: Arc::clone(&self.book),
            peer_book_path: self.book_path.clone(),
            synthetic: true,
        };
        start_host(rt.handle(), self.id.clone(), Arc::clone(&self.shared), opts).expect("host starts")
    }

    fn client(&self, rt: &tokio::runtime::Runtime, beacon_port: u16, target: Target) -> ClientHandle {
        let opts = ClientOptions {
            identity: self.id.clone(),
            peer_book: Arc::clone(&self.book),
            peer_book_path: self.book_path.clone(),
            beacon_port,
            device_name: "Laptop".into(),
            prefs: StreamPrefs { max_width: 1920, max_height: 1080, max_bitrate_mbps: 50 },
            play_audio: false,
            sync_clipboard: false,
            use_devices: false,
            gpu: None,
        };
        start_client(rt.handle(), Arc::clone(&self.shared), opts, target)
    }

    fn allow(&self, other: &Pc) {
        self.book.write().expect("book").upsert(PeerRecord {
            peer_id: *other.id.peer_id().as_bytes(),
            public_key: other.id.public_key_bytes(),
            label: "Laptop".into(),
            trusted: true,
            unattended_allowed: true,
            shared_rendezvous_secret: None,
            last_seen_unix: 0,
            default_capabilities: Capabilities::TRUSTED_FULL,
            outbound: false,
            last_mac: None,
            last_endpoints: Vec::new(),
        });
    }

    /// Wait until `f` returns something.
    fn wait<R>(&self, what: &str, f: impl Fn(&SessionState) -> Option<R>) -> R {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(r) = f(&self.shared.lock()) {
                return r;
            }
            assert!(Instant::now() < deadline, "timed out: {what}. Client: {:?}", self.shared.lock().client);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_connected(&self) {
        self.wait("connected", |s| matches!(s.client, ClientState::Connected { .. }).then_some(()));
    }

    fn wait_failed(&self) -> String {
        self.wait("failure", |s| match &s.client {
            ClientState::Failed(e) => Some(e.clone()),
            _ => None,
        })
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime")
}

fn address(host: &HostHandle) -> Target {
    Target::Address(host.local_addr.to_string())
}

#[test]
fn video_input_and_files_reach_the_other_side() {
    let (rt, dir) = (runtime(), TempDir::new("stream"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    desk.allow(&laptop);
    let mut host = desk.host(&rt, UnknownPeers::Reject);
    let mut client = laptop.client(&rt, 0, address(&host));
    laptop.wait_connected();

    client.send_input(vec![
        InputEvent::MouseMoveRel { dx: 12, dy: -5 },
        InputEvent::HidKey { usage_id: 4, pressed: true, modifiers: 0 },
    ]);
    desk.wait("input", |s| (s.host_input_count >= 2).then_some(()));
    laptop.wait("video", |s| s.frame.as_ref().filter(|f| f.seq >= 30 && has_pixels(f)).map(|_| ()));

    // Input and video keep flowing while files of all sizes are sent.
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(31) >> 3) as u8).collect();
    for (name, data) in [("big.bin", big.as_slice()), ("empty.txt", b""), ("small.txt", b"hello")] {
        let path = dir.0.join(name);
        std::fs::write(&path, data).expect("write");
        client.send_file(path.clone());
        client.send_file(path);
    }
    laptop.wait("deliveries", |s| {
        let done = s.transfers.iter().filter(|t| t.status == TransferStatus::Done).count();
        (done == 6).then_some(())
    });
    let received = |n: &str| std::fs::read(desk.shared.drop_dir.join(n)).expect("received file");
    assert_eq!(received("big.bin"), big);
    assert_eq!(received("big (2).bin"), big, "an existing file is not overwritten");
    assert!(received("empty.txt").is_empty());
    assert_eq!(received("small.txt"), b"hello");

    // And the other way, after the viewer asked for it.
    client.request_files();
    let conn = desk.wait("file request", |s| s.file_request);
    let sent = ["big.bin", "big.bin", "empty.txt", "small.txt"].map(|n| dir.0.join(n)).to_vec();
    host.send_files(conn, sent);
    for (pc, incoming) in [(&desk, false), (&laptop, true)] {
        pc.wait("files from the host", |s| {
            let done = |t: &&Transfer| t.incoming == incoming && t.status == TransferStatus::Done;
            (s.transfers.iter().filter(done).count() == 4).then_some(())
        });
    }
    let received = |n: &str| std::fs::read(laptop.shared.drop_dir.join(n)).expect("received file");
    assert_eq!(received("big.bin"), big);
    assert_eq!(received("big (2).bin"), big);
    assert!(received("empty.txt").is_empty());
    assert_eq!(received("small.txt"), b"hello");
    let frames = laptop.shared.lock().frame.as_ref().map_or(0, |f| f.seq);
    laptop.wait("video goes on", |s| s.frame.as_ref().filter(|f| f.seq > frames + 10).map(|_| ()));

    client.stop();
    desk.wait("disconnect noticed", |s| s.host_peers.is_empty().then_some(()));
    host.stop();
}

#[test]
fn a_file_cut_off_by_a_disconnect_counts_as_failed_on_both_sides() {
    let (rt, dir) = (runtime(), TempDir::new("cutoff"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    desk.allow(&laptop);
    let host = desk.host(&rt, UnknownPeers::Reject);
    let mut client = laptop.client(&rt, 0, address(&host));
    laptop.wait_connected();
    let path = dir.0.join("huge.bin");
    std::fs::File::create(&path).and_then(|f| f.set_len(400 << 20)).expect("file");
    let conn = desk.wait("viewer", |s| s.host_peers.first().map(|p| p.conn_id));
    host.send_files(conn, vec![path]);
    laptop.wait("start", |s| {
        s.transfers.iter().any(|t| matches!(t.status, TransferStatus::Active { .. })).then_some(())
    });
    client.stop();
    for pc in [&desk, &laptop] {
        pc.wait("failure", |s| matches!(s.transfers[0].status, TransferStatus::Failed(_)).then_some(()));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(std::fs::read_dir(&laptop.shared.drop_dir).expect("folder").count(), 0, "a partial file stayed");
}

#[test]
fn pairing_by_code_then_reconnecting_without_one() {
    let (rt, dir) = (runtime(), TempDir::new("pairing"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    let mut host = desk.host(&rt, UnknownPeers::Reject);
    let beacon = host.beacon_port;

    let _c = laptop.client(&rt, beacon, address(&host));
    assert!(laptop.wait_failed().contains("Pair them"), "strangers are turned away");

    // The host is found on the network just because it is showing a code.
    let pin = host.open_pairing_window();
    let wrong = if pin == "000000" { "111111" } else { "000000" };
    let _c = laptop.client(&rt, beacon, Target::Pair { pin: wrong.into(), address: None });
    assert!(laptop.wait_failed().contains("not right"));
    assert!(laptop.book.read().expect("book").iter().next().is_none(), "nothing saved");

    let mut c = laptop.client(&rt, beacon, Target::Pair { pin: pin.clone(), address: None });
    laptop.wait_connected();
    assert!(host.active_pairing_pin().is_none(), "a code works once");
    c.stop();

    let secret = |pc: &Pc, other: &Pc| {
        pc.book.read().expect("book").get(other.id.peer_id()).expect("saved").shared_rendezvous_secret
    };
    assert!(secret(&desk, &laptop).is_some());
    assert_eq!(secret(&desk, &laptop), secret(&laptop, &desk));
    // Access goes one way: the desk may not enter the laptop.
    assert!(!laptop.book.read().expect("book").is_unattended_authorized(desk.id.peer_id()));

    // Both restart from disk, and the host is on another port.
    host.stop();
    drop(host);
    let desk = Pc { book: Arc::new(RwLock::new(load_peer_book(&desk.book_path))), ..desk };
    let laptop = Pc { book: Arc::new(RwLock::new(load_peer_book(&laptop.book_path))), ..laptop };
    let mut host = desk.host(&rt, UnknownPeers::Reject);
    let mut c = laptop.client(&rt, host.beacon_port, Target::Saved(desk.id.peer_id()));
    laptop.wait_connected();
    laptop.wait("video", |s| s.frame.as_ref().map(|_| ()));
    c.stop();
    host.stop();
}

#[test]
fn five_wrong_codes_close_the_pairing_window() {
    let (rt, dir) = (runtime(), TempDir::new("guessing"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    let host = desk.host(&rt, UnknownPeers::Reject);
    let pin = host.open_pairing_window();
    let wrong = if pin == "000000" { "111111" } else { "000000" };
    let addr = Some(host.local_addr.to_string());
    for _ in 0..5 {
        let _c = laptop.client(&rt, 0, Target::Pair { pin: wrong.into(), address: addr.clone() });
        laptop.wait_failed();
    }
    let _c = laptop.client(&rt, 0, Target::Pair { pin, address: addr });
    assert!(laptop.wait_failed().contains("No pairing code"), "even the right code is refused now");
}

#[test]
fn unknown_computers_wait_for_an_answer() {
    let (rt, dir) = (runtime(), TempDir::new("approval"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    let host = desk.host(&rt, UnknownPeers::Ask);
    let ask = || {
        let c = laptop.client(&rt, 0, address(&host));
        let request = desk.wait("question", |s| s.approval.clone());
        assert_eq!(request.name, "Laptop");
        (c, request.id)
    };

    let (_c, id) = ask();
    host.answer_approval(id, Approval::Deny);
    assert!(laptop.wait_failed().contains("declined"));

    let (c, id) = ask();
    host.answer_approval(id, Approval::Once);
    laptop.wait_connected();
    drop(c);
    assert!(!desk.book.read().expect("book").is_unattended_authorized(laptop.id.peer_id()));

    // Giving up while the question is open takes it off the screen.
    let (c, _) = ask();
    drop(c);
    desk.wait("question withdrawn", |s| s.approval.is_none().then_some(()));

    let (_c, id) = ask();
    host.answer_approval(id, Approval::Always);
    laptop.wait_connected();
    assert!(desk.book.read().expect("book").is_unattended_authorized(laptop.id.peer_id()));
}

#[test]
fn permissions_apply_to_a_running_session() {
    let (rt, dir) = (runtime(), TempDir::new("permissions"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    desk.allow(&laptop);
    let host = desk.host(&rt, UnknownPeers::Reject);
    let client = laptop.client(&rt, 0, address(&host));
    laptop.wait_connected();
    laptop.wait("video", |s| s.frame.as_ref().map(|_| ()));

    host.set_permissions(Capabilities::AUDIO_LISTEN);
    laptop.wait("revocation", |s| (s.client_caps == Capabilities::AUDIO_LISTEN).then_some(()));
    std::thread::sleep(Duration::from_millis(300)); // frames already on their way
    let count = || laptop.shared.lock().client_stats.frames;
    let (frames, inputs) = (count(), desk.shared.lock().host_input_count);
    client.send_input(vec![InputEvent::MouseMoveRel { dx: 1, dy: 1 }]);
    let file = dir.0.join("no.txt");
    std::fs::write(&file, b"no").expect("write");
    client.send_file(file);
    let refusal = laptop.wait("refusal", |s| match &s.transfers.first()?.status {
        TransferStatus::Failed(e) => Some(e.clone()),
        _ => None,
    });
    assert!(refusal.contains("does not accept"), "{refusal}");
    assert_eq!(count(), frames, "no more video");
    assert_eq!(desk.shared.lock().host_input_count, inputs, "input is ignored");
    assert!(!desk.shared.drop_dir.join("no.txt").exists());

    host.set_permissions(Capabilities::TRUSTED_FULL);
    laptop.wait("video is back", |s| (s.client_stats.frames > frames + 5).then_some(()));
}

#[test]
fn the_client_learns_why_a_session_ended() {
    let (rt, dir) = (runtime(), TempDir::new("ending"));
    let (desk, laptop) = (Pc::new(&dir.0, "desk"), Pc::new(&dir.0, "laptop"));
    desk.allow(&laptop);
    let mut host = desk.host(&rt, UnknownPeers::Reject);
    let _c = laptop.client(&rt, 0, address(&host));
    laptop.wait_connected();
    host.disconnect_peer(laptop.id.peer_id());
    assert_eq!(laptop.wait_failed(), "Desk ended the session.");

    let _c = laptop.client(&rt, 0, address(&host));
    laptop.wait_connected();
    host.stop();
    assert_eq!(laptop.wait_failed(), "Desk stopped sharing.");
}
