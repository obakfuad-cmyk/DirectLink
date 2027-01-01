//! Loss-tolerant ordering of input events over unreliable datagrams.
//!
//! Losing a pointer move is harmless: the next one supersedes it. Losing a key-up or button-up is
//! not: it leaves the key held on the remote PC. So every datagram repeats the most recent
//! *discrete* events (keys, buttons, wheel, text), numbered consecutively, and the receiver applies
//! each number once.
//!
//! `P0InputDatagram::seq` is the number of the last discrete event in the datagram.

use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use directlink_proto::{InputEvent, P0InputDatagram};
use smallvec::SmallVec;

/// Discrete events kept for repetition.
const HISTORY: usize = 6;
/// Datagram budget for events, leaving room for headers inside the 1200-byte QUIC floor.
const MAX_EVENT_BYTES: usize = 900;
/// Delays after an event at which it is repeated even if nothing else happens.
const REPEATS: [Duration; 4] = [
    Duration::from_millis(8),
    Duration::from_millis(25),
    Duration::from_millis(60),
    Duration::from_millis(140),
];
/// Keep-alive spacing while something is held, so the host can tell "held" from "client gone".
const HELD_KEEPALIVE: Duration = Duration::from_millis(100);

fn is_move(ev: &InputEvent) -> bool {
    matches!(ev, InputEvent::MouseMoveAbs { .. } | InputEvent::MouseMoveRel { .. })
}

fn size_hint(ev: &InputEvent) -> usize {
    match ev {
        InputEvent::UnicodeText(t) => 3 + t.len(),
        _ => 20,
    }
}

/// Client side: numbers events and decides what to repeat.
#[derive(Debug)]
pub struct InputSender {
    last_seq: u32,
    /// Recent discrete events, each with the absolute pointer position that preceded it.
    history: VecDeque<(Option<InputEvent>, InputEvent)>,
    last_discrete: Option<Instant>,
    repeats_sent: usize,
    last_sent: Instant,
    last_abs: Option<InputEvent>,
    held: HeldInputs,
}

impl Default for InputSender {
    fn default() -> Self {
        Self::new()
    }
}

impl InputSender {
    pub fn new() -> Self {
        Self {
            last_seq: 0,
            history: VecDeque::new(),
            last_discrete: None,
            repeats_sent: 0,
            last_sent: Instant::now(),
            last_abs: None,
            held: HeldInputs::default(),
        }
    }

    /// Turn a batch of new events into datagrams. Consecutive pointer moves are merged.
    pub fn push(
        &mut self,
        events: impl IntoIterator<Item = InputEvent>,
        now: Instant,
        ts_us: u64,
    ) -> Vec<P0InputDatagram> {
        let mut out = Vec::new();
        let mut trailing_move: Option<InputEvent> = None;
        for ev in events {
            if is_move(&ev) {
                trailing_move = match (trailing_move.take(), ev) {
                    (
                        Some(InputEvent::MouseMoveRel { dx: a, dy: b }),
                        InputEvent::MouseMoveRel { dx, dy },
                    ) => Some(InputEvent::MouseMoveRel {
                        dx: a.saturating_add(dx),
                        dy: b.saturating_add(dy),
                    }),
                    (Some(prev @ InputEvent::MouseMoveRel { .. }), ev) => {
                        out.push(self.datagram(Some(prev), ts_us));
                        Some(ev)
                    }
                    (_, ev) => Some(ev),
                };
                if let Some(abs @ InputEvent::MouseMoveAbs { .. }) = &trailing_move {
                    self.last_abs = Some(abs.clone());
                }
                continue;
            }
            // Relative motion must not be repeated, so it goes out on its own.
            if let Some(rel @ InputEvent::MouseMoveRel { .. }) = trailing_move.take() {
                out.push(self.datagram(Some(rel), ts_us));
            }
            self.held.observe(&ev);
            let anchor = matches!(ev, InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. })
                .then(|| self.last_abs.clone())
                .flatten();
            self.last_seq = self.last_seq.wrapping_add(1);
            self.history.push_back((anchor, ev));
            if self.history.len() > HISTORY {
                self.history.pop_front();
            }
            self.last_discrete = Some(now);
            self.repeats_sent = 0;
            out.push(self.datagram(None, ts_us));
        }
        if let Some(mv) = trailing_move {
            out.push(self.datagram(Some(mv), ts_us));
        }
        if !out.is_empty() {
            self.last_sent = now;
        }
        out
    }

    /// Call every few milliseconds. Returns a repeat or keep-alive when one is due.
    pub fn poll(&mut self, now: Instant, ts_us: u64) -> Option<P0InputDatagram> {
        let repeat_due = self.last_discrete.is_some_and(|t| {
            REPEATS
                .get(self.repeats_sent)
                .is_some_and(|d| now.saturating_duration_since(t) >= *d)
        });
        if repeat_due {
            self.repeats_sent += 1;
        } else if self.held.is_empty()
            || now.saturating_duration_since(self.last_sent) < HELD_KEEPALIVE
        {
            return None;
        }
        self.last_sent = now;
        Some(self.datagram(None, ts_us))
    }

    /// Events that release everything currently held, e.g. when the window loses focus.
    pub fn release_events(&self) -> Vec<InputEvent> {
        self.held.release_events()
    }

    fn datagram(&self, trailing: Option<InputEvent>, ts_us: u64) -> P0InputDatagram {
        let mut budget = MAX_EVENT_BYTES - trailing.as_ref().map_or(0, size_hint);
        let mut take = 0;
        for (anchor, ev) in self.history.iter().rev() {
            let need = size_hint(ev) + anchor.as_ref().map_or(0, size_hint);
            if need > budget {
                break;
            }
            budget -= need;
            take += 1;
        }
        let mut events = SmallVec::new();
        for (anchor, ev) in self.history.iter().skip(self.history.len() - take) {
            events.extend(anchor.clone());
            events.push(ev.clone());
        }
        events.extend(trailing);
        P0InputDatagram {
            seq: self.last_seq,
            send_ts_us: ts_us,
            prev_delta_count: take as u8,
            events,
        }
    }
}

/// Host side: applies each discrete event once, in order, and ignores stale pointer positions.
#[derive(Debug, Default)]
pub struct InputReceiver {
    last_seq: u32,
    newest_ts_us: u64,
}

impl InputReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Events from `d` that have not been applied yet, in order.
    pub fn accept(&mut self, d: &P0InputDatagram) -> Vec<InputEvent> {
        let count = d.events.iter().filter(|e| !is_move(e)).count() as u32;
        let mut seq = d.seq.wrapping_sub(count);
        let is_newest = d.send_ts_us >= self.newest_ts_us;
        let mut out = Vec::new();
        let mut pending_move = None;
        for ev in &d.events {
            if is_move(ev) {
                pending_move = Some(ev.clone());
                continue;
            }
            seq = seq.wrapping_add(1);
            let anchor = pending_move.take();
            // Wrapping "greater than": newer if it is less than half the number space ahead.
            if (seq.wrapping_sub(self.last_seq) as i32) > 0 {
                self.last_seq = seq;
                out.extend(anchor);
                out.push(ev.clone());
            }
        }
        // Relative motion is a delta, so a late one still counts. A late position does not.
        if let Some(mv) = pending_move {
            if is_newest || matches!(mv, InputEvent::MouseMoveRel { .. }) {
                out.push(mv);
            }
        }
        self.newest_ts_us = self.newest_ts_us.max(d.send_ts_us);
        out
    }
}

/// Keys and mouse buttons currently held down.
#[derive(Debug, Default, Clone)]
pub struct HeldInputs {
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
}

impl HeldInputs {
    pub fn observe(&mut self, ev: &InputEvent) {
        let (set, id, pressed) = match ev {
            InputEvent::HidKey { usage_id, pressed, .. } => (&mut self.keys, *usage_id, *pressed),
            InputEvent::MouseButton { button, pressed } => (&mut self.buttons, *button, *pressed),
            _ => return,
        };
        if pressed {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn release_events(&self) -> Vec<InputEvent> {
        let keys = self.keys.iter().map(|&usage_id| InputEvent::HidKey {
            usage_id,
            pressed: false,
            modifiers: 0,
        });
        let buttons = self.buttons.iter().map(|&button| InputEvent::MouseButton {
            button,
            pressed: false,
        });
        keys.chain(buttons).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(usage_id: u8, pressed: bool) -> InputEvent {
        InputEvent::HidKey { usage_id, pressed, modifiers: 0 }
    }
    fn abs(x: f32) -> InputEvent {
        InputEvent::MouseMoveAbs { monitor_id: 0, norm_x: x, norm_y: 0.5 }
    }
    fn click(pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button: 0, pressed }
    }

    #[test]
    fn lost_key_up_is_recovered_by_a_repeat_without_duplicates() {
        let (mut tx, mut rx, t0) = (InputSender::new(), InputReceiver::new(), Instant::now());
        let down = tx.push([key(4, true)], t0, 1).remove(0);
        assert_eq!(rx.accept(&down), vec![key(4, true)]);
        let _lost = tx.push([key(4, false)], t0, 2);
        let repeat = tx.poll(t0 + Duration::from_millis(10), 3).expect("repeat due");
        assert_eq!(rx.accept(&repeat), vec![key(4, false)]);
        assert!(rx.accept(&repeat).is_empty());
    }

    #[test]
    fn click_lands_where_the_pointer_was_even_if_the_move_was_lost() {
        let (mut tx, mut rx, t0) = (InputSender::new(), InputReceiver::new(), Instant::now());
        let _lost_move = tx.push([abs(0.7)], t0, 1);
        let d = tx.push([click(true)], t0, 2).remove(0);
        assert_eq!(rx.accept(&d), vec![abs(0.7), click(true)]);
    }

    #[test]
    fn reordered_datagrams_do_not_rewind_pointer_or_replay_events() {
        let (mut tx, mut rx, t0) = (InputSender::new(), InputReceiver::new(), Instant::now());
        let a = tx.push([abs(0.1)], t0, 1).remove(0);
        let b = tx.push([key(5, true), abs(0.9)], t0, 2);
        for d in &b {
            rx.accept(d);
        }
        assert!(rx.accept(&a).is_empty());
        assert!(rx.accept(&b[0]).is_empty());
    }

    #[test]
    fn survives_heavy_random_loss() {
        let (mut tx, mut rx, t0) = (InputSender::new(), InputReceiver::new(), Instant::now());
        let (mut got, mut want, mut rng) = (Vec::new(), Vec::new(), 0x9E37_79B9u32);
        let mut lossy = |d: P0InputDatagram, got: &mut Vec<InputEvent>| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            if rng % 100 >= 30 {
                got.extend(rx.accept(&d));
            }
        };
        for i in 0..400u64 {
            let now = t0 + Duration::from_millis(i * 200);
            let ev = key((i % 40) as u8 + 4, i % 2 == 0);
            want.push(ev.clone());
            for d in tx.push([ev], now, i * 200_000) {
                lossy(d, &mut got);
            }
            for ms in (5..200).step_by(5) {
                if let Some(d) = tx.poll(now + Duration::from_millis(ms), i * 200_000 + ms * 1000) {
                    lossy(d, &mut got);
                }
            }
        }
        assert_eq!(got, want);
    }

    #[test]
    fn moves_are_merged_and_held_state_is_released() {
        let (mut tx, t0) = (InputSender::new(), Instant::now());
        assert_eq!(tx.push([abs(0.1), abs(0.2), abs(0.3)], t0, 1).len(), 1);
        let rel = |dx| InputEvent::MouseMoveRel { dx, dy: 1 };
        let d = tx.push([rel(2), rel(3)], t0, 2).remove(0);
        assert_eq!(d.events.last(), Some(&InputEvent::MouseMoveRel { dx: 5, dy: 2 }));
        tx.push([key(0xE0, true), click(true), key(4, true), key(4, false)], t0, 3);
        assert_eq!(tx.release_events(), vec![key(0xE0, false), click(false)]);
        // While held, keep-alives continue after the repeats are exhausted.
        for ms in [10, 30, 70, 150] {
            assert!(tx.poll(t0 + Duration::from_millis(ms), 4).is_some());
        }
        assert!(tx.poll(t0 + Duration::from_millis(200), 4).is_none());
        assert!(tx.poll(t0 + Duration::from_millis(260), 4).is_some());
    }

    #[test]
    fn datagrams_stay_within_wire_limits() {
        let (mut tx, t0) = (InputSender::new(), Instant::now());
        for i in 0..20 {
            let text = InputEvent::UnicodeText("x".repeat(500));
            for d in tx.push([abs(0.1), click(i % 2 == 0), text], t0, i) {
                assert!(d.events.len() <= directlink_proto::MAX_INPUT_EVENTS_PER_DATAGRAM);
                assert!(d.events.iter().map(size_hint).sum::<usize>() <= MAX_EVENT_BYTES);
            }
        }
    }
}
