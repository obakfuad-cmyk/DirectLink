use crate::error::ProtoError;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Encode arbitrary bytes into uppercase Crockford Base32 (no padding).
pub fn encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = (input.len() * 8).div_ceil(5);
    let mut out = String::with_capacity(out_len);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in input {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buffer >> bits) & 0x1F) as usize;
            out.push(char::from(ALPHABET[idx]));
        }
    }

    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1F) as usize;
        out.push(char::from(ALPHABET[idx]));
    }

    out
}

/// Decode Crockford Base32 (case-insensitive, normalizes `I`/`L` -> `1`, `O` -> `0`, ignores `-`).
pub fn decode(input: &str) -> Result<Vec<u8>, ProtoError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity((input.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;

    for ch in input.chars() {
        if ch == '-' {
            continue;
        }
        let val = decode_char(ch)?;
        buffer = (buffer << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }

    // Ensure any leftover trailing padding bits are zero.
    if bits > 0 {
        let mask = (1u32 << bits) - 1;
        if (buffer & mask) != 0 {
            return Err(ProtoError::InvalidBase32Char('='));
        }
    }

    Ok(out)
}

fn decode_char(ch: char) -> Result<u8, ProtoError> {
    let up = ch.to_ascii_uppercase();
    match up {
        '0' | 'O' => Ok(0),
        '1' | 'I' | 'L' => Ok(1),
        '2' => Ok(2),
        '3' => Ok(3),
        '4' => Ok(4),
        '5' => Ok(5),
        '6' => Ok(6),
        '7' => Ok(7),
        '8' => Ok(8),
        '9' => Ok(9),
        'A' => Ok(10),
        'B' => Ok(11),
        'C' => Ok(12),
        'D' => Ok(13),
        'E' => Ok(14),
        'F' => Ok(15),
        'G' => Ok(16),
        'H' => Ok(17),
        'J' => Ok(18),
        'K' => Ok(19),
        'M' => Ok(20),
        'N' => Ok(21),
        'P' => Ok(22),
        'Q' => Ok(23),
        'R' => Ok(24),
        'S' => Ok(25),
        'T' => Ok(26),
        'V' => Ok(27),
        'W' => Ok(28),
        'X' => Ok(29),
        'Y' => Ok(30),
        'Z' => Ok(31),
        _ => Err(ProtoError::InvalidBase32Char(ch)),
    }
}
