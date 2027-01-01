use hkdf::Hkdf;
use sha2::Sha256;

use crate::error::CryptoError;

/// TLS 1.3 key exporter label used to bind SAS verification to the exact TLS session.
pub const SAS_EXPORTER_LABEL: &[u8] = b"EXPORTER-directlink-sas-v1";

/// 256 unambiguous phonetic English words (6 words = 48 bits of MITM resistance).
pub const SAS_WORDLIST: [&str; 256] = [
    "acorn", "amber", "anchor", "anvil", "apple", "apron", "arch", "arrow", "aspen", "atlas",
    "badge", "barge", "basin", "beacon", "berry", "birch", "blade", "bloom", "board", "boulder",
    "branch", "brass", "breeze", "brick", "bridge", "brook", "brush", "bucket", "cabin", "cable",
    "cactus", "camel", "canal", "candle", "canyon", "carpet", "castle", "cedar", "chalk", "chart",
    "cherry", "chisel", "chrome", "cinder", "circle", "clamp", "cliff", "clock", "cloud", "clover",
    "cobalt", "comet", "compass", "copper", "coral", "cotton", "cradle", "crane", "creek", "crest",
    "crown", "crystal", "daisy", "dawn", "delta", "desert", "dial", "dock", "dome", "dragon",
    "drift", "drum", "dune", "eagle", "earth", "echo", "ember", "emerald", "engine", "falcon",
    "feather", "fennel", "fern", "fiber", "field", "finch", "fjord", "flame", "flask", "flint",
    "flora", "flute", "fog", "forest", "forge", "fossil", "fox", "frost", "gable", "garden",
    "garnet", "gate", "gecko", "geyser", "glacier", "glass", "globe", "grain", "granite", "grape",
    "gravel", "grove", "guitar", "harbor", "harp", "hawk", "hazel", "hearth", "helmet", "heron",
    "hill", "hollow", "honey", "horn", "hound", "igloo", "indigo", "ink", "inlet", "iron",
    "island", "ivory", "jacket", "jade", "jasper", "jetty", "jewel", "jungle", "juniper", "kayak",
    "kelp", "kettle", "key", "kite", "knoll", "ladder", "lagoon", "lake", "lamp", "lance",
    "lantern", "larch", "lark", "laser", "latch", "laurel", "lava", "leaf", "ledge", "lemon",
    "lens", "lichen", "lilac", "linden", "linen", "lion", "lizard", "llama", "lock", "lodge",
    "lotus", "lumber", "lunar", "lynx", "magnet", "magpie", "maple", "marble", "marsh", "mast",
    "meadow", "melon", "mesa", "metal", "meteor", "mill", "mint", "mirror", "mist", "moon",
    "moss", "moth", "mount", "mouse", "mulch", "needle", "nest", "nickel", "north", "nutmeg",
    "oak", "oasis", "oar", "oat", "ocean", "olive", "onion", "onyx", "opal", "orange",
    "orbit", "orchid", "oriole", "osprey", "otter", "owl", "paddle", "palm", "panda", "panel",
    "paper", "park", "parrot", "path", "peach", "peak", "pearl", "pebble", "pelican", "pencil",
    "pepper", "perch", "petal", "pewter", "piano", "pier", "pine", "pipe", "planet", "plank",
    "plaza", "plover", "plum", "pocket", "pond", "poplar", "portal", "prism", "puffin", "quartz",
    "quail", "quill", "quiver", "rabbit", "radar", "radish",
];

/// Derive a symmetric 6-word Short Authentication String bound to the TLS 1.3 exporter
/// and both peers' Ed25519 public keys (sorted so both sides obtain identical words).
pub fn derive_sas_words(
    tls_exporter_32: &[u8; 32],
    pk_a: &[u8; 32],
    pk_b: &[u8; 32],
) -> Result<[&'static str; 6], CryptoError> {
    let (first, second) = if pk_a <= pk_b {
        (pk_a, pk_b)
    } else {
        (pk_b, pk_a)
    };
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(first);
    salt[32..].copy_from_slice(second);

    let hk = Hkdf::<Sha256>::new(Some(&salt), tls_exporter_32);
    let mut okm = [0u8; 6];
    hk.expand(SAS_EXPORTER_LABEL, &mut okm)
        .map_err(|_| CryptoError::HkdfError)?;

    Ok([
        SAS_WORDLIST[usize::from(okm[0])],
        SAS_WORDLIST[usize::from(okm[1])],
        SAS_WORDLIST[usize::from(okm[2])],
        SAS_WORDLIST[usize::from(okm[3])],
        SAS_WORDLIST[usize::from(okm[4])],
        SAS_WORDLIST[usize::from(okm[5])],
    ])
}
