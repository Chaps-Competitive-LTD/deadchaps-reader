//! The damage thread (see [`crate::damage`]): the game's own record of each
//! hit we deal and take, read twice a second once the app asks for it.
//!
//! The panel that holds the record is found by one look through the game's
//! memory, a slice at a time. After that a read is a few kilobytes. Once
//! found in a game it is read for the rest of that game whether or not the
//! app still shows it, more slowly, because the game drops its old lists and
//! a total with a hole in it is worse than none.

use super::{Background, Shared, below_normal_priority, lock, speed};
use crate::damage::{self, CLOCK_AT, Damage, Ledger, MAP_AT, MAP_BYTES, MOST_SENT, NODE, RECORD};
use crate::game_process::game_pid;
use crate::process::{GameProcess, Region};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::info;

/// Called with the totals and the new hits, each time there are new hits.
pub type OnDamage = Arc<dyn Fn(Damage) + Send + Sync + 'static>;

const EVERY: Duration = Duration::from_millis(500);
/// Between reads while the app does not show the damage.
const EVERY_UNSEEN: Duration = Duration::from_secs(2);
const CHUNK: usize = 4 << 20;
const PAGE: usize = 4096;
/// How long to wait before looking in client.dll for the panel's class again
/// when a look found none (the game still starting).
const CLASS_RETRY: Duration = Duration::from_secs(60);
/// After a look through the game's memory finds no panel, the next look
/// waits this long, doubling each time up to `SCAN_GAP_MOST`. A match
/// starting or ending looks at once: the game builds its panels again.
const SCAN_GAP_FIRST: Duration = Duration::from_secs(20);
const SCAN_GAP_MOST: Duration = Duration::from_secs(300);
/// The panel's clock runs while the panel is the game's; one that has stood
/// still this long is a panel the game has let go of (or a paused match),
/// so the panel is looked for again.
const CLOCK_STILL: Duration = Duration::from_secs(15);
/// Reads in a row that are not the panel's map before it is looked for again.
const MOST_MISSES: u32 = 10;

/// Bytes of the game's memory looked through each read while finding the
/// panel: the whole of a 10 GB match in about 40 s at the default speed.
pub(super) fn slice_bytes(speed: crate::protocol::Speed) -> usize {
    use crate::protocol::Speed;
    match speed {
        Speed::Fast => 512 << 20,
        Speed::Balanced => 128 << 20,
        Speed::Slow => 32 << 20,
    }
}

/// A look through the game's memory for objects of one class or several:
/// each object starts with its class's table.
pub(super) struct Scan {
    regions: Vec<Region>,
    region: usize,
    offset: usize,
    /// Which of the tables asked for, and where the object is.
    pub(super) found: Vec<(usize, usize)>,
}

impl Scan {
    pub(super) fn begin(process: &GameProcess) -> Self {
        let all = process.private_regions();
        let regions = process.resident(&all).unwrap_or(all);
        Self { regions, region: 0, offset: 0, found: Vec::new() }
    }

    /// Reads up to `budget` bytes on from where the last slice stopped.
    /// Returns true once every region has been read.
    pub(super) fn step(&mut self, process: &GameProcess, tables: &[usize], budget: usize, buf: &mut [u8]) -> bool {
        let _background = Background::begin();
        let mut spent = 0_usize;
        while spent < budget {
            let Some(region) = self.regions.get(self.region).copied() else { return true };
            let want = buf.len().min(region.size - self.offset);
            let addr = region.base + self.offset;
            let got = process.read(addr, &mut buf[..want]);
            for (which, &table) in tables.iter().enumerate() {
                for at in damage::find_panels(&buf[..got], addr, table) {
                    if !self.found.contains(&(which, at)) {
                        self.found.push((which, at));
                    }
                }
            }
            spent += want;
            if self.offset + want >= region.size {
                self.region += 1;
                self.offset = 0;
            } else {
                // overlap by a pointer, so one split across two reads is whole in the next
                self.offset += want - 8;
            }
        }
        self.region >= self.regions.len()
    }
}

/// client.dll as the game holds it, with zeros where a page would not read.
pub(super) fn image(process: &GameProcess, module: Region) -> Vec<u8> {
    let _background = Background::begin();
    let mut out = vec![0_u8; module.size];
    let mut offset = 0_usize;
    while offset < module.size {
        let want = CHUNK.min(module.size - offset);
        if process.read(module.base + offset, &mut out[offset..offset + want]) < want {
            let mut page = offset;
            while page < offset + want {
                let n = PAGE.min(offset + want - page);
                let got = process.read(module.base + page, &mut out[page..page + n]);
                out[page + got..page + n].fill(0);
                page += n;
            }
        }
        offset += want;
    }
    out
}

pub(super) fn u64_of(process: &GameProcess, at: usize) -> Option<u64> {
    let mut buf = [0_u8; 8];
    (process.read(at, &mut buf) == 8).then(|| u64::from_le_bytes(buf))
}

fn clock_of(process: &GameProcess, panel: usize) -> Option<f32> {
    let mut buf = [0_u8; 4];
    (process.read(panel + CLOCK_AT, &mut buf) == 4).then(|| f32::from_le_bytes(buf)).filter(|c| c.is_finite() && *c >= 0.0)
}

fn header_of(process: &GameProcess, panel: usize) -> Option<damage::MapHeader> {
    let mut buf = [0_u8; MAP_BYTES];
    (process.read(panel + MAP_AT, &mut buf) == MAP_BYTES).then(|| damage::map_header(&buf)).flatten()
}

/// What the thread holds about the open game; dropped with it.
struct Watch {
    pid: u32,
    process: GameProcess,
    client: Option<Region>,
    /// The address every panel object starts with.
    table: Option<usize>,
    table_looked: Option<Instant>,
    /// The address every hit record starts with, learnt from the first list.
    record_table: u64,
    panel: Option<usize>,
    /// The panel last read, kept while it is looked for again.
    last_panel: Option<usize>,
    scan: Option<Scan>,
    next_scan: Option<Instant>,
    scan_gap: Duration,
    match_running: bool,
    misses: u32,
    clock: Option<(f32, Instant)>,
    ledger: Ledger,
    /// Whether the app has the totals as they stand.
    sent: bool,
    /// Whether the app has asked in this game: the reading starts then.
    asked: bool,
}

impl Watch {
    fn open(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            process: GameProcess::open(pid)?,
            client: None,
            table: None,
            table_looked: None,
            record_table: 0,
            panel: None,
            last_panel: None,
            scan: None,
            next_scan: None,
            scan_gap: SCAN_GAP_FIRST,
            match_running: false,
            misses: 0,
            clock: None,
            ledger: Ledger::default(),
            sent: false,
            asked: false,
        })
    }

    /// The address panel objects start with, looked up in client.dll once.
    fn table(&mut self) -> Option<usize> {
        if self.table.is_none() && self.table_looked.is_none_or(|at| at.elapsed() >= CLASS_RETRY) {
            self.table_looked = Some(Instant::now());
            self.client = self.process.module("client.dll");
            self.table = self.client.and_then(|module| damage::class_table(&image(&self.process, module), module.base));
            match self.table {
                Some(at) => info!("Damage: the damage panel's class found in client.dll at {at:#x}"),
                None => info!("Damage: no damage panel class in client.dll yet, looking again in {} s", CLASS_RETRY.as_secs()),
            }
        }
        self.table
    }

    /// Starts the record again, and tells the app so with the next read.
    fn restart(&mut self) {
        self.ledger.restart();
        self.sent = false;
    }

    fn look_again(&mut self) {
        self.panel = None;
        self.misses = 0;
        self.clock = None;
    }

    /// Takes the panel the game is using from those a look found: one whose
    /// map reads, and whose clock is running where any is.
    fn adopt(&mut self, found: &[usize]) {
        let process = &self.process;
        let reads: Vec<usize> = found.iter().copied().filter(|&at| header_of(process, at).is_some()).collect();
        let before: Vec<Option<f32>> = reads.iter().map(|&at| clock_of(process, at)).collect();
        std::thread::sleep(Duration::from_millis(300));
        let running = reads.iter().zip(&before).find(|&(&at, was)| was.is_some() && clock_of(process, at) != *was).map(|(&at, _)| at);
        let was = self.panel.or(self.last_panel);
        let chosen = running.or_else(|| was.filter(|p| reads.contains(p))).or_else(|| reads.first().copied());
        match chosen {
            Some(at) => {
                info!(
                    "Damage: the damage panel found ({} of its class in memory, {} with a map, clock {})",
                    found.len(),
                    reads.len(),
                    if running.is_some() { "running" } else { "still" }
                );
                self.scan_gap = if running.is_some() { SCAN_GAP_FIRST } else { (self.scan_gap * 2).min(SCAN_GAP_MOST) };
                self.next_scan = Some(Instant::now() + self.scan_gap);
                if self.last_panel.is_some_and(|last| last != at) {
                    // another panel is another map's: its hits are not this record's
                    self.restart();
                }
                self.panel = Some(at);
                self.last_panel = Some(at);
                self.misses = 0;
                self.clock = None;
            }
            None => {
                info!("Damage: {} damage panels found, none with a map; looking again in {} s", found.len(), self.scan_gap.as_secs());
                self.next_scan = Some(Instant::now() + self.scan_gap);
                self.scan_gap = (self.scan_gap * 2).min(SCAN_GAP_MOST);
            }
        }
    }

    /// One read. Returns what to send the app, when there is anything new.
    fn read(&mut self, match_running: bool, wanted: bool, buf: &mut [u8]) -> Option<Damage> {
        if match_running != self.match_running {
            // the game builds its panels again for a match and after one
            self.match_running = match_running;
            self.scan = None;
            self.next_scan = None;
            self.scan_gap = SCAN_GAP_FIRST;
            self.look_again();
            if match_running {
                // a match's record is the match's alone, whatever was hit before it
                self.restart();
            }
        }
        if !wanted {
            self.sent = false;
        }
        let table = self.table()?;
        let Some(panel) = self.panel else {
            // looking costs a pass over the game's memory: only for an app that shows it
            if !wanted || self.next_scan.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            let scan = self.scan.get_or_insert_with(|| Scan::begin(&self.process));
            if scan.step(&self.process, &[table], slice_bytes(speed()), buf) {
                let found: Vec<usize> = std::mem::take(&mut scan.found).into_iter().map(|(_, at)| at).collect();
                self.scan = None;
                self.adopt(&found);
            }
            return None;
        };
        if u64_of(&self.process, panel) != Some(table as u64) {
            info!("Damage: the damage panel is gone; looking for it again");
            self.next_scan = None;
            self.look_again();
            return None;
        }
        let clock = clock_of(&self.process, panel);
        match (clock, self.clock) {
            (Some(now), Some((was, _))) if now == was => {}
            (Some(now), _) => self.clock = Some((now, Instant::now())),
            (None, _) => {}
        }
        if self.clock.is_some_and(|(_, at)| at.elapsed() >= CLOCK_STILL) && self.next_scan.is_none_or(|at| Instant::now() >= at) {
            // keep reading this one meanwhile: `adopt` keeps it unless another's clock runs
            if wanted {
                let scan = self.scan.get_or_insert_with(|| Scan::begin(&self.process));
                if scan.step(&self.process, &[table], slice_bytes(speed()), buf) {
                    let found: Vec<usize> = std::mem::take(&mut scan.found).into_iter().map(|(_, at)| at).collect();
                    self.scan = None;
                    let was = self.panel;
                    self.adopt(&found);
                    if self.panel != was {
                        return None;
                    }
                }
            }
        }
        let new = self.lists(panel, buf);
        let Some(new) = new else {
            self.misses += 1;
            if self.misses >= MOST_MISSES {
                info!("Damage: the damage panel's record stopped reading as one; looking for it again");
                self.next_scan = None;
                self.look_again();
            }
            return None;
        };
        self.misses = 0;
        if !wanted || (new.is_empty() && self.sent) {
            return None;
        }
        self.sent = true;
        let skip = new.len().saturating_sub(MOST_SENT);
        Some(Damage {
            run: self.ledger.run(),
            clock: clock.unwrap_or(0.0),
            sources: self.ledger.sources().to_vec(),
            hits: new[skip..].to_vec(),
        })
    }

    /// Counts what is new in the panel's lists. None when the map did not
    /// read whole; a list that did not is left for the next read.
    fn lists(&mut self, panel: usize, buf: &mut [u8]) -> Option<Vec<damage::Hit>> {
        let header = header_of(&self.process, panel)?;
        let bytes = header.allocated as usize * NODE;
        if bytes > buf.len() {
            return None;
        }
        if header.held > 0 && self.process.read(header.nodes, &mut buf[..bytes]) != bytes {
            return None;
        }
        let lists = damage::lists(&buf[..if header.held > 0 { bytes } else { 0 }], header)?;
        if self.ledger.clock_went_back(&lists) {
            info!("Damage: the game clock started again; a new record");
            self.restart();
        }
        let mut new = Vec::new();
        let mut record = vec![0_u8; 0];
        for list in &lists {
            if self.ledger.uncounted(*list) == 0 {
                continue;
            }
            record.resize(list.hits as usize * RECORD, 0);
            if self.process.read(list.at, &mut record) != record.len() {
                continue;
            }
            let Some(hits) = damage::hits(&record, list.second, self.record_table) else { continue };
            if self.record_table == 0 {
                // a record's start is an address inside client.dll, as the panel's is
                let table = u64::from_le_bytes(record[..8].try_into().unwrap_or_default()) as usize;
                if !self.client.is_some_and(|m| (m.base..m.base + m.size).contains(&table)) {
                    continue;
                }
                self.record_table = table as u64;
            }
            new.extend(self.ledger.count(*list, &hits));
        }
        self.ledger.keep_only(&lists);
        Some(new)
    }
}

pub(super) fn run(shared: &Shared, exe: &str, on_damage: &OnDamage) {
    below_normal_priority();
    let mut watch: Option<Watch> = None;
    let mut buf = vec![0_u8; CHUNK];
    loop {
        let control = *lock(&shared.control);
        if control.stop {
            return;
        }
        let allowed = control.enabled && control.allowed;
        let wanted = allowed && shared.want_damage.load(Ordering::Relaxed);
        let reading = wanted || (allowed && watch.as_ref().is_some_and(|w| w.asked));
        let pid = if reading { game_pid(exe) } else { None };
        match pid {
            None => watch = None,
            Some(pid) if watch.as_ref().is_none_or(|w| w.pid != pid) => watch = Watch::open(pid),
            Some(_) => {}
        }
        if let Some(w) = watch.as_mut() {
            w.asked |= wanted;
            // a spectated match counts: its panel may hold the followed player's hits
            let match_running = lock(&shared.view).match_running || lock(&shared.watched).is_some();
            if let Some(message) = w.read(match_running, wanted, &mut buf) {
                on_damage(message);
            }
        }
        shared.wait(if wanted { EVERY } else { EVERY_UNSEEN });
    }
}
