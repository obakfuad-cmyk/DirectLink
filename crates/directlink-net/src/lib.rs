//! DirectLink 4-tier serverless P2P transport, NAT traversal, BYON blind relay,
//! and single-socket QUIC 5-lane multiplexer.

pub mod bench;
pub mod dht;
pub mod discovery;
pub mod error;
pub mod lan_beacon;
pub mod mux;
pub mod punch;
pub mod relay;
pub mod stun;
pub mod upnp;
pub mod wol;

pub use bench::{run_five_lane_benchmark, DelayProxy, NetBenchReport};

pub use dht::{
    bep44_target_id, current_slot_bucket, derive_rendezvous_slot, dht_get, dht_put,
    encode_krpc_bencode_put, Bep44MutableItem, LocalDhtNode, RendezvousAnnouncement,
    MAINLINE_BOOTSTRAP_NODES, SLOT_DURATION_SECS,
};
pub use discovery::{
    rank_candidates, score_candidate, DiscoveredPeer, InterfaceKind, MdnsDiscovery,
    ScoredCandidate, MDNS_SERVICE_TYPE,
};
pub use error::NetError;
pub use lan_beacon::{
    discover_lan_hosts, hosts_in_pairing_mode, resolve_peer_on_lan,
    BeaconResponder, BeaconState, DiscoveredLanHost, LanBeaconReply, DEFAULT_BEACON_PORT,
};
pub use mux::{
    bind_tuned_udp_socket, build_transport_config, make_quic_client_config,
    make_quic_server_config, DirectLinkEndpoint, DirectLinkSession, MAX_MTU_TARGET, MIN_MTU_FLOOR,
};
pub use punch::{
    build_punch_probe, expand_predicted_candidates, punch_simultaneous, PUNCH_MAGIC,
};
pub use relay::{
    build_forward_packet, build_register_packet, register_with_relay, send_via_relay, RelayServer,
    RELAY_ACK_MAGIC, RELAY_FORWARD_MAGIC, RELAY_REGISTER_MAGIC,
};
pub use stun::{
    build_binding_request, build_binding_response, discover_reflexive_addr, parse_binding_request,
    parse_binding_response, DEFAULT_STUN_SERVERS, STUN_MAGIC_COOKIE,
};
pub use upnp::{
    build_nat_pmp_udp_request, build_ssdp_discover, build_upnp_add_port_mapping_soap,
    discover_upnp_igd_location, parse_nat_pmp_response, request_nat_pmp_mapping, PortMappingLease,
    NAT_PMP_PORT, SSDP_MULTICAST,
};
pub use wol::{build_magic_packet, parse_mac, send_wake_on_lan};
