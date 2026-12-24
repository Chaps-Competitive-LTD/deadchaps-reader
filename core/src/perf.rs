//! The frame rate and the ping, for the Companion's Frame rate widget and
//! its overlay piece (3 Dec 2026). Read only while the app asks for them
//! ([`crate::protocol::ToReader::WantPerf`]).
//!
//! Frame rate: engine2.dll keeps a ring of the last ten frames in its own
//! data, one record each `RING_STRIDE` bytes, the frames in order round the
//! slots (frame n + 1 in the slot after frame n's, from a slot that differs
//! between runs of the game), with the frame number at +0x0 and the frame's start time in
//! seconds, a double, at +0x20. Frames between two reads over the time
//! between them is the frame rate; the longest gap inside the ring is the
//! worst recent frame. The ring is found by that shape, so it is found again
//! after a patch moves it. Checked against the game's own telemetry readout
//! (`cl_hud_telemetry_frametime_show 2`): about 450 both ways, and about 42
//! both ways with the game in the background.
//!
//! Ping: Steam networking keeps the connection's status
//! (`SteamNetConnectionRealTimeStatus_t`) in the game's heap: the state
//! (3, connected), the ping in ms, the local and remote quality (0 to 1, or
//! -1 when unknown), then packets and bytes a second out and in. It moves
//! each match, so the reader looks for it once a match, a slice each second.
//! The hideout runs on the player's own PC and has no such record.
//!
//! The heap also holds other records that pass the rest of that shape: in a
//! match on 24 Dec 2026 a look found 342 and in the hideout after it 120, all
//! unchanging, with pings of 1 to 3 ms and small whole numbers where the
//! qualities go, which read as floats of about 1e-45 (the largest 1.9e-42).
//! The live record had both qualities at 1.0 and changed every second. So a
//! quality must be at least [`LEAST_QUALITY`], and of what is left the watcher
//! trusts the record that changes.

use serde::{Deserialize, Serialize};

pub const RING_STRIDE: usize = 0x28;
pub const RING_LEN: usize = 10;
pub const RING_BYTES: usize = RING_STRIDE * RING_LEN;
const RING_TIME: usize = 0x20;
/// A frame longer than this is a loading screen or a stall, not a frame
/// rate: such a ring is still the ring, but no rate is worked out from it.
const LONGEST_FRAME: f64 = 2.0;

pub const STATUS_BYTES: usize = 32;
const MAX_PING: i32 = 1000;

/// One reading, sent to the app once a second while it asks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Perf {
    /// Frames a second since the last reading.
    pub fps: f32,
    /// The longest of the last ten frames, in ms.
    pub worst_ms: f32,
    /// The ping to the match server, in ms; none outside a match or until
    /// the connection record is found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping_ms: Option<u32>,
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(buf: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn f32_at(buf: &[u8], at: usize) -> Option<f32> {
    Some(f32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn f64_at(buf: &[u8], at: usize) -> Option<f64> {
    Some(f64::from_le_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

/// The ring's frames as (frame number, start time), oldest first, or None
/// when `buf` (the ring's bytes) is not the ring: ten consecutive frame
/// numbers in order round the slots, with start times that rise with the
/// number.
pub fn frames(buf: &[u8]) -> Option<[(u32, f64); RING_LEN]> {
    let mut out = [(0_u32, 0.0_f64); RING_LEN];
    let first = u32_at(buf, 0)?;
    for (slot, frame) in out.iter_mut().enumerate() {
        let at = slot * RING_STRIDE;
        let number = u32_at(buf, at)?;
        let time = f64_at(buf, at + RING_TIME)?;
        // the frame number less the slot is the same in every slot, mod ten
        let in_turn = (i64::from(number) - i64::from(first) - slot as i64).rem_euclid(RING_LEN as i64) == 0;
        if number < RING_LEN as u32 || !in_turn || !(time.is_finite() && time > 0.0) {
            return None;
        }
        *frame = (number, time);
    }
    out.sort_unstable_by_key(|f| f.0);
    let consecutive = out.windows(2).all(|w| w[0].0.checked_add(1) == Some(w[1].0) && w[1].1 > w[0].1);
    consecutive.then_some(out)
}

/// Where the ring starts in `buf` (a module's bytes), searched every 8 bytes.
pub fn find_ring(buf: &[u8]) -> Option<usize> {
    (0..buf.len().saturating_sub(RING_BYTES)).step_by(8).find(|&at| {
        // the cheap test first: the next slot holds the next frame, or the oldest
        let next = |n: u32| u32_at(buf, at + RING_STRIDE).is_some_and(|m| n.checked_add(1) == Some(m) || m.checked_add(9) == Some(n));
        u32_at(buf, at).is_some_and(|n| n >= RING_LEN as u32 && next(n))
            && frames(&buf[at..at + RING_BYTES]).is_some()
    })
}

/// The newest frame in a ring read, and the longest gap between its frames
/// in ms (None when a gap is a stall, not a frame).
pub fn newest_and_worst(ring: &[(u32, f64); RING_LEN]) -> ((u32, f64), Option<f32>) {
    let worst = ring.windows(2).map(|w| w[1].1 - w[0].1).fold(0.0_f64, f64::max);
    (ring[RING_LEN - 1], (worst <= LONGEST_FRAME).then_some((worst * 1000.0) as f32))
}

/// Frames a second between two newest frames, or None when no time passed,
/// the frame count went backwards (the game restarted its count) or the gap
/// is too long to be a rate.
pub fn fps(before: (u32, f64), now: (u32, f64)) -> Option<f32> {
    let (frames, secs) = (now.0.checked_sub(before.0)?, now.1 - before.1);
    (secs > 0.0 && secs < 30.0 && frames > 0).then(|| (f64::from(frames) / secs) as f32)
}

/// The least connection quality taken as one. A link delivering under 1% of
/// its packets is not playable; the lookalikes' "qualities" are whole numbers
/// read as floats, under 1e-41.
pub const LEAST_QUALITY: f32 = 0.01;

/// A connection's quality: -1 while unknown, else from [`LEAST_QUALITY`] to 1.
fn quality_ok(q: f32) -> bool {
    q == -1.0 || (LEAST_QUALITY..=1.0).contains(&q)
}

/// The ping, when `buf` at `at` has the connection status's shape: state 3
/// or 4, a ping of 1 to 1000 ms, both qualities 0.01 to 1 (or -1), and
/// packets (5 to 1000 a second) and bytes (under 10 MB a second) both ways.
pub fn status_ping(buf: &[u8], at: usize) -> Option<u32> {
    let state = i32_at(buf, at)?;
    let ping = i32_at(buf, at + 4)?;
    let (ql, qr) = (f32_at(buf, at + 8)?, f32_at(buf, at + 12)?);
    let (out_p, out_b, in_p, in_b) = (f32_at(buf, at + 16)?, f32_at(buf, at + 20)?, f32_at(buf, at + 24)?, f32_at(buf, at + 28)?);
    let packets = |p: f32| (5.0..=1000.0).contains(&p);
    let bytes = |b: f32| b > 0.0 && b < 1e7;
    (matches!(state, 3 | 4)
        && (1..=MAX_PING).contains(&ping)
        && quality_ok(ql)
        && quality_ok(qr)
        && packets(out_p)
        && packets(in_p)
        && bytes(out_b)
        && bytes(in_b))
    .then_some(ping as u32)
}

/// Every 4-byte aligned offset in `buf` holding the connection status.
/// `base` is `buf`'s address, so alignment is the address's.
pub fn find_status(buf: &[u8], base: usize) -> Vec<usize> {
    let first = (4 - base % 4) % 4;
    (first..buf.len().saturating_sub(STATUS_BYTES - 1))
        .step_by(4)
        // the cheap test first: the state
        .filter(|&at| matches!(buf[at], 3 | 4) && buf[at + 1..at + 4] == [0, 0, 0] && status_ping(buf, at).is_some())
        .collect()
}

/// Reads in a row that a record must change in before it is given up as a
/// stale copy. The live status changes every second.
pub const STILL_READS: u32 = 5;

/// Records with the connection status's shape, read once a second until one
/// shows it is the live one by changing.
#[derive(Debug, Default)]
pub struct StatusWatch {
    seen: Vec<Seen>,
}

#[derive(Debug)]
struct Seen {
    at: usize,
    last: Option<[u8; STATUS_BYTES]>,
    live: bool,
    still: u32,
}

impl StatusWatch {
    pub fn new(found: &[usize]) -> Self {
        Self { seen: found.iter().map(|&at| Seen { at, last: None, live: false, still: 0 }).collect() }
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Where the live record is, once one has changed.
    pub fn live_at(&self) -> Option<usize> {
        self.seen.iter().find(|s| s.live).map(|s| s.at)
    }

    /// One read of each record (`read` gives its bytes, none when the read
    /// fails). A record that loses the shape, or does not change in
    /// [`STILL_READS`] reads, is dropped. Returns the first live record's ping.
    pub fn step(&mut self, mut read: impl FnMut(usize) -> Option<[u8; STATUS_BYTES]>) -> Option<u32> {
        let mut ping = None;
        self.seen.retain_mut(|s| {
            let Some(now) = read(s.at) else { return false };
            let Some(p) = status_ping(&now, 0) else { return false };
            if let Some(last) = s.last.replace(now) {
                if last == now {
                    s.still += 1;
                } else {
                    s.live = true;
                    s.still = 0;
                }
            }
            if s.live && ping.is_none() {
                ping = Some(p);
            }
            s.live || s.still < STILL_READS
        });
        ping
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring as engine2 keeps it: frame `n` in slot `(n + turn) % 10`, the
    /// newest `newest`, `gap` seconds apart.
    fn ring_turned(newest: u32, gap: f64, turn: usize) -> Vec<u8> {
        let mut buf = vec![0_u8; RING_BYTES];
        for n in newest - 9..=newest {
            let at = ((n as usize + turn) % RING_LEN) * RING_STRIDE;
            buf[at..at + 4].copy_from_slice(&n.to_le_bytes());
            buf[at + 4..at + 8].copy_from_slice(&(n / 7).to_le_bytes()); // a server tick, ignored
            buf[at + RING_TIME..at + RING_TIME + 8].copy_from_slice(&(1000.0 + f64::from(n) * gap).to_le_bytes());
        }
        buf
    }

    fn ring(newest: u32, gap: f64) -> Vec<u8> {
        ring_turned(newest, gap, 0)
    }

    #[test]
    fn the_ring_starts_at_any_slot() {
        // as read live on 3 Dec 2026: frames 111332 to 111341 from slot 0
        for turn in 0..RING_LEN {
            let f = frames(&ring_turned(111_341, 0.025, turn)).unwrap();
            assert_eq!((f[0].0, f[9].0), (111_332, 111_341), "turn {turn}");
        }
        let mut module = vec![0xAB_u8; 0x4000];
        module[0x1F08..0x1F08 + RING_BYTES].copy_from_slice(&ring_turned(111_341, 0.025, 8));
        assert_eq!(find_ring(&module), Some(0x1F08));
    }

    #[test]
    fn the_ring_is_ten_consecutive_frames_in_their_slots() {
        let f = frames(&ring(123_457, 0.004)).unwrap();
        assert_eq!(f[0].0, 123_448);
        assert_eq!(f[9].0, 123_457);
        let ((n, _), worst) = newest_and_worst(&f);
        assert_eq!(n, 123_457);
        assert!((worst.unwrap() - 4.0).abs() < 0.01);
        // a frame out of its slot, a gap in the numbers, or time standing still: not the ring
        let mut moved = ring(123_457, 0.004);
        moved.swap(0, RING_STRIDE);
        assert!(frames(&moved).is_none());
        let mut gap = ring(123_457, 0.004);
        gap[3 * RING_STRIDE..3 * RING_STRIDE + 4].copy_from_slice(&123_463_u32.to_le_bytes());
        assert!(frames(&gap).is_none());
        assert!(frames(&ring(123_457, 0.0)).is_none());
        assert!(frames(&vec![0_u8; RING_BYTES]).is_none(), "zeroed memory is not a ring");
    }

    #[test]
    fn the_ring_is_found_inside_a_module_by_its_shape() {
        let mut module = vec![0_u8; 0x10_000];
        for (i, b) in module.iter_mut().enumerate() {
            *b = (i * 31 % 251) as u8;
        }
        let r = ring(50_000, 0.0022);
        module[0x8F40..0x8F40 + RING_BYTES].copy_from_slice(&r);
        assert_eq!(find_ring(&module), Some(0x8F40));
        assert_eq!(find_ring(&module[..0x8F40]), None);
        // the largest numbers do not overflow the search
        assert_eq!(find_ring(&vec![0xFF_u8; 0x1000]), None);
    }

    #[test]
    fn frames_a_second_from_two_reads() {
        assert_eq!(fps((1000, 10.0), (1450, 11.0)), Some(450.0));
        assert_eq!(fps((1000, 10.0), (1042, 11.0)), Some(42.0));
        assert_eq!(fps((1000, 10.0), (1000, 11.0)), None, "no new frame: the game is frozen or loading");
        assert_eq!(fps((1000, 10.0), (10, 11.0)), None, "the count restarted");
        assert_eq!(fps((1000, 10.0), (2000, 10.0)), None);
        // a loading screen's frame is a stall, not a worst frame
        let f = frames(&ring(99, 3.0)).unwrap();
        assert_eq!(newest_and_worst(&f).1, None);
    }

    fn status(state: i32, ping: i32, q: f32, out_pps: f32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(state.to_le_bytes());
        b.extend(ping.to_le_bytes());
        for v in [q, q, out_pps, 6297.0, 64.0, 55_319.0] {
            b.extend(v.to_le_bytes());
        }
        b
    }

    #[test]
    fn the_connection_status_by_its_shape() {
        // as read live in a bot match on 3 Dec 2026
        assert_eq!(status_ping(&status(3, 13, 1.0, 32.0), 0), Some(13));
        assert_eq!(status_ping(&status(4, 38, -1.0, 64.0), 0), Some(38));
        assert_eq!(status_ping(&status(2, 13, 1.0, 32.0), 0), None, "still connecting");
        assert_eq!(status_ping(&status(3, 0, 1.0, 32.0), 0), None);
        assert_eq!(status_ping(&status(3, 13, 1.5, 32.0), 0), None);
        assert_eq!(status_ping(&status(3, 13, 0.62, 32.0), 0), Some(13), "a poor link still reads");
        assert_eq!(status_ping(&status(3, 13, 1.0, 0.0), 0), None);
        assert_eq!(status_ping(&status(3, 13, 1.0, 32.0)[..31], 0), None, "cut short");
    }

    /// A lookalike as read on 24 Dec 2026 (`0x532f17a12c0`): state 3, a ping
    /// of 1, whole numbers where the qualities go, packets and bytes a few a
    /// second.
    fn stale(local: f32, remote: f32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(3_i32.to_le_bytes());
        b.extend(1_i32.to_le_bytes());
        for v in [local, remote, 7.0, 24.0, 18.0, 26.0] {
            b.extend(v.to_le_bytes());
        }
        b
    }

    #[test]
    fn lookalikes_with_whole_numbers_for_qualities_are_not_the_status() {
        // 1, 2 and 1331 read as floats: 1.4e-45, 2.8e-45, 1.9e-42
        let (one, two, most) = (f32::from_bits(1), f32::from_bits(2), f32::from_bits(1331));
        assert_eq!(status_ping(&stale(one, two), 0), None);
        assert_eq!(status_ping(&stale(most, most), 0), None);
        assert_eq!(status_ping(&stale(two, 0.7), 0), None, "one real-looking quality is not enough");
        assert_eq!(status_ping(&stale(0.0, 0.0), 0), None);
        assert_eq!(status_ping(&stale(1.0, two), 0), None);
        // the live record beside them, as read the same minute
        let mut live = Vec::new();
        live.extend(3_i32.to_le_bytes());
        live.extend(14_i32.to_le_bytes());
        for v in [1.0_f32, 1.0, 64.0, 13_424.0, 102.0, 88_142.0] {
            live.extend(v.to_le_bytes());
        }
        assert_eq!(status_ping(&live, 0), Some(14));
        let mut heap = vec![0_u8; 4096];
        for i in 0..40 {
            heap[i * 0x40..i * 0x40 + STATUS_BYTES].copy_from_slice(&stale(f32::from_bits(i as u32 % 4 + 1), one));
        }
        heap[0xA00..0xA20].copy_from_slice(&live);
        assert_eq!(find_status(&heap, 0x5_0000), vec![0xA00]);
    }

    fn record(ping: i32, out_bytes: f32) -> [u8; STATUS_BYTES] {
        let mut b = [0_u8; STATUS_BYTES];
        b[..4].copy_from_slice(&3_i32.to_le_bytes());
        b[4..8].copy_from_slice(&ping.to_le_bytes());
        for (i, v) in [1.0_f32, 1.0, 64.0, out_bytes, 102.0, 88_142.0].into_iter().enumerate() {
            b[8 + i * 4..12 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn the_watch_trusts_the_record_that_changes() {
        // three still copies of the shape and the live record at 0x30, whose
        // bytes a second move every read
        let mut w = StatusWatch::new(&[0x10, 0x20, 0x30, 0x40]);
        let first = |at: usize| Some(if at == 0x30 { record(14, 13_000.0) } else { record(37, 9_000.0) });
        assert_eq!(w.step(first), None, "one read cannot tell a live record from a still one");
        let next = |at: usize| Some(if at == 0x30 { record(15, 13_001.0) } else { record(37, 9_000.0) });
        assert_eq!(w.step(next), Some(15));
        assert_eq!(w.live_at(), Some(0x30));
        // the still copies go after STILL_READS reads; the live one stays even
        // in a second when nothing moved
        for _ in 0..STILL_READS {
            w.step(|at| Some(if at == 0x30 { record(15, 13_001.0) } else { record(37, 9_000.0) }));
        }
        assert_eq!(w.seen.len(), 1);
        assert_eq!(w.step(|_| Some(record(16, 13_050.0))), Some(16));
        // the record losing the shape (the match over) or failing to read: gone
        assert_eq!(w.step(|_| Some([0_u8; STATUS_BYTES])), None);
        assert!(w.is_empty());
        let mut w = StatusWatch::new(&[0x30]);
        assert_eq!(w.step(|_| None), None);
        assert!(w.is_empty());
    }

    #[test]
    fn a_watch_of_only_still_records_empties() {
        let mut w = StatusWatch::new(&[0x10, 0x20]);
        for _ in 0..=STILL_READS {
            assert_eq!(w.step(|_| Some(record(2, 12.0))), None);
        }
        assert!(w.is_empty());
    }

    #[test]
    fn the_status_is_found_at_aligned_addresses_only() {
        let mut heap = vec![0_u8; 4096];
        heap[0x40] = 3; // a lone 3 is not a status
        heap[0x200..0x220].copy_from_slice(&status(3, 37, 1.0, 64.0));
        heap[0x301..0x321].copy_from_slice(&status(3, 37, 1.0, 64.0));
        assert_eq!(find_status(&heap, 0x1000), vec![0x200]);
        // the buffer itself starting off alignment: the same status, one byte nearer its start
        assert_eq!(find_status(&heap[1..], 0x1001), vec![0x1FF]);
    }

    #[test]
    fn a_reading_without_ping_says_nothing_about_it() {
        let p = Perf { fps: 450.0, worst_ms: 4.5, ping_ms: None };
        assert_eq!(serde_json::to_string(&p).unwrap(), r#"{"fps":450.0,"worst_ms":4.5}"#);
        let p = Perf { ping_ms: Some(13), ..p };
        assert_eq!(serde_json::from_str::<Perf>(&serde_json::to_string(&p).unwrap()).unwrap(), p);
    }
}
