use thiserror::Error;

/// Errors produced by DirectLink P2P discovery, NAT traversal, relay, and QUIC transport.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Proto(#[from] directlink_proto::ProtoError),

    #[error("crypto error: {0}")]
    Crypto(#[from] directlink_crypto::CryptoError),

    #[error("QUIC configuration error: {0}")]
    QuicConfig(String),

    #[error("QUIC connect error: {0}")]
    Connect(#[from] quinn::ConnectError),

    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),

    #[error("QUIC datagram send error: {0}")]
    SendDatagram(#[from] quinn::SendDatagramError),

    #[error("QUIC write error: {0}")]
    Write(#[from] quinn::WriteError),

    #[error("QUIC read error: {0}")]
    Read(#[from] quinn::ReadExactError),

    #[error("STUN error: {0}")]
    Stun(String),

    #[error("DHT / BEP-44 error: {0}")]
    Dht(String),

    #[error("UPnP / NAT-PMP error: {0}")]
    PortMap(String),

    #[error("mDNS discovery error: {0}")]
    Mdns(String),

    #[error("hole punch failed: {0}")]
    HolePunch(String),

    #[error("relay error: {0}")]
    Relay(String),

    #[error("invalid Wake-on-LAN MAC address: {0}")]
    InvalidMac(String),

    #[error("operation timed out: {0}")]
    Timeout(&'static str),
}
