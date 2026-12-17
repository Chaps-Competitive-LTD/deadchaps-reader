//! The game's own record of each hit we deal and take, for the Companion's
//! Damage feed and Item impact widgets (14 Dec 2026). Read only while the app
//! asks for it ([`crate::protocol::ToReader::WantDamage`]).
//!
//! The game's damage report panel (`CCitadel_Hud_DamageReport`, the table
//! shown while Tab is held) keeps every hit that involves our hero, whether
//! or not the panel was ever opened: a map of one list per second of the game
//! clock, each list the hits of that second. Summed, the lists are the
//! panel's own figures to the digit (three readings in the hero sandbox:
//! damage dealt, damage taken from troopers and a guardian, and an item).
//!
//! The panel is one object, found by its class name: the name is in
//! client.dll's type information, which leads to the address every object of
//! the class starts with. That is engine and compiler layout, not schema, so
//! a patch that moves the panel's fields shows as lists that stop reading,
//! never as wrong numbers: every list is checked by the map's own count and
//! every record by the address a record starts with.
//!
//! Panel: +0x160 nodes allocated, +0x168 the node array, +0x170 the root's
//! index, +0x174 lists held, +0x320 the game clock. Node (0x30): left, right
//! and parent indexes, the key (the clock's whole second) at +0x10, the hit
//! count at +0x18, the list at +0x20. The bytes after the count are never
//! cleared by the game, so the count is read as four bytes and no more.
//! A free node keeps a stale key, so the lists are walked from the root.

use serde::{Deserialize, Serialize};

pub const CLASS: &[u8] = b".?AVCCitadel_Hud_DamageReport@@\0";
/// From the panel's start: the map's header, then the game clock.
pub const MAP_AT: usize = 0x160;
pub const MAP_BYTES: usize = 0x18;
pub const CLOCK_AT: usize = 0x320;
pub const NODE: usize = 0x30;
pub const RECORD: usize = 0x48;
const NONE: u32 = u32::MAX;
/// More nodes than a match can fill (one a second of damage, old ones
/// dropped): a header claiming more is not the map.
pub const MOST_NODES: u32 = 1 << 16;
/// More hits than one second holds (28 seen with a fast gun and an ability).
pub const MOST_HITS: u32 = 1024;
const MOST_DAMAGE: u32 = 1_000_000;

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(buf: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

fn f32_at(buf: &[u8], at: usize) -> Option<f32> {
    Some(f32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// Where in client.dll's image (`image`, loaded at `base`) the table of the
/// panel's class is: the address every panel object starts with.
///
/// The class name sits 0x10 into its type descriptor. A locator record names
/// that descriptor at +0xC (with 1 at +0x0, 0 at +0x4 for the class's own
/// table and its own place in the image at +0x14), and the table follows the
/// one aligned pointer to that locator.
pub fn class_table(image: &[u8], base: usize) -> Option<usize> {
    class_table_of(image, base, CLASS)
}

/// The same for any class, by its name as the type information spells it
/// (`.?AVName@@` and the zero that ends it).
pub fn class_table_of(image: &[u8], base: usize, class: &[u8]) -> Option<usize> {
    let name = crate::scan::finder(class).find(image)?;
    let descriptor = u32::try_from(name.checked_sub(0x10)?).ok()?;
    let finder = crate::scan::finder(&descriptor.to_le_bytes());
    for at in crate::scan::all_at(&finder, image) {
        let Some(locator) = at.checked_sub(0xC) else { continue };
        if u32_at(image, locator) != Some(1)
            || u32_at(image, locator + 4) != Some(0)
            || u32_at(image, locator + 0x14).map(|v| v as usize) != Some(locator)
        {
            continue;
        }
        let pointer = ((base + locator) as u64).to_le_bytes();
        let finder = crate::scan::finder(&pointer);
        if let Some(slot) = crate::scan::all_at(&finder, image).find(|slot| slot % 8 == 0) {
            return Some(base + slot + 8);
        }
    }
    None
}

/// Every aligned place in `buf` (read from `base`) that holds `table`: an
/// object of the class.
pub fn find_panels(buf: &[u8], base: usize, table: usize) -> Vec<usize> {
    let needle = (table as u64).to_le_bytes();
    let finder = crate::scan::finder(&needle);
    crate::scan::all_at(&finder, buf).map(|at| base + at).filter(|at| at % 8 == 0).collect()
}

/// The map's header, as the panel holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapHeader {
    pub allocated: u32,
    pub nodes: usize,
    pub root: u32,
    pub held: u32,
}

/// Reads the header from the `MAP_BYTES` at the panel's `MAP_AT`. None when
/// it is not a map this reader can walk; an empty map reads as `held` 0.
pub fn map_header(buf: &[u8]) -> Option<MapHeader> {
    let header = MapHeader {
        allocated: u32_at(buf, 0)?,
        nodes: usize::try_from(u64_at(buf, 8)?).ok()?,
        root: u32_at(buf, 0x10)?,
        held: u32_at(buf, 0x14)?,
    };
    if header.held == 0 {
        return (header.allocated <= MOST_NODES).then_some(header);
    }
    (header.allocated <= MOST_NODES && header.held <= header.allocated && header.root < header.allocated && header.nodes != 0)
        .then_some(header)
}

/// One second's list: its key, how many hits it holds and where they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct List {
    pub second: u32,
    pub hits: u32,
    pub at: usize,
}

/// The lists in key order, walked from the root of the node array `nodes`.
/// None unless the walk finds exactly the number the map says it holds: a
/// map read while the game was changing it is read again, never trusted.
pub fn lists(nodes: &[u8], header: MapHeader) -> Option<Vec<List>> {
    if header.held == 0 {
        return Some(Vec::new());
    }
    let count = nodes.len() / NODE;
    let mut out = Vec::with_capacity(header.held as usize);
    let mut seen = vec![false; count];
    let mut stack: Vec<u32> = Vec::new();
    let mut cur = header.root;
    loop {
        while cur != NONE {
            let i = cur as usize;
            if i >= count || std::mem::replace(&mut seen[i], true) {
                return None;
            }
            stack.push(cur);
            cur = u32_at(nodes, i * NODE)?;
        }
        let Some(top) = stack.pop() else { break };
        let node = top as usize * NODE;
        let hits = u32_at(nodes, node + 0x18)?;
        let at = usize::try_from(u64_at(nodes, node + 0x20)?).ok()?;
        if hits > MOST_HITS || (hits > 0 && at == 0) {
            return None;
        }
        out.push(List { second: u32_at(nodes, node + 0x10)?, hits, at });
        cur = u32_at(nodes, node + 4)?;
    }
    (out.len() == header.held as usize && out.windows(2).all(|w| w[0].second < w[1].second)).then_some(out)
}

/// One hit, as the game recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    /// The game clock's whole second the hit landed in.
    pub second: u32,
    /// Damage done, after everything that reduced it.
    pub damage: u32,
    /// 1 bullet, 2 spirit, 3 melee.
    pub kind: u32,
    /// The attacker's hero id; 0 for a trooper, guardian or other unit.
    pub attacker: u32,
    /// The ability or item that did it, by its id in the game's item list;
    /// 0 for a unit's attack.
    pub ability: u32,
    /// 1 a hero, 4 a trooper, 5 another unit (a guardian).
    pub class: u32,
    /// The attacking unit by the hash of its name in the game's unit list;
    /// a hero's is its own.
    pub unit: u32,
    /// The victim's hero id; 0 for a unit.
    pub victim: u32,
    /// Damage before the victim's resistances.
    pub before: f32,
    /// Damage a shield took.
    pub absorbed: f32,
    /// The crit bonus, 0 without one.
    pub crit: f32,
}

/// The hits of one list read whole (`buf`, `RECORD` bytes each), in the
/// second `second`. None when any record is not one: each starts with the
/// same address (`record_table`, 0 to take the first record's), and holds a
/// damage and a count a hit can have.
pub fn hits(buf: &[u8], second: u32, record_table: u64) -> Option<Vec<Hit>> {
    if !buf.len().is_multiple_of(RECORD) {
        return None;
    }
    let table = if record_table != 0 { record_table } else { u64_at(buf, 0).unwrap_or(0) };
    let mut out = Vec::with_capacity(buf.len() / RECORD);
    for record in buf.chunks_exact(RECORD) {
        let damage = u32_at(record, 0x18)?;
        let count = u32_at(record, 0x1c)?;
        let before = f32_at(record, 0x3c)?;
        let absorbed = f32_at(record, 0x30)?;
        let crit = f32_at(record, 0x40)?;
        let fine = |v: f32| v.is_finite() && (0.0..=MOST_DAMAGE as f32).contains(&v);
        if table == 0
            || u64_at(record, 0)? != table
            || damage > MOST_DAMAGE
            || count != 1
            || !fine(before)
            || !fine(absorbed)
            || !crit.is_finite()
        {
            return None;
        }
        out.push(Hit {
            second,
            damage,
            kind: u32_at(record, 0x20)?,
            attacker: u32_at(record, 0x24)?,
            ability: u32_at(record, 0x28)?,
            class: u32_at(record, 0x2c)?,
            unit: u32_at(record, 0x44)?,
            victim: u32_at(record, 0x34)?,
            before,
            absorbed,
            crit,
        });
    }
    Some(out)
}

/// The running total of one source against one victim since the record began.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub attacker: u32,
    pub ability: u32,
    pub class: u32,
    pub unit: u32,
    pub victim: u32,
    pub kind: u32,
    pub damage: u64,
    pub hits: u32,
    pub before: f64,
    pub absorbed: f64,
    /// The second of its first and its latest hit.
    pub first: u32,
    pub last: u32,
}

/// What the app is sent each time there are new hits.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Damage {
    /// Goes up by one each time the record starts again (a new match, a new
    /// map, the game restarted): the app drops what it kept under the old one.
    pub run: u32,
    /// The game clock, in seconds.
    pub clock: f32,
    /// Every source's total since the record began.
    pub sources: Vec<Source>,
    /// The hits since the last message, oldest first.
    pub hits: Vec<Hit>,
}

/// The most new hits one message carries; a fight's worth. More than this at
/// once (the app asking mid match) still counts in the totals.
pub const MOST_SENT: usize = 400;

/// Our own record of the match's hits, kept because the game drops its old
/// lists: each list is counted once, and a list that grew since the last
/// look gives only its new hits.
#[derive(Debug, Default)]
pub struct Ledger {
    run: u32,
    /// Hits already counted in each second's list the game still holds.
    counted: std::collections::HashMap<u32, u32>,
    newest: u32,
    sources: Vec<Source>,
}

impl Ledger {
    pub fn run(&self) -> u32 {
        self.run
    }

    pub fn sources(&self) -> &[Source] {
        &self.sources
    }

    /// Starts the record again.
    pub fn restart(&mut self) {
        *self = Self { run: self.run.wrapping_add(1), ..Self::default() };
    }

    /// How many hits of `list` are not counted yet.
    pub fn uncounted(&self, list: List) -> u32 {
        list.hits.saturating_sub(self.counted.get(&list.second).copied().unwrap_or(0))
    }

    /// Whether the map now reads as another match's: its newest list is
    /// older than one already counted (the clock started again).
    pub fn clock_went_back(&self, lists: &[List]) -> bool {
        lists.last().is_some_and(|l| l.second + CLOCK_SLACK < self.newest) && lists.iter().any(|l| self.uncounted(*l) > 0)
    }

    /// Counts the hits of one list (all of them, as read) and returns the new
    /// ones.
    pub fn count(&mut self, list: List, all: &[Hit]) -> Vec<Hit> {
        let done = self.counted.get(&list.second).copied().unwrap_or(0) as usize;
        let new: Vec<Hit> = all.get(done..).unwrap_or_default().to_vec();
        for hit in &new {
            let same = |s: &&mut Source| {
                s.attacker == hit.attacker
                    && s.ability == hit.ability
                    && s.class == hit.class
                    && s.unit == hit.unit
                    && s.victim == hit.victim
                    && s.kind == hit.kind
            };
            match self.sources.iter_mut().find(same) {
                Some(s) => {
                    s.damage += u64::from(hit.damage);
                    s.hits += 1;
                    s.before += f64::from(hit.before);
                    s.absorbed += f64::from(hit.absorbed);
                    s.last = hit.second;
                }
                None => self.sources.push(Source {
                    attacker: hit.attacker,
                    ability: hit.ability,
                    class: hit.class,
                    unit: hit.unit,
                    victim: hit.victim,
                    kind: hit.kind,
                    damage: u64::from(hit.damage),
                    hits: 1,
                    before: f64::from(hit.before),
                    absorbed: f64::from(hit.absorbed),
                    first: hit.second,
                    last: hit.second,
                }),
            }
        }
        self.counted.insert(list.second, all.len() as u32);
        self.newest = self.newest.max(list.second);
        new
    }

    /// Forgets the counts of lists the game no longer holds; their hits stay
    /// in the totals.
    pub fn keep_only(&mut self, lists: &[List]) {
        if self.counted.len() > lists.len() {
            let held: std::collections::HashSet<u32> = lists.iter().map(|l| l.second).collect();
            self.counted.retain(|second, _| held.contains(second));
        }
    }
}

/// Seconds the newest list may trail the newest one counted before the clock
/// is taken to have started again.
const CLOCK_SLACK: u32 = 30;

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: u64 = 0x7fff_3d00_1000;

    #[allow(clippy::too_many_arguments)]
    fn record(damage: u32, kind: u32, attacker: u32, ability: u32, class: u32, unit: u32, victim: u32, before: f32) -> Vec<u8> {
        let mut r = vec![0_u8; RECORD];
        r[0..8].copy_from_slice(&TABLE.to_le_bytes());
        r[0x10..0x14].copy_from_slice(&0x17ff_u32.to_le_bytes());
        r[0x18..0x1c].copy_from_slice(&damage.to_le_bytes());
        r[0x1c..0x20].copy_from_slice(&1_u32.to_le_bytes());
        r[0x20..0x24].copy_from_slice(&kind.to_le_bytes());
        r[0x24..0x28].copy_from_slice(&attacker.to_le_bytes());
        r[0x28..0x2c].copy_from_slice(&ability.to_le_bytes());
        r[0x2c..0x30].copy_from_slice(&class.to_le_bytes());
        r[0x34..0x38].copy_from_slice(&victim.to_le_bytes());
        r[0x3c..0x40].copy_from_slice(&before.to_le_bytes());
        r[0x44..0x48].copy_from_slice(&unit.to_le_bytes());
        r
    }

    /// A node as the game leaves it: the bytes after the colour and the
    /// count hold whatever was there before.
    fn node(left: u32, right: u32, parent: u32, second: u32, hits: u32, at: u64) -> Vec<u8> {
        let mut n = vec![0_u8; NODE];
        n[0..4].copy_from_slice(&left.to_le_bytes());
        n[4..8].copy_from_slice(&right.to_le_bytes());
        n[8..12].copy_from_slice(&parent.to_le_bytes());
        n[12..16].copy_from_slice(&0xc511_3c01_u32.to_le_bytes());
        n[0x10..0x14].copy_from_slice(&second.to_le_bytes());
        n[0x18..0x1c].copy_from_slice(&hits.to_le_bytes());
        n[0x1c..0x20].copy_from_slice(&0xc511_3c90_u32.to_le_bytes());
        n[0x20..0x28].copy_from_slice(&at.to_le_bytes());
        n[0x28..0x2c].copy_from_slice(&hits.next_power_of_two().to_le_bytes());
        n
    }

    #[test]
    fn the_class_table_is_found_through_its_name() {
        let base = 0x7fff_3aa9_0000_usize;
        let mut image = vec![0_u8; 0x4000];
        // a decoy locator for another class's table of the same class (offset 8), then the real one
        let name = 0x1010;
        image[name..name + CLASS.len()].copy_from_slice(CLASS);
        let descriptor = (name - 0x10) as u32;
        for (locator, offset) in [(0x2000_usize, 8_u32), (0x2040, 0)] {
            image[locator..locator + 4].copy_from_slice(&1_u32.to_le_bytes());
            image[locator + 4..locator + 8].copy_from_slice(&offset.to_le_bytes());
            image[locator + 0xC..locator + 0x10].copy_from_slice(&descriptor.to_le_bytes());
            image[locator + 0x14..locator + 0x18].copy_from_slice(&(locator as u32).to_le_bytes());
        }
        image[0x3000..0x3008].copy_from_slice(&((base + 0x2000) as u64).to_le_bytes());
        image[0x3100..0x3108].copy_from_slice(&((base + 0x2040) as u64).to_le_bytes());
        assert_eq!(class_table(&image, base), Some(base + 0x3108));
        assert_eq!(class_table(&image[..0x3100], base), None);
        assert_eq!(class_table(&vec![0_u8; 0x4000], base), None);
    }

    #[test]
    fn panels_are_the_aligned_places_holding_the_table() {
        let table = 0x7fff_3d78_4dc0_usize;
        let mut buf = vec![0_u8; 0x100];
        buf[0x20..0x28].copy_from_slice(&(table as u64).to_le_bytes());
        buf[0x43..0x4b].copy_from_slice(&(table as u64).to_le_bytes());
        assert_eq!(find_panels(&buf, 0x1000, table), vec![0x1020]);
    }

    fn header(allocated: u32, nodes: u64, root: u32, held: u32) -> Vec<u8> {
        let mut h = vec![0_u8; MAP_BYTES];
        h[0..4].copy_from_slice(&allocated.to_le_bytes());
        h[4..8].copy_from_slice(&256_u32.to_le_bytes());
        h[8..16].copy_from_slice(&nodes.to_le_bytes());
        h[0x10..0x14].copy_from_slice(&root.to_le_bytes());
        h[0x14..0x18].copy_from_slice(&held.to_le_bytes());
        h
    }

    #[test]
    fn a_header_that_is_not_a_map_is_refused() {
        assert_eq!(
            map_header(&header(210, 0x342_c2c4_9000, 194, 42)),
            Some(MapHeader { allocated: 210, nodes: 0x342_c2c4_9000, root: 194, held: 42 })
        );
        assert!(map_header(&header(0, 0, NONE, 0)).is_some_and(|h| h.held == 0));
        assert_eq!(map_header(&header(210, 0x342_c2c4_9000, 210, 42)), None);
        assert_eq!(map_header(&header(10, 0x342_c2c4_9000, 3, 42)), None);
        assert_eq!(map_header(&header(210, 0, 194, 42)), None);
        assert_eq!(map_header(&header(MOST_NODES + 1, 0x342_c2c4_9000, 1, 1)), None);
        assert_eq!(map_header(&[0_u8; 8]), None);
    }

    /// Index 0 a free node (it points at itself and keeps a stale key), then
    /// 12 at index 2 as the root with 10 and 20 under it.
    fn three_lists() -> (Vec<u8>, MapHeader) {
        let mut nodes = Vec::new();
        nodes.extend(node(0, NONE, 1, 387, 9, 0x5000));
        nodes.extend(node(NONE, NONE, 2, 10, 1, 0x1000));
        nodes.extend(node(1, 3, NONE, 12, 13, 0x2000));
        nodes.extend(node(NONE, NONE, 2, 20, 2, 0x3000));
        (nodes, MapHeader { allocated: 4, nodes: 0x9000, root: 2, held: 3 })
    }

    #[test]
    fn lists_come_in_key_order_from_the_root_and_skip_free_nodes() {
        let (nodes, header) = three_lists();
        assert_eq!(
            lists(&nodes, header),
            Some(vec![
                List { second: 10, hits: 1, at: 0x1000 },
                List { second: 12, hits: 13, at: 0x2000 },
                List { second: 20, hits: 2, at: 0x3000 },
            ])
        );
        assert_eq!(lists(&[], MapHeader { allocated: 0, nodes: 0, root: NONE, held: 0 }), Some(Vec::new()));
    }

    #[test]
    fn a_walk_that_disagrees_with_the_map_is_refused() {
        let (nodes, header) = three_lists();
        // the map says four, the walk finds three
        assert_eq!(lists(&nodes, MapHeader { held: 4, ..header }), None);
        // a link back to the root: a loop
        let mut looped = nodes.clone();
        looped[3 * NODE + 4..3 * NODE + 8].copy_from_slice(&2_u32.to_le_bytes());
        assert_eq!(lists(&looped, header), None);
        // a link past the array
        let mut past = nodes.clone();
        past[NODE..NODE + 4].copy_from_slice(&9_u32.to_le_bytes());
        assert_eq!(lists(&past, header), None);
        // keys out of order: not this map
        let mut unordered = nodes.clone();
        unordered[NODE + 0x10..NODE + 0x14].copy_from_slice(&15_u32.to_le_bytes());
        assert_eq!(lists(&unordered, header), None);
        // more hits than a second holds
        let mut huge = nodes;
        huge[NODE + 0x18..NODE + 0x1c].copy_from_slice(&(MOST_HITS + 1).to_le_bytes());
        assert_eq!(lists(&huge, header), None);
    }

    #[test]
    fn hits_read_as_the_game_recorded_them() {
        let mut buf = record(170, 2, 7, 0x2a58_655f, 1, 0, 55, 170.5);
        buf.extend(record(16, 1, 0, 0, 4, 1_773_848_083, 7, 31.6));
        let read = hits(&buf, 2360, TABLE).unwrap();
        assert_eq!(
            read[0],
            Hit {
                second: 2360,
                damage: 170,
                kind: 2,
                attacker: 7,
                ability: 0x2a58_655f,
                class: 1,
                unit: 0,
                victim: 55,
                before: 170.5,
                absorbed: 0.0,
                crit: 0.0
            }
        );
        assert_eq!((read[1].class, read[1].unit, read[1].victim, read[1].before), (4, 1_773_848_083, 7, 31.6));
        // the first record's start is taken when none is known yet
        assert_eq!(hits(&buf, 2360, 0).map(|h| h.len()), Some(2));
        assert_eq!(hits(&[], 1, TABLE), Some(Vec::new()));
    }

    #[test]
    fn a_list_that_is_not_all_records_is_refused() {
        let good = record(170, 2, 7, 1, 1, 0, 55, 170.5);
        // another object where a record should be
        let mut other = good.clone();
        other[0..8].copy_from_slice(&(TABLE + 8).to_le_bytes());
        assert_eq!(hits(&[good.clone(), other].concat(), 1, TABLE), None);
        // a totals row (many hits in one record) is not a hit
        let mut total = good.clone();
        total[0x1c..0x20].copy_from_slice(&360_u32.to_le_bytes());
        assert_eq!(hits(&total, 1, TABLE), None);
        let mut absurd = good.clone();
        absurd[0x18..0x1c].copy_from_slice(&(MOST_DAMAGE + 1).to_le_bytes());
        assert_eq!(hits(&absurd, 1, TABLE), None);
        let mut nan = good.clone();
        nan[0x3c..0x40].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(hits(&nan, 1, TABLE), None);
        // zeroed memory, and a ragged read
        assert_eq!(hits(&[0_u8; RECORD], 1, 0), None);
        assert_eq!(hits(&good[..RECORD - 1], 1, TABLE), None);
    }

    fn hit(second: u32, damage: u32, ability: u32) -> Hit {
        Hit { second, damage, kind: 1, attacker: 7, ability, class: 1, unit: 0, victim: 55, before: damage as f32, absorbed: 0.0, crit: 0.0 }
    }

    #[test]
    fn a_list_is_counted_once_and_a_grown_list_gives_only_its_new_hits() {
        let mut ledger = Ledger::default();
        let list = List { second: 100, hits: 2, at: 0x1000 };
        assert_eq!(ledger.uncounted(list), 2);
        let first = [hit(100, 10, 1), hit(100, 20, 2)];
        assert_eq!(ledger.count(list, &first), first.to_vec());
        assert_eq!(ledger.uncounted(list), 0);
        assert_eq!(ledger.count(list, &first), Vec::new());
        // the same second, one more hit
        let grown = List { hits: 3, ..list };
        assert_eq!(ledger.uncounted(grown), 1);
        let all = [first[0], first[1], hit(100, 30, 1)];
        assert_eq!(ledger.count(grown, &all), vec![hit(100, 30, 1)]);
        let gun = ledger.sources().iter().find(|s| s.ability == 1).unwrap();
        assert_eq!((gun.damage, gun.hits, gun.before, gun.first, gun.last), (40, 2, 40.0, 100, 100));
        assert_eq!(ledger.sources().len(), 2);
    }

    #[test]
    fn totals_outlive_the_lists_the_game_drops() {
        let mut ledger = Ledger::default();
        let old = List { second: 100, hits: 1, at: 0x1000 };
        let new = List { second: 400, hits: 1, at: 0x2000 };
        ledger.count(old, &[hit(100, 10, 1)]);
        ledger.count(new, &[hit(400, 15, 1)]);
        ledger.keep_only(&[new]);
        assert_eq!(ledger.sources()[0].damage, 25);
        assert_eq!((ledger.sources()[0].first, ledger.sources()[0].last), (100, 400));
        assert_eq!(ledger.uncounted(new), 0);
    }

    #[test]
    fn a_clock_that_started_again_is_another_record() {
        let mut ledger = Ledger::default();
        let late = List { second: 2000, hits: 1, at: 0x1000 };
        ledger.count(late, &[hit(2000, 10, 1)]);
        // the same match a moment later, nothing new: not a restart
        assert!(!ledger.clock_went_back(&[late]));
        // a later list in the same match
        assert!(!ledger.clock_went_back(&[late, List { second: 2001, hits: 4, at: 0x2000 }]));
        // the old lists gone and an early one in their place
        let early = [List { second: 12, hits: 3, at: 0x3000 }];
        assert!(ledger.clock_went_back(&early));
        let run = ledger.run();
        ledger.restart();
        assert_eq!(ledger.run(), run + 1);
        assert!(ledger.sources().is_empty());
        assert_eq!(ledger.uncounted(early[0]), 3);
        assert!(!ledger.clock_went_back(&early));
    }
}
