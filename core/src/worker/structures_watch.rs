//! The objectives thread (see [`crate::structures`]): which of each team's
//! objectives stand and when each fell, what the Unstable Rift did and the
//! buffs our team's heroes picked up, read once a second during a match once
//! the app asks for it.
//!
//! The minimap's panel, the two teams' objects and the heroes are found by
//! one look through the game's memory at the start of a match, a slice at a
//! time. After that a read is a few hundred bytes a hero. Once the app has
//! asked in a match the reading runs for the rest of it, more slowly while
//! nothing shows it, so a fall is stamped with the clock it happened at.
//!
//! The match clock is read here, from the rules object the players' thread
//! found and the game time it last read ([`super::Playing`]): the buffs and
//! the rift are dated in game time, and the timers' own clock is not kept
//! in every kind of match.

use super::damage_watch::{Scan, image, slice_bytes, u64_of};
use super::{Playing, Shared, below_normal_priority, lock, speed};
use crate::damage::class_table_of;
use crate::game_process::game_pid;
use crate::process::{GameProcess, Region};
use crate::rules;
use crate::structures::{
    self, BUFF_CLASSES, BuffKind, HERO_CLASS, HERO_MODIFIERS_AT, HERO_PLAYER_AT, Held, MAP_CLASS, MASKS_AT, MASKS_BYTES, MODIFIER_BYTES,
    MODIFIERS_AT, MODIFIERS_BYTES, Structures, TEAM_CLASS, TEAM_COUNTS_AT, TEAM_COUNTS_BYTES, TEAM_NUMBER_AT, Tally, TeamCounts,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::info;

/// Called with both teams' objectives and the match's falls, rifts and
/// buffs, each time one changes.
pub type OnStructures = Arc<dyn Fn(Structures) + Send + Sync + 'static>;

const EVERY: Duration = Duration::from_secs(1);
/// Between reads while the app does not show the objectives.
const EVERY_UNSEEN: Duration = Duration::from_secs(3);
/// Between reads while a look through the game's memory is under way.
const EVERY_LOOKING: Duration = Duration::from_millis(500);
const CHUNK: usize = 4 << 20;
const CLASS_RETRY: Duration = Duration::from_secs(60);
/// After a look finds no panel the next waits this long, doubling each time
/// up to `SCAN_GAP_MOST`. A match starting looks at once.
const SCAN_GAP_FIRST: Duration = Duration::from_secs(20);
const SCAN_GAP_MOST: Duration = Duration::from_secs(300);
/// A look that found the panel but not both teams' objects and our own hero
/// is made again after this long, `LOOKS` times a match at most: the masks
/// read without them, only the check of which is whose, the counts and the
/// buffs wait. A match is running before its heroes are made.
const LOOK_AGAIN: Duration = Duration::from_secs(120);
const LOOKS: u32 = 4;
/// Reads in a row that are not the panel's masks before it is looked for again.
const MOST_MISSES: u32 = 10;
/// A hero's player index that is no player's (the handle is unset).
const NO_PLAYER: u16 = 0x7FFF;

fn masks_of(process: &GameProcess, panel: usize) -> Option<[u16; 2]> {
    let mut buf = [0_u8; MASKS_BYTES];
    (process.read(panel + MASKS_AT, &mut buf) == MASKS_BYTES).then(|| structures::masks(&buf)).flatten()
}

fn team_number(process: &GameProcess, at: usize) -> Option<u8> {
    let mut number = [0_u8; 1];
    (process.read(at + TEAM_NUMBER_AT, &mut number) == 1).then_some(number[0])
}

/// A team object's number and counts, when it is a playing team's.
fn team_of(process: &GameProcess, at: usize) -> Option<(u8, TeamCounts)> {
    let number = team_number(process, at)?;
    let mut counts = [0_u8; TEAM_COUNTS_BYTES];
    if process.read(at + TEAM_COUNTS_AT, &mut counts) != TEAM_COUNTS_BYTES {
        return None;
    }
    matches!(number, 2 | 3).then(|| structures::team_counts(&counts)).flatten().map(|c| (number, c))
}

/// The classes' tables in client.dll: the panel's and the team's, then the
/// hero's and the buffs', which the objectives read without.
#[derive(Debug, Clone)]
struct Tables {
    panel: usize,
    team: usize,
    hero: Option<usize>,
    buffs: Vec<(u64, BuffKind)>,
}

impl Tables {
    /// In the order a look's finds are numbered.
    fn looked_for(&self) -> Vec<usize> {
        [Some(self.panel), Some(self.team), self.hero].into_iter().flatten().collect()
    }
}

/// The match clock, from the rules and the game time now.
#[derive(Debug, Clone, Copy)]
struct Dated {
    now: f32,
    game_start: f32,
    clock: Option<rules::Clock>,
    rift: rules::Rift,
}

impl Dated {
    fn read(process: &GameProcess, playing: Playing) -> Option<Self> {
        let mut obj = [0_u8; rules::READ_BYTES];
        if process.read(playing.rules, &mut obj) != obj.len() {
            return None;
        }
        let r = rules::parse(&obj)?;
        let mut tail = [0_u8; rules::CLOCK_BYTES];
        let clock = (process.read(playing.rules + rules::CLOCK_AT, &mut tail) == tail.len()).then(|| rules::parse_clock(&tail)).flatten();
        let now = playing.game_time.0 + playing.game_time.1.elapsed().as_secs_f32();
        Some(Self { now, game_start: r.game_start, clock, rift: r.rift })
    }

    fn clock(&self) -> f32 {
        rules::match_clock(self.now, self.game_start, self.clock).0
    }

    fn clock_at(&self, t: f32) -> f32 {
        rules::match_clock_at(t, self.game_start, self.clock)
    }
}

/// What the app has of the structures: the match, the sides, how many falls,
/// falls with a time, rifts and buffs, and the second the open rift ends.
type SentKey = (u32, [structures::Side; 2], [usize; 4], Option<i32>);

struct Watch {
    pid: u32,
    process: GameProcess,
    client: Option<Region>,
    tables: Option<Tables>,
    tables_looked: Option<Instant>,
    panel: Option<usize>,
    /// Team 2's object, then team 3's.
    teams: [Option<usize>; 2],
    /// Every hero a look found, with its player's entity index once read:
    /// a hero keeps it for the match, though the game unsets it at times.
    heroes: Vec<(usize, Option<u16>)>,
    /// Whether our own hero's modifiers read at the last read.
    ours_read: bool,
    looks: u32,
    scan: Option<Scan>,
    next_scan: Option<Instant>,
    scan_gap: Duration,
    match_running: bool,
    misses: u32,
    tally: Tally,
    /// What the app has, to send only what differs: the match, the sides,
    /// the falls and how many of them have a time, the rifts and the buffs.
    sent: Option<SentKey>,
    began: Instant,
    /// Whether the app has asked in this match: the reading starts then.
    asked: bool,
}

impl Watch {
    fn open(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            process: GameProcess::open(pid)?,
            client: None,
            tables: None,
            tables_looked: None,
            panel: None,
            teams: [None; 2],
            heroes: Vec::new(),
            ours_read: false,
            looks: 0,
            scan: None,
            next_scan: None,
            scan_gap: SCAN_GAP_FIRST,
            match_running: false,
            misses: 0,
            tally: Tally::default(),
            sent: None,
            began: Instant::now(),
            asked: false,
        })
    }

    fn tables(&mut self) -> Option<Tables> {
        if self.tables.is_none() && self.tables_looked.is_none_or(|at| at.elapsed() >= CLASS_RETRY) {
            self.tables_looked = Some(Instant::now());
            self.client = self.process.module("client.dll");
            self.tables = self.client.and_then(|module| {
                let image = image(&self.process, module);
                let buffs: Vec<(u64, BuffKind)> = BUFF_CLASSES
                    .iter()
                    .filter_map(|&(class, kind)| Some((class_table_of(&image, module.base, class)? as u64, kind)))
                    .collect();
                Some(Tables {
                    panel: class_table_of(&image, module.base, MAP_CLASS)?,
                    team: class_table_of(&image, module.base, TEAM_CLASS)?,
                    hero: class_table_of(&image, module.base, HERO_CLASS),
                    buffs,
                })
            });
            match &self.tables {
                Some(t) => info!(
                    "Objectives: the minimap panel's and the team's classes found in client.dll, the hero's {}, {} of {} buffs'",
                    if t.hero.is_some() { "too" } else { "not" },
                    t.buffs.len(),
                    BUFF_CLASSES.len()
                ),
                None => info!("Objectives: the classes are not in client.dll yet, looking again in {} s", CLASS_RETRY.as_secs()),
            }
        }
        self.tables.clone()
    }

    /// Takes the panel, the teams' objects and the heroes from what a look found.
    fn adopt(&mut self, found: &[(usize, usize)]) {
        let process = &self.process;
        let panels: Vec<usize> = found.iter().filter(|(which, at)| *which == 0 && masks_of(process, *at).is_some()).map(|(_, at)| *at).collect();
        let panel = self.panel.filter(|p| panels.contains(p)).or_else(|| panels.first().copied());
        let masks = panel.and_then(|at| masks_of(process, at));
        let mut teams: [Option<usize>; 2] = [None; 2];
        let mut seen = 0_usize;
        for &(_, at) in found.iter().filter(|(which, _)| *which == 1) {
            let Some((number, counts)) = team_of(process, at) else { continue };
            seen += 1;
            let slot = &mut teams[usize::from(number - 2)];
            // an object left from another match holds that match's counts: one that fits a mask wins
            let fits = masks.is_none_or(|m| m.iter().any(|&mask| structures::fits(mask, counts.max - counts.alive)));
            if slot.is_none() || fits {
                *slot = Some(at);
            }
        }
        let heroes: Vec<usize> = found.iter().filter(|(which, _)| *which == 2).map(|(_, at)| *at).collect();
        info!(
            "Objectives: a look found {} minimap panels ({} with masks), {} playing teams' objects and {} heroes; panel {}, teams {} and {}",
            found.iter().filter(|(which, _)| *which == 0).count(),
            panels.len(),
            seen,
            heroes.len(),
            if panel.is_some() { "taken" } else { "none" },
            if teams[0].is_some() { "2" } else { "no 2" },
            if teams[1].is_some() { "3" } else { "no 3" },
        );
        self.misses = 0;
        if let Some(panel) = panel {
            self.panel = Some(panel);
            self.scan_gap = SCAN_GAP_FIRST;
        } else {
            self.next_scan = Some(Instant::now() + self.scan_gap);
            self.scan_gap = (self.scan_gap * 2).min(SCAN_GAP_MOST);
            return;
        }
        for (slot, new) in self.teams.iter_mut().zip(teams) {
            if new.is_some() {
                *slot = new;
            }
        }
        for at in heroes {
            if !self.heroes.iter().any(|(known, _)| *known == at) {
                self.heroes.push((at, None));
            }
        }
        self.looks += 1;
        // whether our hero is among them shows at the next read: wait for it
        self.next_scan = (self.looks < LOOKS).then(|| Instant::now() + LOOK_AGAIN);
    }

    /// Whether a look through the game's memory is wanted now.
    fn looking(&self, wanted: bool, heroes_wanted: bool) -> bool {
        if !wanted {
            return self.scan.is_some();
        }
        let due = self.next_scan.is_none_or(|at| Instant::now() >= at);
        match self.panel {
            None => due,
            Some(_) => (self.teams.iter().any(Option::is_none) || (heroes_wanted && !self.ours_read)) && self.looks < LOOKS && due,
        }
    }

    /// Our team's heroes' buffs: the players whose modifiers read, and the
    /// buffs on them.
    fn buffs(&mut self, tables: &Tables, playing: Playing) -> (Vec<u16>, Vec<Held>) {
        let (mut read, mut held) = (Vec::new(), Vec::new());
        let Some(hero_table) = tables.hero else { return (read, held) };
        let process = &self.process;
        // a hero that is no longer one was another match's
        self.heroes.retain(|(at, _)| u64_of(process, *at) == Some(hero_table as u64));
        for (at, who) in &mut self.heroes {
            if team_number(process, *at) != Some(playing.team) {
                continue;
            }
            if who.is_none() {
                let mut handle = [0_u8; 4];
                if process.read(*at + HERO_PLAYER_AT, &mut handle) == 4 {
                    *who = u16::try_from(u32::from_le_bytes(handle) & 0x7FFF).ok().filter(|i| *i != 0 && *i != NO_PLAYER);
                }
            }
            let Some(who) = *who else { continue };
            let Some(owner) = u64_of(process, *at + HERO_MODIFIERS_AT).and_then(|p| usize::try_from(p).ok()).filter(|p| *p >= 0x10000) else { continue };
            let mut head = [0_u8; MODIFIERS_BYTES];
            if process.read(owner + MODIFIERS_AT, &mut head) != MODIFIERS_BYTES {
                continue;
            }
            let Some((count, list)) = structures::modifiers(&head) else { continue };
            let mut pointers = vec![0_u8; count * 8];
            if process.read(list, &mut pointers) != pointers.len() {
                continue;
            }
            read.push(who);
            for chunk in pointers.chunks_exact(8) {
                let Ok(modifier) = usize::try_from(u64::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7]])) else {
                    continue;
                };
                let mut raw = [0_u8; MODIFIER_BYTES];
                if modifier < 0x10000 || process.read(modifier, &mut raw) != MODIFIER_BYTES {
                    continue;
                }
                let table = u64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]);
                if let Some(&(_, kind)) = tables.buffs.iter().find(|(t, _)| *t == table) {
                    held.extend(structures::held(who, kind, &raw));
                }
            }
        }
        (read, held)
    }

    /// One read. Returns what to send the app, when anything changed.
    fn read(&mut self, match_running: bool, wanted: bool, playing: Option<Playing>, buf: &mut [u8]) -> Option<Structures> {
        if match_running != self.match_running {
            // a match's teams and heroes are made for it, and its falls are its own
            self.match_running = match_running;
            self.scan = None;
            self.next_scan = None;
            self.scan_gap = SCAN_GAP_FIRST;
            self.teams = [None; 2];
            self.heroes.clear();
            self.ours_read = false;
            self.looks = 0;
            self.misses = 0;
            if match_running {
                self.tally.restart();
                self.sent = None;
            }
        }
        if !match_running {
            return None;
        }
        if !wanted {
            self.sent = None;
        }
        let tables = self.tables()?;
        if self.looking(wanted, tables.hero.is_some() && playing.is_some_and(|p| p.us.is_some())) {
            let scan = self.scan.get_or_insert_with(|| Scan::begin(&self.process));
            if scan.step(&self.process, &tables.looked_for(), slice_bytes(speed()), buf) {
                let found = std::mem::take(&mut scan.found);
                self.scan = None;
                self.adopt(&found);
            }
        }
        let panel = self.panel?;
        if u64_of(&self.process, panel) != Some(tables.panel as u64) {
            info!("Objectives: the minimap panel is gone; looking for it again");
            self.panel = None;
            self.next_scan = None;
            return None;
        }
        let Some(masks) = masks_of(&self.process, panel) else {
            self.misses += 1;
            if self.misses >= MOST_MISSES {
                info!("Objectives: the minimap panel's masks stopped reading as masks; looking for it again");
                self.panel = None;
                self.next_scan = None;
                self.misses = 0;
            }
            return None;
        };
        self.misses = 0;
        let mut counts: [Option<TeamCounts>; 2] = [None; 2];
        for (i, slot) in self.teams.iter_mut().enumerate() {
            let Some(at) = *slot else { continue };
            let own = (u64_of(&self.process, at) == Some(tables.team as u64)).then(|| team_of(&self.process, at)).flatten();
            match own {
                Some((number, c)) if usize::from(number - 2) == i => counts[i] = Some(c),
                _ => *slot = None,
            }
        }
        let lost = match counts {
            [Some(a), Some(b)] => Some([a.max - a.alive, b.max - b.alive]),
            _ => None,
        };
        let dated = playing.and_then(|p| Dated::read(&self.process, p));
        let clock = dated.map(|d| d.clock());
        let was = self.tally.teams();
        self.tally.read(masks, clock, lost, self.began.elapsed().as_secs_f32());
        if self.tally.teams() != was {
            info!("Objectives: the panel's first mask is team 3's by the teams' own counts");
        }
        if let (Some(d), Some(p)) = (dated, playing) {
            if self.tally.rift(d.rift, d.now, |t| d.clock_at(t)) {
                info!("Objectives: the rift reads {:?} at match clock {:.1}", d.rift, d.clock());
            }
            let (read, held) = self.buffs(&tables, p);
            let ours = p.us.is_some_and(|us| read.contains(&us));
            if ours != self.ours_read {
                self.ours_read = ours;
                info!(
                    "Objectives: our hero's buffs {} ({} heroes known, {} of our team's read)",
                    if ours { "read" } else { "stopped reading" },
                    self.heroes.len(),
                    read.len()
                );
            }
            if self.tally.buffs(&read, &held, d.now, |t| d.clock_at(t)) {
                info!("Objectives: buffs held (player, kind, began) {:?}", held.iter().map(|h| (h.who, h.kind, h.began)).collect::<Vec<_>>());
            }
        }
        if !wanted {
            return None;
        }
        let message = self.tally.message(clock, counts, playing.and_then(|p| p.us))?;
        let stamped = message.falls.iter().filter(|f| f.clock.is_some()).count();
        let key = (
            message.run,
            message.sides,
            [message.falls.len(), stamped, message.rifts.len(), message.buffs.len()],
            message.rift_ends.map(|e| e.round() as i32),
        );
        if self.sent == Some(key) {
            return None;
        }
        self.sent = Some(key);
        Some(message)
    }
}

pub(super) fn run(shared: &Shared, exe: &str, on_structures: &OnStructures) {
    below_normal_priority();
    let mut watch: Option<Watch> = None;
    let mut buf = vec![0_u8; CHUNK];
    loop {
        let control = *lock(&shared.control);
        if control.stop {
            return;
        }
        let allowed = control.enabled && control.allowed;
        let wanted = allowed && shared.want_structures.load(Ordering::Relaxed);
        // A spectated match stands in for one played: the followed player's
        // team and object take ours (spectate_watch). It comes first: the
        // spectating thread reads the world the game has loaded, and sends
        // nothing while we hold a seat in it.
        let watched = *lock(&shared.watched);
        let match_running = lock(&shared.view).match_running || watched.is_some();
        let playing = watched.or(*lock(&shared.playing));
        let reading = wanted || (allowed && match_running && watch.as_ref().is_some_and(|w| w.asked));
        let pid = if reading { game_pid(exe) } else { None };
        match pid {
            None => watch = None,
            Some(pid) if watch.as_ref().is_none_or(|w| w.pid != pid) => watch = Watch::open(pid),
            Some(_) => {}
        }
        let mut looking = false;
        if let Some(w) = watch.as_mut() {
            if !match_running {
                w.asked = false;
            }
            w.asked |= wanted && match_running;
            if let Some(message) = w.read(match_running, wanted, playing, &mut buf) {
                on_structures(message);
            }
            looking = w.scan.is_some();
        }
        shared.wait(if looking {
            EVERY_LOOKING
        } else if wanted {
            EVERY
        } else {
            EVERY_UNSEEN
        });
    }
}
