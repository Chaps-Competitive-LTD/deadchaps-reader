//! The frame rate and ping thread (see [`crate::perf`]): one reading a second
//! while the app asks for them, nothing at all otherwise. Kept apart from the
//! main loop, whose turns take seconds, so the readings keep their pace.

use super::{Background, Shared, below_normal_priority, lock, speed};
use crate::game_process::game_pid;
use crate::perf::{self, Perf, RING_BYTES, STATUS_BYTES};
use crate::process::{GameProcess, Region};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::info;

/// Called with each reading.
pub type OnPerf = Arc<dyn Fn(Perf) + Send + Sync + 'static>;

const EVERY: Duration = Duration::from_secs(1);
const CHUNK: usize = 4 << 20;
/// How long to wait before looking for the frame ring again when a look
/// found none (the game still starting, or a patch changed its shape).
const RING_RETRY: Duration = Duration::from_secs(60);
/// Reads in a row that are not the ring before it is looked for again.
const RING_MISSES: u32 = 5;
/// After a look through the match's memory finds no connection status, the
/// next look waits this long, doubling each time up to `SCAN_GAP_MOST`: the
/// record can turn up late, but a match that never has one (a local server)
/// must not be read end to end every minute.
const SCAN_GAP_FIRST: Duration = Duration::from_secs(30);
const SCAN_GAP_MOST: Duration = Duration::from_secs(600);
/// More than this many status-shaped records means the shape is not telling
/// them apart: none is watched. Fewer are read each second until the one
/// that changes shows itself ([`perf::StatusWatch`]); on 24 Dec 2026 a look
/// in one match found 342 before the quality floor, and in the next 1 after it.
const MOST_STATUSES: usize = 64;

/// Bytes of the match's memory looked through each second while finding the
/// connection status: the whole of a 10 GB match in about 40 s at the
/// default speed.
fn slice_bytes(speed: crate::protocol::Speed) -> usize {
    use crate::protocol::Speed;
    match speed {
        Speed::Fast => 1 << 30,
        Speed::Balanced => 256 << 20,
        Speed::Slow => 64 << 20,
    }
}

/// A look through the match's memory for the connection status, a slice a
/// second.
struct Scan {
    regions: Vec<Region>,
    region: usize,
    offset: usize,
    found: Vec<usize>,
}

impl Scan {
    fn begin(process: &GameProcess) -> Self {
        let all = process.private_regions();
        let regions = process.resident(&all).unwrap_or(all);
        Self { regions, region: 0, offset: 0, found: Vec::new() }
    }

    /// Reads up to `budget` bytes on from where the last slice stopped.
    /// Returns true once every region has been read.
    fn step(&mut self, process: &GameProcess, budget: usize, buf: &mut [u8]) -> bool {
        let _background = Background::begin();
        let mut spent = 0_usize;
        while spent < budget {
            let Some(region) = self.regions.get(self.region).copied() else { return true };
            let want = buf.len().min(region.size - self.offset);
            let addr = region.base + self.offset;
            let got = process.read(addr, &mut buf[..want]);
            for at in perf::find_status(&buf[..got], addr) {
                if !self.found.contains(&(addr + at)) {
                    self.found.push(addr + at);
                }
            }
            spent += want;
            if self.offset + want >= region.size {
                self.region += 1;
                self.offset = 0;
            } else {
                // overlap by a record, so one split across two reads is whole in the next
                self.offset += want - STATUS_BYTES;
            }
        }
        self.region >= self.regions.len()
    }
}

/// Where engine2's frame ring is, by its shape.
fn find_ring(process: &GameProcess) -> Option<usize> {
    let module = process.module("engine2.dll")?;
    let mut buf = vec![0_u8; CHUNK];
    let mut offset = 0_usize;
    while offset < module.size {
        let want = CHUNK.min(module.size - offset);
        let got = process.read(module.base + offset, &mut buf[..want]);
        if let Some(at) = perf::find_ring(&buf[..got]) {
            return Some(module.base + offset + at);
        }
        if offset + want >= module.size {
            break;
        }
        offset += want - RING_BYTES;
    }
    None
}

/// What the thread holds about the open game; dropped with it.
struct Watch {
    pid: u32,
    process: GameProcess,
    ring: Option<usize>,
    ring_looked: Option<Instant>,
    ring_misses: u32,
    last: Option<(u32, f64)>,
    statuses: perf::StatusWatch,
    told_live: bool,
    scan: Option<Scan>,
    next_scan: Option<Instant>,
    scan_gap: Duration,
    match_running: bool,
}

impl Watch {
    fn open(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            process: GameProcess::open(pid)?,
            ring: None,
            ring_looked: None,
            ring_misses: 0,
            last: None,
            statuses: perf::StatusWatch::default(),
            told_live: false,
            scan: None,
            next_scan: None,
            scan_gap: SCAN_GAP_FIRST,
            match_running: false,
        })
    }

    /// The frame rate since the last call and the worst recent frame.
    fn frames(&mut self) -> Option<(f32, f32)> {
        if self.ring.is_none() && self.ring_looked.is_none_or(|at| at.elapsed() >= RING_RETRY) {
            self.ring_looked = Some(Instant::now());
            self.ring = find_ring(&self.process);
            match self.ring {
                Some(at) => info!("Frame rate: engine2's frame ring found at {at:#x}"),
                None => info!("Frame rate: no frame ring in engine2 yet, looking again in {} s", RING_RETRY.as_secs()),
            }
        }
        let at = self.ring?;
        let mut buf = [0_u8; RING_BYTES];
        let ring = (self.process.read(at, &mut buf) == RING_BYTES).then(|| perf::frames(&buf)).flatten();
        let Some(ring) = ring else {
            self.ring_misses += 1;
            if self.ring_misses >= RING_MISSES {
                info!("Frame rate: the frame ring stopped reading as one; looking for it again");
                self.ring = None;
                self.ring_looked = None;
                self.ring_misses = 0;
                self.last = None;
            }
            return None;
        };
        self.ring_misses = 0;
        let (newest, worst) = perf::newest_and_worst(&ring);
        let before = self.last.replace(newest);
        Some((perf::fps(before?, newest)?, worst?))
    }

    /// The ping, while a match runs, with a slice of the look for the
    /// connection status when it is not known.
    fn ping(&mut self, match_running: bool, buf: &mut [u8]) -> Option<u32> {
        if match_running != self.match_running {
            // a new match has a new connection; outside one there is none
            self.match_running = match_running;
            self.statuses = perf::StatusWatch::default();
            self.told_live = false;
            self.scan = None;
            self.next_scan = None;
            self.scan_gap = SCAN_GAP_FIRST;
        }
        if !match_running {
            return None;
        }
        let process = &self.process;
        if !self.statuses.is_empty() {
            let ping = self.statuses.step(|at| {
                let mut record = [0_u8; STATUS_BYTES];
                (process.read(at, &mut record) == STATUS_BYTES).then_some(record)
            });
            if ping.is_some() {
                if !self.told_live {
                    self.told_live = true;
                    info!("Ping: the live connection status is at {:#x}", self.statuses.live_at().unwrap_or(0));
                }
                return ping;
            }
            if !self.statuses.is_empty() {
                return None;
            }
            if self.told_live {
                // the live record went (a reconnect): look again straight away
                info!("Ping: the connection status stopped reading as one; looking for it again");
                self.told_live = false;
                self.scan_gap = SCAN_GAP_FIRST;
            } else {
                info!("Ping: none of the records changed, looking again in {} s", self.scan_gap.as_secs());
                self.next_scan = Some(Instant::now() + self.scan_gap);
                self.scan_gap = (self.scan_gap * 2).min(SCAN_GAP_MOST);
            }
            return None;
        }
        if self.next_scan.is_some_and(|at| Instant::now() < at) {
            return None;
        }
        let scan = self.scan.get_or_insert_with(|| Scan::begin(process));
        if !scan.step(process, slice_bytes(speed()), buf) {
            return None;
        }
        let found = std::mem::take(&mut scan.found);
        self.scan = None;
        if !found.is_empty() && found.len() <= MOST_STATUSES {
            info!("Ping: {} records with the connection status's shape, watching for the one that changes", found.len());
            self.statuses = perf::StatusWatch::new(&found);
            self.scan_gap = SCAN_GAP_FIRST;
        } else {
            info!(
                "Ping: {} connection statuses found, looking again in {} s",
                found.len(),
                self.scan_gap.as_secs()
            );
            self.next_scan = Some(Instant::now() + self.scan_gap);
            self.scan_gap = (self.scan_gap * 2).min(SCAN_GAP_MOST);
        }
        None
    }
}

pub(super) fn run(shared: &Shared, exe: &str, on_perf: &OnPerf) {
    below_normal_priority();
    let mut watch: Option<Watch> = None;
    let mut buf = vec![0_u8; CHUNK];
    loop {
        let control = *lock(&shared.control);
        if control.stop {
            return;
        }
        let wanted = control.enabled && control.allowed && shared.want_perf.load(Ordering::Relaxed);
        let pid = if wanted { game_pid(exe) } else { None };
        match pid {
            None => watch = None,
            Some(pid) if watch.as_ref().is_none_or(|w| w.pid != pid) => watch = Watch::open(pid),
            Some(_) => {}
        }
        if let Some(w) = watch.as_mut() {
            let reading = w.frames();
            let match_running = lock(&shared.view).match_running;
            let ping_ms = w.ping(match_running, &mut buf);
            if let Some((fps, worst_ms)) = reading {
                on_perf(Perf { fps, worst_ms, ping_ms });
            }
        }
        shared.wait(EVERY);
    }
}
