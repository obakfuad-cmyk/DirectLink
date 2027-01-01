//! Tells decoders that H.264 pictures come in the order they are shown.
//!
//! VideoToolbox leaves that out of the stream's header. A decoder may then hold back as many
//! pictures as fit its buffer, 14 at 1440p, in case one has to be shown earlier. Microsoft's does.

const H264_HIGH: u8 = 100;
const SAR_EXTENDED: u32 = 255;

/// `unit` (a sequence parameter set without its start code) with the limits filled in. `None` if
/// they are there already, or if the header is of a kind VideoToolbox does not write.
pub fn without_reordering(unit: &[u8]) -> Option<Vec<u8>> {
    let (&kind, rest) = unit.split_first()?;
    let data = unescape(rest);
    let mut r = Bits { data: &data, at: 0 };
    if kind & 31 != 7 || r.bits(8)? != u32::from(H264_HIGH) {
        return None;
    }
    r.bits(16)?; // constraints, level
    r.ue()?; // id
    for _ in 0..3 {
        r.ue()?; // chroma format, bit depths
    }
    r.bits(1)?;
    if r.flag()? {
        return None; // scaling matrices
    }
    r.ue()?; // frame number length
    match r.ue()? {
        0 => drop(r.ue()?),
        2 => {}
        _ => return None,
    }
    let references = r.ue()?;
    r.bits(1)?;
    r.ue()?; // width
    r.ue()?; // height
    if !r.flag()? {
        r.bits(1)?; // fields
    }
    r.bits(1)?;
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?; // cropping
        }
    }
    let vui_flag = r.at;
    let has_vui = r.flag()?;
    if has_vui {
        if r.flag()? && r.bits(8)? == SAR_EXTENDED {
            r.bits(32)?;
        }
        if r.flag()? {
            r.bits(1)?; // overscan
        }
        if r.flag()? {
            r.bits(4)?;
            if r.flag()? {
                r.bits(24)?; // colours
            }
        }
        if r.flag()? {
            r.ue()?; // chroma position
            r.ue()?;
        }
        if r.flag()? {
            r.bits(32)?; // timing
            r.bits(32)?;
            r.bits(1)?;
        }
        if r.flag()? || r.flag()? {
            return None; // buffering model
        }
        r.bits(1)?;
        if r.flag()? {
            return None;
        }
    }

    let mut w: Vec<bool> = (0..vui_flag).map(|i| bit(&data, i)).collect();
    w.push(true);
    if has_vui {
        w.extend((vui_flag + 1..r.at - 1).map(|i| bit(&data, i)));
    } else {
        w.extend([false; 8]); // none of the other fields
    }
    w.push(true); // limits follow
    w.push(true); // motion may point outside the picture
    for value in [0, 0, 15, 15, 0, references] {
        // No limits on sizes, the longest motion vectors, no reordering, pictures to keep.
        put_ue(&mut w, value);
    }
    w.push(true); // end
    let mut out = vec![kind];
    let bytes = w.chunks(8).map(|c| c.iter().enumerate().fold(0, |b, (i, &on)| b | u8::from(on) << (7 - i)));
    escape(bytes, &mut out);
    Some(out)
}

fn bit(data: &[u8], at: usize) -> bool {
    data[at / 8] >> (7 - at % 8) & 1 == 1
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn flag(&mut self) -> Option<bool> {
        (self.at < self.data.len() * 8).then(|| {
            self.at += 1;
            bit(self.data, self.at - 1)
        })
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |v, _| Some(v << 1 | u32::from(self.flag()?)))
    }

    /// A number of variable length: zeros, then as many bits after the first one.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
        }
        (zeros < 32).then_some(())?;
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }
}

fn put_ue(out: &mut Vec<bool>, value: u32) {
    let value = value + 1;
    let length = value.ilog2();
    out.extend((0..length).map(|_| false));
    out.extend((0..=length).rev().map(|i| value >> i & 1 == 1));
}

/// A 3 is inserted after two zero bytes, so that the data never looks like a start code.
fn unescape(data: &[u8]) -> Vec<u8> {
    let (mut out, mut zeros) = (Vec::with_capacity(data.len()), 0);
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn escape(data: impl Iterator<Item = u8>, out: &mut Vec<u8>) {
    let mut zeros = 0;
    for b in data {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
    }

    /// Headers VideoToolbox wrote on macOS 27 for 1660x1080, 2214x1440 and 2940x1912.
    #[test]
    fn limits_are_added_once_and_nothing_else_changes() {
        for hex in ["27640032ac5680680227b966a020202040", "27640033ac568022c0b5e6e6a020202040", "27640034ac56802e00f1ee59a808080810"] {
            let old = bytes(hex);
            let new = without_reordering(&old).expect("changed");
            assert_eq!(without_reordering(&new), None, "already there");
            // All bits up to the flag are as before. It is the last one before the end mark.
            let (a, b) = (unescape(&old), unescape(&new));
            let end = (0..a.len() * 8).rev().find(|&i| bit(&a, i)).unwrap();
            assert!((0..end - 1).all(|i| bit(&a, i) == bit(&b, i)));
            assert!(!bit(&a, end - 1) && bit(&b, end - 1));
            let mut r = Bits { data: &b, at: end + 1 };
            assert_eq!([(); 6].map(|()| r.ue().unwrap()), [0, 0, 15, 15, 0, 1]);
            assert!(r.flag().unwrap(), "end mark");
        }
    }

    #[test]
    fn other_data_is_left_alone() {
        assert_eq!(without_reordering(&[]), None);
        assert_eq!(without_reordering(&bytes("28ee3cb0")), None);
        assert_eq!(without_reordering(&bytes("27640033ac56")), None, "cut off");
    }

    #[test]
    fn start_codes_cannot_appear_by_accident() {
        let data = [0, 0, 0, 0, 1, 0, 0, 3, 9];
        let mut out = Vec::new();
        escape(data.into_iter(), &mut out);
        assert_eq!(out, [0, 0, 3, 0, 0, 3, 1, 0, 0, 3, 3, 9]);
        assert_eq!(unescape(&out), data);
    }
}
