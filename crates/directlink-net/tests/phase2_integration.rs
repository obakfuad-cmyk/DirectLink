use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use directlink_net::{
    build_binding_response, build_magic_packet, build_nat_pmp_udp_request, build_ssdp_discover,
    build_upnp_add_port_mapping_soap, current_slot_bucket, dht_get, dht_put,
    discover_reflexive_addr, expand_predicted_candidates, parse_binding_request, parse_mac,
    parse_nat_pmp_response, punch_simultaneous, rank_candidates, register_with_relay,
    run_five_lane_benchmark, score_candidate, send_via_relay, Bep44MutableItem, InterfaceKind,
    LocalDhtNode, RelayServer, RendezvousAnnouncement,
};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use tokio::net::UdpSocket;

#[tokio::test]
async fn five_lane_quic_priority_and_ledbat_over_delay_proxy() {
    // 250 P0 ticks at 1000 Hz + concurrent P1 audio + P2 video + 512 KiB P4 transfer over direct loopback.
    let report = run_five_lane_benchmark(250, 512 * 1024, Duration::ZERO)
        .await
        .expect("benchmark runs");

    assert!(report.sas_match, "mutual TLS 1.3 SAS must match across QUIC peers");
    assert!(
        report.p0_received >= 200,
        "expected most P0 packets delivered, got {}",
        report.p0_received
    );
    assert!(report.p1_received >= 30, "expected P1 audio packets delivered");
    assert!(report.p2_received >= 20, "expected P2 video shards delivered");
    assert_eq!(
        report.p4_bytes_transferred,
        512 * 1024,
        "P4 must complete all chunks cleanly"
    );
    assert!(
        report.p0_p50_us < 5_000,
        "expected sub-5ms P0 p50 latency, got {} us",
        report.p0_p50_us
    );
    assert!(
        report.p0_p99_us < 25_000,
        "expected bounded P0 p99 latency (<25ms under default 15.6ms Windows tick), got {} us",
        report.p0_p99_us
    );
}

#[tokio::test]
async fn stun_ipv4_and_ipv6_xor_mapped_round_trip() {
    let server_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind stun");
    let server_addr = server_sock.local_addr().expect("addr");
    let expected_v6 = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 1, 2, 3, 4, 5)),
        54321,
    );

    let srv = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        // Serve 1st query with real source IPv4, 2nd query with IPv6 XOR-MAPPED-ADDRESS.
        for i in 0..2 {
            let (n, from) = server_sock.recv_from(&mut buf).await.expect("recv");
            let tx = parse_binding_request(&buf[..n]).expect("valid binding req");
            let mapped = if i == 0 { from } else { expected_v6 };
            let resp = build_binding_response(&tx, mapped);
            server_sock.send_to(&resp, from).await.expect("send resp");
        }
    });

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind cli");
    let local = client.local_addr().expect("local");

    let got_v4 = discover_reflexive_addr(&client, server_addr, Duration::from_secs(2))
        .await
        .expect("stun v4");
    assert_eq!(got_v4, local);

    let got_v6 = discover_reflexive_addr(&client, server_addr, Duration::from_secs(2))
        .await
        .expect("stun v6");
    assert_eq!(got_v6, expected_v6);
    srv.await.expect("srv done");
}

#[tokio::test]
async fn bep44_dht_encrypted_put_get_and_wrong_secret_rejection() {
    let dht = LocalDhtNode::spawn("127.0.0.1:0".parse().expect("bind"))
        .await
        .expect("spawn dht");

    let sk = SigningKey::generate(&mut OsRng);
    let pk = *sk.verifying_key().as_bytes();
    let secret = [0x42u8; 32];
    let wrong_secret = [0x99u8; 32];
    let bucket = current_slot_bucket();

    let announcement = RendezvousAnnouncement {
        peer_id: [0x11; 16],
        endpoints: vec!["203.0.113.10:44330".parse().expect("ip")],
        relay_hint: None,
        punch_at_unix_ms: 1_900_000_000_000,
    };

    let item = Bep44MutableItem::seal(&sk, &secret, bucket, 1, &announcement).expect("seal");
    dht_put(dht.addr(), &item, Duration::from_secs(2))
        .await
        .expect("put");

    let fetched = dht_get(dht.addr(), item.target, Duration::from_secs(2))
        .await
        .expect("get")
        .expect("present");
    let opened = fetched.open(&pk, &secret, bucket).expect("open");
    assert_eq!(opened, announcement);

    // Wrong shared secret must fail AEAD decryption.
    assert!(fetched.open(&pk, &wrong_secret, bucket).is_err());

    // Tampered signature must fail strict Ed25519 verification.
    let mut bad = fetched;
    bad.sig[0] ^= 0xFF;
    assert!(bad.open(&pk, &secret, bucket).is_err());

    dht.stop();
}

#[tokio::test]
async fn simultaneous_udp_hole_punch_and_byon_relay() {
    let a = UdpSocket::bind("127.0.0.1:0").await.expect("a");
    let b = UdpSocket::bind("127.0.0.1:0").await.expect("b");
    let addr_a = a.local_addr().expect("addr_a");
    let addr_b = b.local_addr().expect("addr_b");
    let nonce = [0x77u8; 16];

    let predicted = expand_predicted_candidates(&[addr_b], 3);
    assert_eq!(predicted.len(), 4);

    let ta = tokio::spawn(async move {
        punch_simultaneous(&a, &[addr_b], nonce, 0, Duration::from_secs(2)).await
    });
    let tb = tokio::spawn(async move {
        punch_simultaneous(&b, &[addr_a], nonce, 0, Duration::from_secs(2)).await
    });

    assert_eq!(ta.await.expect("join a").expect("punch a"), addr_b);
    assert_eq!(tb.await.expect("join b").expect("punch b"), addr_a);

    // BYON blind relay forwarding test
    let relay = RelayServer::spawn("127.0.0.1:0".parse().expect("relay"))
        .await
        .expect("spawn relay");
    let ra = UdpSocket::bind("127.0.0.1:0").await.expect("ra");
    let rb = UdpSocket::bind("127.0.0.1:0").await.expect("rb");
    let id_a = [0xA1u8; 16];
    let id_b = [0xB2u8; 16];
    register_with_relay(&ra, relay.addr(), id_a, Duration::from_secs(2))
        .await
        .expect("reg a");
    register_with_relay(&rb, relay.addr(), id_b, Duration::from_secs(2))
        .await
        .expect("reg b");

    let secret_blob = b"opaque-encrypted-quic-packet";
    send_via_relay(&ra, relay.addr(), id_b, secret_blob)
        .await
        .expect("fwd");
    let mut buf = [0u8; 128];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), rb.recv_from(&mut buf))
        .await
        .expect("no timeout")
        .expect("recv");
    assert_eq!(&buf[..n], secret_blob);
    relay.stop();
}

#[test]
fn wol_upnp_nat_pmp_and_candidate_scoring() {
    let mac = parse_mac("AA:BB:CC:DD:EE:FF").expect("mac");
    let magic = build_magic_packet(mac);
    assert_eq!(magic.len(), 102);
    assert!(magic[0..6].iter().all(|&b| b == 0xFF));
    assert_eq!(&magic[6..12], &mac);
    assert_eq!(&magic[96..102], &mac);

    let req = build_nat_pmp_udp_request(44330, 44330, 3600);
    assert_eq!(req.len(), 12);
    let mut resp = [0u8; 16];
    resp[0] = 0;
    resp[1] = 129;
    resp[8..10].copy_from_slice(&44330u16.to_be_bytes());
    resp[10..12].copy_from_slice(&44331u16.to_be_bytes());
    resp[12..16].copy_from_slice(&3600u32.to_be_bytes());
    let lease = parse_nat_pmp_response(&resp).expect("nat-pmp parse");
    assert_eq!(lease.external_port, 44331);

    assert!(build_ssdp_discover().contains("InternetGatewayDevice"));
    assert!(build_upnp_add_port_mapping_soap(
        Ipv4Addr::new(192, 168, 1, 10),
        44330,
        44330,
        3600,
        "DirectLink"
    )
    .contains("AddPortMapping"));

    let mut cands = vec![
        score_candidate("203.0.113.5:9000".parse().expect("wan"), Some(InterfaceKind::Relay)),
        score_candidate("192.168.1.5:9000".parse().expect("lan"), None),
        score_candidate("[fe80::1]:9000".parse().expect("ll"), None),
    ];
    rank_candidates(&mut cands);
    assert_eq!(cands[0].kind, InterfaceKind::Usb4Thunderbolt);
    assert_eq!(cands[2].kind, InterfaceKind::Relay);
}

#[tokio::test]
async fn lan_beacon_discovers_host_and_reports_pairing_mode() {
    use directlink_net::{
        discover_lan_hosts, hosts_in_pairing_mode, resolve_peer_on_lan, BeaconResponder, BeaconState,
    };

    let peer_id = [0x33u8; 16];
    let mut responder = BeaconResponder::spawn(
        "127.0.0.1:0".parse().expect("bind"),
        BeaconState {
            peer_id,
            device_name: "Office-PC".into(),
            quic_port: 45123,
            pairing_active: false,
        },
    )
    .await
    .expect("spawn beacon");
    let bport = responder.beacon_port();

    // Initially discoverable, but pairing is inactive
    let hosts = discover_lan_hosts(bport, Duration::from_millis(120))
        .await
        .expect("discover");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].device_name, "Office-PC");
    assert_eq!(hosts[0].addr.port(), 45123);
    assert!(!hosts[0].pairing_active);

    let pairing = || hosts_in_pairing_mode(bport, Duration::from_millis(120));
    assert!(pairing().await.expect("scan").is_empty());
    responder.set_pairing_active(true);
    let open = pairing().await.expect("scan");
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].peer_id, open[0].addr.port()), (peer_id, 45123));

    // Simulate Host restart on a new port -> PeerId resolver follows it cleanly
    responder.set_pairing_active(false);
    responder.set_quic_port(46789);
    let moved = resolve_peer_on_lan(peer_id, bport, Duration::from_millis(120))
        .await
        .expect("resolve peer")
        .expect("found moved");
    assert_eq!(moved.addr.port(), 46789);

    responder.stop();
}
