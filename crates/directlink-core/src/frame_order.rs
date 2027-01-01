//! Puts video frames back in order before they reach the decoder.
//!
//! Small frames travel as datagrams and large ones on a reliable stream, so they can overtake each
//! other, and a datagram frame can be lost for good. Inter-coded frames are only decodable after
//! every frame since the last keyframe, so a gap has to be either filled or skipped with a new
//! keyframe. Feeding the decoder past a gap produces smeared images.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;

/// Frames held while waiting for a gap to fill.
const MAX_BUFFERED: usize = 16;
/// Spacing of repeated keyframe requests.
const REQUEST_INTERVAL: Duration = Duration::from_millis(250);

/// Reorders frames and reports when a keyframe is needed.
#[derive(Debug)]
pub struct FrameSequencer {
    /// Next frame to decode. `None` until the first keyframe or after giving up on a gap.
    next: Option<u32>,
    /// Newest frame already released, kept so that late frames are recognized as stale.
    last_released: Option<u32>,
    buffered: BTreeMap<u32, (bool, Bytes)>,
    gap_since: Option<Instant>,
    last_request: Option<Instant>,
    started: Instant,
    gap_timeout: Duration,
}

impl FrameSequencer {
    pub fn new(now: Instant) -> Self {
        Self {
            next: None,
            last_released: None,
            buffered: BTreeMap::new(),
            gap_since: None,
            last_request: None,
            started: now,
            gap_timeout: Duration::from_millis(40),
        }
    }

    /// How long a missing frame may still arrive. Should grow with the round-trip time.
    pub fn set_gap_timeout(&mut self, timeout: Duration) {
        self.gap_timeout = timeout;
    }

    /// Add a received frame. Returns the frames that can now be decoded, in order.
    pub fn push(&mut self, id: u32, keyframe: bool, data: Bytes, now: Instant) -> Vec<Bytes> {
        if self.last_released.is_some_and(|last| id <= last) {
            return Vec::new();
        }
        if keyframe && self.next.is_none_or(|n| id >= n) {
            // Everything older is superseded.
            self.buffered = self.buffered.split_off(&id);
            self.next = Some(id);
        }
        let Some(next) = self.next else {
            return Vec::new();
        };
        if id < next {
            return Vec::new();
        }
        self.buffered.insert(id, (keyframe, data));
        let mut out = Vec::new();
        let mut next = next;
        while let Some((_, data)) = self.buffered.remove(&next) {
            self.last_released = Some(next);
            next = next.wrapping_add(1);
            out.push(data);
        }
        self.next = Some(next);
        if !out.is_empty() {
            self.gap_since = None;
        }
        if self.buffered.len() > MAX_BUFFERED {
            self.give_up();
        } else if !self.buffered.is_empty() {
            self.gap_since.get_or_insert(now);
        }
        out
    }

    /// The host says `id` is its newest frame. This exposes the loss of the final frame before the
    /// screen goes still, which no later frame would reveal.
    pub fn on_latest(&mut self, id: u32, now: Instant) {
        if self.next.is_some_and(|n| id >= n) {
            self.gap_since.get_or_insert(now);
        }
    }

    /// The decoder rejected a frame, so the chain is broken.
    pub fn on_decode_error(&mut self) {
        self.give_up();
    }

    /// Returns the id of the missing frame when a keyframe request should be sent now.
    pub fn poll_keyframe_request(&mut self, now: Instant) -> Option<u32> {
        if self
            .gap_since
            .is_some_and(|t| now.saturating_duration_since(t) >= self.gap_timeout)
        {
            self.give_up();
        }
        if self.next.is_some() {
            return None;
        }
        let waiting_since = self.last_request.unwrap_or(self.started);
        let first_after_loss = self.last_request.is_none() && self.last_released.is_some();
        if first_after_loss || now.saturating_duration_since(waiting_since) >= REQUEST_INTERVAL {
            self.last_request = Some(now);
            return Some(self.last_released.map_or(0, |l| l.wrapping_add(1)));
        }
        None
    }

    fn give_up(&mut self) {
        if self.next.take().is_some() {
            self.last_request = None;
        }
        self.buffered.clear();
        self.gap_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: u32) -> Bytes {
        Bytes::copy_from_slice(&id.to_le_bytes())
    }

    fn ms(t: Instant, n: u64) -> Instant {
        t + Duration::from_millis(n)
    }

    #[test]
    fn reorders_and_drops_duplicates() {
        let t = Instant::now();
        let mut s = FrameSequencer::new(t);
        assert!(s.push(1, false, f(1), t).is_empty(), "deltas need a keyframe first");
        assert_eq!(s.push(2, true, f(2), t), vec![f(2)]);
        assert!(s.push(4, false, f(4), t).is_empty());
        assert_eq!(s.push(3, false, f(3), t), vec![f(3), f(4)]);
        assert!(s.push(3, false, f(3), t).is_empty());
        assert_eq!(s.poll_keyframe_request(ms(t, 500)), None);
    }

    #[test]
    fn gap_requests_keyframe_then_resumes_on_it() {
        let t = Instant::now();
        let mut s = FrameSequencer::new(t);
        s.push(1, true, f(1), t);
        s.push(3, false, f(3), t);
        assert_eq!(s.poll_keyframe_request(ms(t, 10)), None, "may still arrive");
        assert_eq!(s.poll_keyframe_request(ms(t, 50)), Some(2));
        assert_eq!(s.poll_keyframe_request(ms(t, 60)), None, "rate limited");
        assert_eq!(s.poll_keyframe_request(ms(t, 310)), Some(2), "repeated until it arrives");
        assert!(s.push(4, false, f(4), ms(t, 320)).is_empty());
        assert_eq!(s.push(5, true, f(5), ms(t, 330)), vec![f(5)]);
        assert_eq!(s.push(6, false, f(6), ms(t, 340)), vec![f(6)]);
        assert_eq!(s.poll_keyframe_request(ms(t, 900)), None);
    }

    #[test]
    fn keyframe_skips_a_gap_immediately() {
        let t = Instant::now();
        let mut s = FrameSequencer::new(t);
        s.push(1, true, f(1), t);
        s.push(3, false, f(3), t);
        assert_eq!(s.push(4, true, f(4), t), vec![f(4)]);
        assert!(s.push(2, false, f(2), t).is_empty());
    }

    #[test]
    fn lost_final_frame_is_noticed() {
        let t = Instant::now();
        let mut s = FrameSequencer::new(t);
        s.push(1, true, f(1), t);
        s.on_latest(1, t);
        assert_eq!(s.poll_keyframe_request(ms(t, 100)), None);
        s.on_latest(2, ms(t, 100));
        assert_eq!(s.poll_keyframe_request(ms(t, 150)), Some(2));
    }

    #[test]
    fn asks_for_a_first_keyframe_when_none_arrives() {
        let t = Instant::now();
        let mut s = FrameSequencer::new(t);
        assert_eq!(s.poll_keyframe_request(ms(t, 100)), None);
        assert_eq!(s.poll_keyframe_request(ms(t, 260)), Some(0));
    }
}
